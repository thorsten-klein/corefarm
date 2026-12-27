//! Read-only FUSE file system that mirrors the initiator's file tree.
//!
//! Runs inside the sandbox child. Every lookup, listing and read becomes a
//! request to the helper parent (see `proxy.rs`), which answers from its
//! caches or asks `corefarmd`. Within one job, all answers are cached here,
//! and lookups are answered from the parent directory's listing, so a missing
//! header costs no round trip once its directory is known.
//!
//! `/proc`, `/dev`, `/sys` and `/tmp` are empty placeholder directories: the
//! sandbox mounts the helper's own versions over them.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use corefarm_proto::{ExecJob, FileKind, FsRequest, Meta};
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
    open: HashMap<u64, Arc<File>>,
    next_fh: u64,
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

    fn open_file(&self, path: &str) -> Result<File, i32> {
        let mut m = self.stat(path)?;
        if m.kind != FileKind::File {
            return Err(EACCES);
        }
        if m.hash.is_none() {
            // Listings carry no hashes; a direct stat does.
            m = self.stat_remote(path)?;
        }
        match self.call(FsRequest::Read { path: path.to_owned(), hash: m.hash }) {
            Some(ParentMsg::File(Ok(local))) => File::open(local).map_err(|_| EIO),
            Some(ParentMsg::File(Err(e))) => Err(e),
            _ => Err(EIO),
        }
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
        let Some(f) = self.st.lock().unwrap().open.get(&fh.0).cloned() else { return reply.error(Errno::EBADF) };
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
}
