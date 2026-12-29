//! Read-only FUSE file system that mirrors the initiator's file tree.
//!
//! Runs inside the sandbox child. Every lookup, listing and read becomes a
//! request to the helper parent (see `proxy.rs`), which answers from its
//! caches or asks `corefarmd`. Within one job, all answers are cached here,
//! and lookups are answered from the parent directory's listing, so a missing
//! header costs no round trip once its directory is known.
//!
//! Large files (see `corefarm_proto::chunk`) are not fetched on open: the
//! file system gets their block list and fetches blocks as reads touch them,
//! a few blocks ahead when reads are sequential. Reads, including the page
//! faults of mmap'ed files, are assembled from the blocks in the content
//! store.
//!
//! `/proc`, `/dev`, `/sys` and `/tmp` are empty placeholder directories: the
//! sandbox mounts the helper's own versions over them.
//!
//! PATENT BOUNDARY (US 11,687,362 B2 / EP 4327213 A1): File accesses observed
//! through FUSE are used strictly for on-demand remote reads and export-policy
//! enforcement. Do not feed observed file accesses into a result cache key to
//! skip future executions and reuse stored outputs.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use corefarm_proto::chunk::{BlockRange, BlockRef, CHUNK_THRESHOLD, block_offsets, covering};
use corefarm_proto::{Digest, ExecJob, FileKind, FsRequest, Meta};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner, OpenAccMode,
    OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, Request,
};

use crate::proxy::{ChildMsg, ENOENT, ParentMsg};
use crate::sandbox::Link;

/// Answers stay valid for the whole job: the initiator's tree is treated as
/// a snapshot while a job runs.
const TTL: Duration = Duration::from_secs(3600);
const EACCES: i32 = 13;
const EIO: i32 = 5;
/// Blocks fetched beyond the ones a sequential read needs, in the same
/// request, so the next reads find their blocks local.
const READ_AHEAD: usize = 2;
const MAX_BLOCKS_PER_FETCH: usize = 8;
/// No previous read on a handle.
const NO_BLOCK: usize = usize::MAX;

/// A large file read block by block.
struct Chunked {
    path: String,
    blocks: Vec<BlockRef>,
    /// `block_offsets(blocks)`.
    offsets: Vec<u64>,
}

impl Chunked {
    fn new(path: String, blocks: Vec<BlockRef>) -> Self {
        Chunked { path, offsets: block_offsets(&blocks), blocks }
    }

    fn range(&self, i: usize) -> BlockRange {
        BlockRange { offset: self.offsets[i], len: self.blocks[i].len, hash: self.blocks[i].hash }
    }

    /// Blocks to have locally for a read touching `need`: with read-ahead
    /// when the read continues where the last one on this handle was.
    fn wanted(&self, need: &std::ops::Range<usize>, last: usize) -> std::ops::Range<usize> {
        let sequential = need.start == 0 || (last != NO_BLOCK && (need.start == last || need.start == last + 1));
        let end = if sequential { (need.end + READ_AHEAD).min(self.blocks.len()) } else { need.end };
        need.start..end
    }
}

enum Handle {
    Whole(File),
    Chunked { file: Arc<Chunked>, last: AtomicUsize },
}

/// Bytes `[offset, offset + size)` of a file made of blocks, clipped to its
/// end. `read_block(i, at, buf)` fills `buf` from block `i` at offset `at`.
fn assemble(
    offsets: &[u64],
    offset: u64,
    size: u64,
    mut read_block: impl FnMut(usize, u64, &mut [u8]) -> Result<(), i32>,
) -> Result<Vec<u8>, i32> {
    let total = *offsets.last().unwrap_or(&0);
    let end = offset.saturating_add(size).min(total);
    let mut buf = vec![0u8; end.saturating_sub(offset) as usize];
    for i in covering(offsets, offset, size) {
        let (s, e) = (offset.max(offsets[i]), end.min(offsets[i + 1]));
        read_block(i, s - offsets[i], &mut buf[(s - offset) as usize..(e - offset) as usize])?;
    }
    Ok(buf)
}

/// Placeholders for the helper's own mounts. `/tmp` comes from the initiator
/// instead when the project lives there.
pub fn synthetic_dirs(job: &ExecJob) -> Vec<&'static str> {
    let mut dirs = vec!["/proc", "/dev", "/sys"];
    if !job.project.starts_with("/tmp/") {
        dirs.push("/tmp");
    }
    dirs
}

fn synthetic_dir() -> Meta {
    Meta { kind: FileKind::Dir, size: 0, mode: 0o755, uid: 0, gid: 0, mtime_ns: 0, target: None, hash: None }
}

pub fn join(parent: &str, name: &str) -> String {
    if parent == "/" { format!("/{name}") } else { format!("{parent}/{name}") }
}

fn split(path: &str) -> Option<(&str, &str)> {
    if path == "/" {
        return None;
    }
    let i = path.rfind('/')?;
    let parent = if i == 0 { "/" } else { &path[..i] };
    Some((parent, &path[i + 1..]))
}

#[derive(Default)]
struct State {
    /// `paths[ino - 1]` is the path of inode `ino`.
    paths: Vec<String>,
    inos: HashMap<String, u64>,
    meta: HashMap<String, Result<Meta, i32>>,
    dirs: HashMap<String, Result<Vec<(String, Meta)>, i32>>,
    open: HashMap<u64, Arc<Handle>>,
    next_fh: u64,
    /// Block lists of large files opened during this job, by path.
    chunked: HashMap<String, Arc<Chunked>>,
    /// Local paths (in the content store) of blocks fetched for this job.
    blocks: HashMap<Digest, String>,
}

pub struct Vfs {
    link: Arc<Link>,
    my_uid: u32,
    my_gid: u32,
    synthetic: Vec<&'static str>,
    st: Mutex<State>,
}

impl Vfs {
    pub fn new(link: Arc<Link>, job: &ExecJob, my_uid: u32, my_gid: u32) -> Self {
        let mut st = State::default();
        st.paths.push("/".into());
        st.inos.insert("/".into(), 1);
        Vfs { link, my_uid, my_gid, synthetic: synthetic_dirs(job), st: Mutex::new(st) }
    }

    fn path_of(&self, ino: INodeNo) -> Option<String> {
        let st = self.st.lock().unwrap();
        st.paths.get((ino.0 as usize).checked_sub(1)?).cloned()
    }

    fn intern(&self, path: &str) -> u64 {
        let mut st = self.st.lock().unwrap();
        if let Some(&ino) = st.inos.get(path) {
            return ino;
        }
        st.paths.push(path.to_owned());
        let ino = st.paths.len() as u64;
        st.inos.insert(path.to_owned(), ino);
        ino
    }

    fn call(&self, req: FsRequest) -> Option<ParentMsg> {
        let traced = trace_enabled().then(|| format!("{req:?}"));
        let reply = self.link.call(&ChildMsg::Fs(req)).ok();
        if let Some(req) = traced {
            let summary = match &reply {
                Some(ParentMsg::Stat(r)) => format!("{:?}", r.as_ref().map(|m| (m.kind, m.target.clone()))),
                Some(ParentMsg::ReadDir(r)) => format!("{:?}", r.as_ref().map(|e| e.len())),
                Some(ParentMsg::File(r)) => format!("{r:?}"),
                other => format!("{other:?}"),
            };
            trace(&format!("{req} -> {summary}"));
        }
        reply
    }

    /// Directory listing, including entries the initiator refuses to export
    /// (kind `Denied`).
    fn list(&self, path: &str) -> Result<Vec<(String, Meta)>, i32> {
        if self.synthetic.contains(&path) {
            return Ok(Vec::new());
        }
        if let Some(r) = self.st.lock().unwrap().dirs.get(path) {
            return r.clone();
        }
        let mut r = match self.call(FsRequest::ReadDir(path.to_owned())) {
            Some(ParentMsg::ReadDir(r)) => r,
            _ => Err(EIO),
        };
        if path == "/" {
            if let Ok(entries) = &mut r {
                entries.retain(|(n, _)| !self.synthetic.contains(&join("/", n).as_str()));
                for d in &self.synthetic {
                    entries.push((d[1..].to_owned(), synthetic_dir()));
                }
            }
        }
        self.st.lock().unwrap().dirs.insert(path.to_owned(), r.clone());
        r
    }

    /// Asks the initiator directly; used when a listing can't answer.
    fn stat_remote(&self, path: &str) -> Result<Meta, i32> {
        let r = match self.call(FsRequest::Stat(path.to_owned())) {
            Some(ParentMsg::Stat(r)) => r,
            _ => Err(EIO),
        };
        self.st.lock().unwrap().meta.insert(path.to_owned(), r.clone());
        r
    }

    pub fn stat(&self, path: &str) -> Result<Meta, i32> {
        if self.synthetic.contains(&path) {
            return Ok(synthetic_dir());
        }
        if let Some(r) = self.st.lock().unwrap().meta.get(path) {
            return r.clone();
        }
        if let Some((parent, name)) = split(path) {
            // Below an opaque directory every path has to be asked for.
            if matches!(self.stat(parent), Ok(Meta { kind: FileKind::Opaque, .. })) {
                return self.stat_remote(path);
            }
            if let Ok(entries) = self.list(parent) {
                let found = entries.iter().find(|(n, _)| n == name).map(|(_, m)| m.clone());
                match found {
                    // Not exported: ask anyway. corefarmd learns that the job
                    // needed it, or answers with an opaque directory.
                    Some(m) if is_denied(&m) => return self.stat_remote(path),
                    Some(m) => {
                        self.st.lock().unwrap().meta.insert(path.to_owned(), Ok(m.clone()));
                        return Ok(m);
                    }
                    None => {
                        self.st.lock().unwrap().meta.insert(path.to_owned(), Err(ENOENT));
                        return Err(ENOENT);
                    }
                }
            }
        }
        self.stat_remote(path)
    }

    fn attr(&self, ino: u64, m: &Meta) -> FileAttr {
        let t = UNIX_EPOCH + Duration::from_nanos(m.mtime_ns.max(0) as u64);
        let kind = match m.kind {
            FileKind::Dir | FileKind::Opaque => FileType::Directory,
            FileKind::Symlink => FileType::Symlink,
            _ => FileType::RegularFile,
        };
        let size = match (&m.kind, &m.target) {
            (FileKind::Symlink, Some(t)) => t.len() as u64,
            _ => m.size,
        };
        FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: size.div_ceil(512),
            atime: t,
            mtime: t,
            ctime: t,
            crtime: SystemTime::UNIX_EPOCH,
            kind,
            perm: (m.mode & 0o7777) as u16,
            nlink: if kind == FileType::Directory { 2 } else { 1 },
            // Only the sandbox user is mapped in the user namespace, so every
            // file belongs to it: overlayfs copy-up chowns the copied
            // directories (`/home`, `/tmp`, ...) and fails with EOVERFLOW for
            // unmapped ids. Permissions still come from the initiator.
            uid: self.my_uid,
            gid: self.my_gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn open_file(&self, path: &str) -> Result<Handle, i32> {
        let mut m = self.stat(path)?;
        if m.kind != FileKind::File {
            return Err(EACCES);
        }
        if m.hash.is_none() {
            // Listings carry no hashes; a direct stat does.
            m = self.stat_remote(path)?;
        }
        if let (Some(hash), true) = (m.hash, m.size >= CHUNK_THRESHOLD) {
            return self.open_chunked(path, hash);
        }
        match self.call(FsRequest::Read { path: path.to_owned(), hash: m.hash }) {
            Some(ParentMsg::File(Ok(local))) => File::open(local).map(Handle::Whole).map_err(|_| EIO),
            Some(ParentMsg::File(Err(e))) => Err(e),
            _ => Err(EIO),
        }
    }

    fn open_chunked(&self, path: &str, hash: Digest) -> Result<Handle, i32> {
        let cached = self.st.lock().unwrap().chunked.get(path).cloned();
        let file = match cached {
            Some(f) => f,
            None => match self.call(FsRequest::Blocks { path: path.to_owned(), hash }) {
                Some(ParentMsg::Blocks(Ok(blocks))) => {
                    let f = Arc::new(Chunked::new(path.to_owned(), blocks));
                    self.st.lock().unwrap().chunked.insert(path.to_owned(), Arc::clone(&f));
                    f
                }
                // Stored whole already.
                Some(ParentMsg::File(Ok(local))) => return File::open(local).map(Handle::Whole).map_err(|_| EIO),
                Some(ParentMsg::Blocks(Err(e)) | ParentMsg::File(Err(e))) => return Err(e),
                _ => return Err(EIO),
            },
        };
        Ok(Handle::Chunked { file, last: AtomicUsize::new(NO_BLOCK) })
    }

    /// Makes sure blocks `want` of `file` are local, fetching the missing
    /// ones in one request.
    fn fetch_blocks(&self, file: &Chunked, want: std::ops::Range<usize>) -> Result<(), i32> {
        let missing: Vec<usize> = {
            let st = self.st.lock().unwrap();
            want.filter(|&i| !st.blocks.contains_key(&file.blocks[i].hash)).collect()
        };
        // corefarmd caps blocks per request; reads span a few at most anyway.
        for group in missing.chunks(MAX_BLOCKS_PER_FETCH) {
            let req = FsRequest::ReadBlocks {
                path: file.path.clone(),
                blocks: group.iter().map(|&i| file.range(i)).collect(),
            };
            match self.call(req) {
                Some(ParentMsg::BlockFiles(Ok(paths))) if paths.len() == group.len() => {
                    let mut st = self.st.lock().unwrap();
                    for (&i, p) in group.iter().zip(paths) {
                        st.blocks.insert(file.blocks[i].hash, p);
                    }
                }
                Some(ParentMsg::BlockFiles(Err(e))) => return Err(e),
                _ => return Err(EIO),
            }
        }
        Ok(())
    }

    /// Reads from one local block. A block evicted from the content store
    /// since it was fetched is fetched again, once.
    fn read_block(&self, file: &Chunked, i: usize, at: u64, buf: &mut [u8]) -> Result<(), i32> {
        for attempt in 0..2 {
            let local = self.st.lock().unwrap().blocks.get(&file.blocks[i].hash).cloned();
            let Some(local) = local else {
                self.fetch_blocks(file, i..i + 1)?;
                continue;
            };
            match File::open(&local) {
                Ok(f) => return f.read_exact_at(buf, at).map_err(|_| EIO),
                Err(_) if attempt == 0 => {
                    self.st.lock().unwrap().blocks.remove(&file.blocks[i].hash);
                }
                Err(_) => break,
            }
        }
        Err(EIO)
    }

    fn read_chunked(&self, file: &Chunked, last: &AtomicUsize, offset: u64, size: u64) -> Result<Vec<u8>, i32> {
        let need = covering(&file.offsets, offset, size);
        if need.is_empty() {
            return Ok(Vec::new());
        }
        let prev = last.swap(need.end - 1, Ordering::Relaxed);
        self.fetch_blocks(file, file.wanted(&need, prev))?;
        assemble(&file.offsets, offset, size, |i, at, buf| self.read_block(file, i, at, buf))
    }
}

/// `COREFARM_FS_TRACE=<file>` in the helper's environment logs every request
/// the sandbox sends, for debugging.
fn trace_enabled() -> bool {
    std::env::var_os("COREFARM_FS_TRACE").is_some()
}

fn trace(line: &str) {
    if let Some(path) = std::env::var_os("COREFARM_FS_TRACE") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{line}");
        }
    }
}

fn read_whole(f: &File, offset: u64, size: u32, reply: ReplyData) {
    let mut buf = vec![0u8; size as usize];
    let mut n = 0;
    while n < buf.len() {
        match f.read_at(&mut buf[n..], offset + n as u64) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) => return reply.error(e.into()),
        }
    }
    reply.data(&buf[..n]);
}

pub fn is_denied(m: &Meta) -> bool {
    m.kind == FileKind::Denied
}

fn errno(e: i32) -> Errno {
    Errno::from_i32(e)
}

impl Filesystem for Vfs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let (Some(ppath), Some(name)) = (self.path_of(parent), name.to_str()) else {
            return reply.error(Errno::ENOENT);
        };
        let path = join(&ppath, name);
        match self.stat(&path) {
            Ok(m) if matches!(m.kind, FileKind::Other | FileKind::Denied) => reply.error(Errno::EACCES),
            Ok(m) => {
                let ino = self.intern(&path);
                reply.entry(&TTL, &self.attr(ino, &m), Generation(0));
            }
            Err(e) => reply.error(errno(e)),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let Some(path) = self.path_of(ino) else { return reply.error(Errno::ENOENT) };
        match self.stat(&path) {
            Ok(m) => reply.attr(&TTL, &self.attr(ino.0, &m)),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let Some(path) = self.path_of(ino) else { return reply.error(Errno::ENOENT) };
        match self.stat(&path) {
            Ok(Meta { target: Some(t), .. }) => reply.data(t.as_bytes()),
            Ok(_) => reply.error(Errno::EINVAL),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        if flags.acc_mode() != OpenAccMode::O_RDONLY {
            return reply.error(Errno::EROFS);
        }
        let Some(path) = self.path_of(ino) else { return reply.error(Errno::ENOENT) };
        match self.open_file(&path) {
            Ok(f) => {
                let mut st = self.st.lock().unwrap();
                st.next_fh += 1;
                let fh = st.next_fh;
                st.open.insert(fh, Arc::new(f));
                reply.opened(FileHandle(fh), FopenFlags::FOPEN_KEEP_CACHE);
            }
            Err(e) => reply.error(errno(e)),
        }
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let Some(h) = self.st.lock().unwrap().open.get(&fh.0).cloned() else { return reply.error(Errno::EBADF) };
        match &*h {
            Handle::Whole(f) => read_whole(f, offset, size, reply),
            Handle::Chunked { file, last } => match self.read_chunked(file, last, offset, u64::from(size)) {
                Ok(data) => reply.data(&data),
                Err(e) => reply.error(errno(e)),
            },
        }
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.st.lock().unwrap().open.remove(&fh.0);
        reply.ok();
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let Some(path) = self.path_of(ino) else { return reply.error(Errno::ENOENT) };
        let entries = match self.list(&path) {
            Ok(e) => e,
            Err(e) => return reply.error(errno(e)),
        };
        let parent_ino = split(&path).map(|(p, _)| self.intern(p)).unwrap_or(1);
        let mut all: Vec<(u64, FileType, String)> =
            vec![(ino.0, FileType::Directory, ".".into()), (parent_ino, FileType::Directory, "..".into())];
        for (name, m) in entries {
            if matches!(m.kind, FileKind::Other | FileKind::Denied) {
                continue;
            }
            let child = join(&path, &name);
            let kind = match m.kind {
                FileKind::Dir => FileType::Directory,
                FileKind::Symlink => FileType::Symlink,
                _ => FileType::RegularFile,
            };
            self.st.lock().unwrap().meta.entry(child.clone()).or_insert(Ok(m));
            all.push((self.intern(&child), kind, name));
        }
        for (i, (child_ino, kind, name)) in all.into_iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(child_ino), (i + 1) as u64, kind, &name) {
                break;
            }
        }
        reply.ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_helpers() {
        assert_eq!(join("/", "usr"), "/usr");
        assert_eq!(join("/usr", "include"), "/usr/include");
        assert_eq!(split("/"), None);
        assert_eq!(split("/usr"), Some(("/", "usr")));
        assert_eq!(split("/usr/include/stdio.h"), Some(("/usr/include", "stdio.h")));
    }

    fn blocks_of(parts: &[&[u8]]) -> Vec<BlockRef> {
        parts.iter().map(|p| BlockRef { len: p.len() as u32, hash: corefarm_proto::digest(p) }).collect()
    }

    #[test]
    fn partial_reads_assemble_across_blocks() {
        let parts: [&[u8]; 3] = [b"0123456789", b"abcdefghijklmnopqrst", b"ABCDEFGHIJ"];
        let whole: Vec<u8> = parts.concat();
        let offsets = block_offsets(&blocks_of(&parts));
        let read = |offset: u64, size: u64| {
            let mut touched = Vec::new();
            let data = assemble(&offsets, offset, size, |i, at, buf| {
                touched.push(i);
                buf.copy_from_slice(&parts[i][at as usize..at as usize + buf.len()]);
                Ok(())
            })
            .unwrap();
            (data, touched)
        };
        for (offset, size) in [(0, 40), (0, 1), (5, 10), (9, 2), (10, 20), (29, 5), (35, 100), (40, 4), (12, 0)] {
            let end = (offset + size).min(40) as usize;
            let expected = if (offset as usize) < end { &whole[offset as usize..end] } else { &[][..] };
            assert_eq!(read(offset, size).0, expected, "read({offset}, {size})");
        }
        assert_eq!(read(12, 3).1, [1], "a read inside one block touches only that block");
        assert_eq!(read(8, 25).1, [0, 1, 2]);
    }

    #[test]
    fn read_ahead_only_for_sequential_reads() {
        let parts: Vec<Vec<u8>> = (0..10u8).map(|i| vec![i; 100]).collect();
        let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        let f = Chunked::new("/f".into(), blocks_of(&refs));
        assert_eq!(f.wanted(&(0..1), NO_BLOCK), 0..3, "start of file");
        assert_eq!(f.wanted(&(5..6), NO_BLOCK), 5..6, "random access");
        assert_eq!(f.wanted(&(5..6), 4), 5..8, "continues the last read");
        assert_eq!(f.wanted(&(5..6), 5), 5..8, "same block again");
        assert_eq!(f.wanted(&(5..6), 1), 5..6, "jumped");
        assert_eq!(f.wanted(&(9..10), 8), 9..10, "clipped at the end");
    }
}
