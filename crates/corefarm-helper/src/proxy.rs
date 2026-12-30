//! Parent side of an `Exec` job.
//!
//! The long-lived helper process spawns a sandbox child per job (see
//! `sandbox.rs`) and sits between that child and `corefarmd`: file system
//! requests from the child are answered from the helper's caches when possible
//! and forwarded to the initiator otherwise.
//!
//! ```text
//! sandboxed command ─FUSE─▶ sandbox child ─pipe─▶ this proxy ─TCP/TLS─▶ corefarmd
//!                                                  ├─ Cas (file contents, on disk)
//!                                                  └─ MetaCache (system dir metadata)
//! ```

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use corefarm_proto::chunk::{BlockRange, BlockRef};
use corefarm_proto::{
    Digest, ExecEvent, ExecJob, ExecResult, FsReply, FsRequest, HEARTBEAT, Meta, read_frame, write_frame,
};
use serde::{Deserialize, Serialize};

use crate::cas::{Cas, Claim, TryClaim};
#[cfg(target_os = "linux")]
use crate::control::{CANCELED, Cancel};

/// errno values used on the wire.
pub const ENOENT: i32 = 2;
pub const ESTALE: i32 = 116;

/// Sandbox child -> helper.
#[derive(Serialize, Deserialize, Debug)]
pub enum ChildMsg {
    Fs(FsRequest),
    Done(ExecResult),
    Failed(String),
}

/// Helper -> sandbox child.
#[derive(Serialize, Deserialize, Debug)]
pub enum ParentMsg {
    Job(ExecJob),
    Stat(Result<Meta, i32>),
    ReadDir(Result<Vec<(String, Meta)>, i32>),
    /// Path of a local file (in the content store) with the requested content.
    /// Also the answer to `Blocks` when the whole file is stored already.
    File(Result<String, i32>),
    Blocks(Result<Vec<BlockRef>, i32>),
    /// Local paths of the blocks asked for with `ReadBlocks`, in order.
    BlockFiles(Result<Vec<String>, i32>),
}

/// Whether a job gets network access: only when its initiator asks for it
/// and this helper allows it. Either side can insist on isolation.
pub fn network_allowed(helper_allows: bool, job_asks: bool) -> bool {
    helper_allows && job_asks
}

/// What one job's file reads cost, so the effect of the content store and
/// of block-wise transfer shows in the helper's log.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transfer {
    /// Sizes of the files whose content the job asked for.
    pub files: u64,
    /// Content fetched from `corefarmd`, uncompressed.
    pub fetched: u64,
    /// The same as sent over the network (compressed).
    pub wire: u64,
    pub blocks_fetched: u64,
    /// Blocks found in the content store.
    pub blocks_cached: u64,
}

impl Transfer {
    pub fn add(&mut self, o: &Transfer) {
        self.files += o.files;
        self.fetched += o.fetched;
        self.wire += o.wire;
        self.blocks_fetched += o.blocks_fetched;
        self.blocks_cached += o.blocks_cached;
    }

    pub fn summary(&self) -> String {
        let mib = |b: u64| b as f64 / (1024.0 * 1024.0);
        format!(
            "files {:.1} MiB, fetched {:.1} MiB ({:.1} MiB on the wire), blocks {} fetched / {} cached",
            mib(self.files),
            mib(self.fetched),
            mib(self.wire),
            self.blocks_fetched,
            self.blocks_cached
        )
    }
}

#[derive(Clone)]
enum Cached {
    Stat(Result<Meta, i32>),
    Dir(Result<Vec<(String, Meta)>, i32>),
}

/// Daemon session, whether it is a listing, and the path.
type MetaKey = (u64, bool, String);

/// Metadata of immutable paths (system directories), shared by all jobs of
/// one `corefarmd` session. Saves a network round trip per header lookup.
///
/// Also keeps block lists of large files by content hash: those never go
/// stale, so they are shared across sessions.
pub struct MetaCache {
    ttl: Duration,
    max_entries: usize,
    map: Mutex<HashMap<MetaKey, (Instant, Cached)>>,
    blocks: Mutex<HashMap<Digest, Arc<Vec<BlockRef>>>>,
}

/// Block lists kept in memory; at ~36 bytes per MiB of file, plenty.
const MAX_BLOCK_LISTS: usize = 10_000;

impl MetaCache {
    pub fn new(ttl: Duration, max_entries: usize) -> Self {
        MetaCache { ttl, max_entries, map: Mutex::new(HashMap::new()), blocks: Mutex::default() }
    }

    fn block_list(&self, file: &Digest) -> Option<Arc<Vec<BlockRef>>> {
        self.blocks.lock().unwrap().get(file).cloned()
    }

    fn put_block_list(&self, file: Digest, list: Arc<Vec<BlockRef>>) {
        let mut map = self.blocks.lock().unwrap();
        if map.len() >= MAX_BLOCK_LISTS {
            map.clear();
        }
        map.insert(file, list);
    }

    fn get(&self, session: u64, dir: bool, path: &str) -> Option<Cached> {
        let map = self.map.lock().unwrap();
        let (at, v) = map.get(&(session, dir, path.to_owned()))?;
        (at.elapsed() < self.ttl).then(|| v.clone())
    }

    fn put(&self, session: u64, dir: bool, path: &str, v: Cached) {
        let mut map = self.map.lock().unwrap();
        if map.len() >= self.max_entries {
            map.clear();
        }
        map.insert((session, dir, path.to_owned()), (Instant::now(), v));
    }
}

pub fn is_immutable(job: &ExecJob, path: &str) -> bool {
    job.immutable.iter().any(|p| path == p || (path.starts_with(p.as_str()) && path[p.len()..].starts_with('/')))
}

/// Only definite answers are cached; access denials must reach `corefarmd`
/// every time so it can tell that a job needed an unexported file.
fn cacheable<T>(r: &Result<T, i32>) -> bool {
    matches!(r, Ok(_) | Err(ENOENT))
}

/// One request to `corefarmd` over the job's connection.
fn ask<C: std::io::Read + std::io::Write + ?Sized>(conn: &mut C, req: FsRequest) -> Result<FsReply> {
    write_frame(conn, &ExecEvent::Fs(req))?;
    read_frame(conn)
}

fn path_string(p: PathBuf) -> String {
    p.to_string_lossy().into_owned()
}

/// Answers one file system request from a sandbox child.
pub fn serve<C: std::io::Read + std::io::Write + ?Sized>(
    conn: &mut C,
    cas: &Cas,
    meta: &MetaCache,
    job: &ExecJob,
    req: FsRequest,
    stats: &mut Transfer,
) -> Result<ParentMsg> {
    Ok(match req {
        FsRequest::Stat(path) => serve_stat(conn, meta, job, path)?,
        FsRequest::ReadDir(path) => serve_read_dir(conn, meta, job, path)?,
        FsRequest::Read { path, hash } => serve_read(conn, cas, path, hash, stats)?,
        FsRequest::Blocks { path, hash } => serve_blocks(conn, cas, meta, path, hash, stats)?,
        FsRequest::ReadBlocks { path, blocks } => {
            ParentMsg::BlockFiles(serve_read_blocks(conn, cas, &path, &blocks, stats)?)
        }
    })
}

fn serve_stat<C: std::io::Read + std::io::Write + ?Sized>(
    conn: &mut C,
    meta: &MetaCache,
    job: &ExecJob,
    path: String,
) -> Result<ParentMsg> {
    let imm = is_immutable(job, &path);
    if imm {
        if let Some(Cached::Stat(r)) = meta.get(job.session, false, &path) {
            return Ok(ParentMsg::Stat(r));
        }
    }
    let FsReply::Stat(r) = ask(conn, FsRequest::Stat(path.clone()))? else { bail!("expected Stat reply") };
    if imm && cacheable(&r) {
        meta.put(job.session, false, &path, Cached::Stat(r.clone()));
    }
    Ok(ParentMsg::Stat(r))
}

fn serve_read_dir<C: std::io::Read + std::io::Write + ?Sized>(
    conn: &mut C,
    meta: &MetaCache,
    job: &ExecJob,
    path: String,
) -> Result<ParentMsg> {
    let imm = is_immutable(job, &path);
    if imm {
        if let Some(Cached::Dir(r)) = meta.get(job.session, true, &path) {
            return Ok(ParentMsg::ReadDir(r));
        }
    }
    let FsReply::ReadDir(r) = ask(conn, FsRequest::ReadDir(path.clone()))? else { bail!("expected ReadDir reply") };
    if imm && cacheable(&r) {
        meta.put(job.session, true, &path, Cached::Dir(r.clone()));
    }
    Ok(ParentMsg::ReadDir(r))
}

fn file_len(p: &std::path::Path) -> u64 {
    std::fs::metadata(p).map_or(0, |m| m.len())
}

fn serve_read<C: std::io::Read + std::io::Write + ?Sized>(
    conn: &mut C,
    cas: &Cas,
    path: String,
    hash: Option<Digest>,
    stats: &mut Transfer,
) -> Result<ParentMsg> {
    // Held until the blob is stored (or the fetch failed).
    let _claim = match hash.as_ref().map(|h| cas.claim(h)) {
        Some(Ok(p)) => {
            stats.files += file_len(&p);
            return Ok(ParentMsg::File(Ok(path_string(p))));
        }
        Some(Err(claim)) => Some(claim),
        None => None,
    };
    let FsReply::Read(r) = ask(conn, FsRequest::Read { path, hash })? else { bail!("expected Read reply") };
    let blob = match r {
        Ok(blob) => blob,
        Err(e) => return Ok(ParentMsg::File(Err(e))),
    };
    stats.wire += blob.data.len() as u64;
    let data = blob.unpack()?;
    stats.fetched += data.len() as u64;
    stats.files += data.len() as u64;
    Ok(match cas.put(&data, hash.as_ref()) {
        Ok((_, p)) => ParentMsg::File(Ok(path_string(p))),
        Err(_) => ParentMsg::File(Err(ESTALE)),
    })
}

fn serve_blocks<C: std::io::Read + std::io::Write + ?Sized>(
    conn: &mut C,
    cas: &Cas,
    meta: &MetaCache,
    path: String,
    hash: Digest,
    stats: &mut Transfer,
) -> Result<ParentMsg> {
    // Fetched whole before (or small enough to be one block): no need to
    // go block by block.
    if let Some(p) = cas.get(&hash) {
        stats.files += file_len(&p);
        return Ok(ParentMsg::File(Ok(path_string(p))));
    }
    let list = match meta.block_list(&hash) {
        Some(l) => l,
        None => {
            let FsReply::Blocks(r) = ask(conn, FsRequest::Blocks { path, hash })? else {
                bail!("expected Blocks reply")
            };
            match r {
                Ok(l) => {
                    let l = Arc::new(l);
                    meta.put_block_list(hash, Arc::clone(&l));
                    l
                }
                Err(e) => return Ok(ParentMsg::Blocks(Err(e))),
            }
        }
    };
    stats.files += list.iter().map(|b| u64::from(b.len)).sum::<u64>();
    Ok(ParentMsg::Blocks(Ok(list.as_ref().clone())))
}

/// Local paths of `blocks`, fetching the ones not in the content store in
/// one request. Blocks another job is fetching right now are waited for
/// afterwards, once this job holds no claims (see [`Cas::try_claim`]).
fn serve_read_blocks<C: std::io::Read + std::io::Write + ?Sized>(
    conn: &mut C,
    cas: &Cas,
    path: &str,
    blocks: &[BlockRange],
    stats: &mut Transfer,
) -> Result<Result<Vec<String>, i32>> {
    let mut paths: Vec<Option<PathBuf>> = vec![None; blocks.len()];
    let mut claimed: Vec<(usize, Claim)> = Vec::new();
    let mut busy = Vec::new();
    for (i, b) in blocks.iter().enumerate() {
        match cas.try_claim(&b.hash) {
            TryClaim::Stored(p) => {
                stats.blocks_cached += 1;
                paths[i] = Some(p);
            }
            TryClaim::Claimed(c) => claimed.push((i, c)),
            TryClaim::Busy => busy.push(i),
        }
    }
    let want: Vec<usize> = claimed.iter().map(|(i, _)| *i).collect();
    if let Err(e) = fetch_blocks(conn, cas, path, blocks, &want, &mut paths, stats)? {
        return Ok(Err(e));
    }
    drop(claimed);
    for i in busy {
        match cas.claim(&blocks[i].hash) {
            Ok(p) => {
                stats.blocks_cached += 1;
                paths[i] = Some(p);
            }
            // The other job's fetch failed; try ourselves.
            Err(_claim) => {
                if let Err(e) = fetch_blocks(conn, cas, path, blocks, &[i], &mut paths, stats)? {
                    return Ok(Err(e));
                }
            }
        }
    }
    Ok(Ok(paths.into_iter().map(|p| path_string(p.expect("every block resolved"))).collect()))
}

/// Fetches `blocks[i]` for every `i` in `want` and stores them. The outer
/// error is a broken connection; the inner one an errno for the job.
fn fetch_blocks<C: std::io::Read + std::io::Write + ?Sized>(
    conn: &mut C,
    cas: &Cas,
    path: &str,
    blocks: &[BlockRange],
    want: &[usize],
    paths: &mut [Option<PathBuf>],
    stats: &mut Transfer,
) -> Result<Result<(), i32>> {
    if want.is_empty() {
        return Ok(Ok(()));
    }
    let req = FsRequest::ReadBlocks { path: path.to_owned(), blocks: want.iter().map(|&i| blocks[i]).collect() };
    let FsReply::ReadBlocks(r) = ask(conn, req)? else { bail!("expected ReadBlocks reply") };
    let blobs = match r {
        Ok(b) if b.len() == want.len() => b,
        Ok(_) => bail!("ReadBlocks reply has the wrong number of blocks"),
        Err(e) => return Ok(Err(e)),
    };
    for (&i, blob) in want.iter().zip(blobs) {
        stats.wire += blob.data.len() as u64;
        let data = blob.unpack()?;
        stats.fetched += data.len() as u64;
        stats.blocks_fetched += 1;
        match cas.put(&data, Some(&blocks[i].hash)) {
            Ok((_, p)) => paths[i] = Some(p),
            Err(_) => return Ok(Err(ESTALE)),
        }
    }
    Ok(Ok(()))
}

/// Runs an `Exec` job: spawns the sandbox child, relays until it reports a
/// result, and sends the final `ExecEvent` to `corefarmd`. `job` already
/// says whether it may use the network (see [`network_allowed`]). Returns a
/// summary for the log, and what the job's reads cost even when it failed.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
pub fn run_exec<C: std::io::Read + std::io::Write + ?Sized>(
    conn: &mut C,
    cas: &Cas,
    meta: &MetaCache,
    workdir: &Path,
    job: ExecJob,
    timeout: Duration,
    cancel: &Cancel,
    stats: &mut Transfer,
) -> Result<String> {
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    static NEXT_JOB: AtomicU64 = AtomicU64::new(0);
    let jobdir = workdir.join(format!("sandbox-{}-{}", std::process::id(), NEXT_JOB.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&jobdir)?;
    let _cleanup = RemoveDir(&jobdir);

    let mut child = Command::new("/proc/self/exe")
        .arg("sandbox")
        .arg(&jobdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut to_child = child.stdin.take().expect("piped");
    let from_child = std::io::BufReader::new(child.stdout.take().expect("piped"));
    let mut child_err = child.stderr.take().expect("piped");
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut child_err).take(64 * 1024).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });

    // Kill the sandbox (and with it the job) on timeout.
    let pid = child.id() as i32;
    cancel.started(child.id());
    let finished = Arc::new(AtomicBool::new(false));
    let watchdog = {
        let finished = Arc::clone(&finished);
        std::thread::spawn(move || {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if finished.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if !finished.load(Ordering::Relaxed) {
                kill_job(pid);
            }
        })
    };

    write_frame(&mut to_child, &ParentMsg::Job(job.clone()))?;
    let from_child = child_messages(from_child);
    let relayed = relay(conn, cas, meta, &job, &from_child, &mut to_child, cancel, stats);
    cancel.ended();
    let outcome = match relayed {
        Ok(Relayed::Done(summary)) => Ok(summary),
        Ok(Relayed::Failed(why)) => Err(anyhow::anyhow!(why)),
        Ok(Relayed::ChildGone) => {
            let _ = child.kill();
            let status = child.wait()?;
            let stderr = err_reader.join().unwrap_or_default();
            let why = if cancel.asked() {
                CANCELED.to_owned()
            } else {
                format!("sandbox ended ({status}): {}", stderr.trim())
            };
            // The initiator may be gone as well; the job is over either way.
            let _ = write_frame(conn, &ExecEvent::Rejected(why.clone()));
            finished.store(true, Ordering::Relaxed);
            let _ = watchdog.join();
            return Err(anyhow::anyhow!(why));
        }
        // The initiator went away (it ran the job locally, or gave up):
        // stop the job instead of letting it run until the timeout.
        Err(e) => {
            kill_job(pid);
            Err(e.context("initiator connection lost"))
        }
    };
    finished.store(true, Ordering::Relaxed);
    drop(to_child);
    let _ = child.wait();
    let _ = watchdog.join();
    let _ = err_reader.join();
    outcome
}

/// Kills a sandbox and all programs of its job. The sandbox goes last: it
/// adopts programs whose parent is gone, so they are found here too.
#[cfg(target_os = "linux")]
pub fn kill_job(sandbox: i32) {
    // A program may start another one while the list is read: look again.
    for _ in 0..100 {
        let programs = descendants(sandbox);
        if programs.is_empty() {
            break;
        }
        for pid in programs {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    unsafe { libc::kill(sandbox, libc::SIGKILL) };
}

/// The running programs below process `root`, without `root` itself.
#[cfg(target_os = "linux")]
fn descendants(root: i32) -> Vec<i32> {
    let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
    let all: Vec<(i32, i32)> = entries
        .flatten()
        .filter_map(|e| {
            let pid = e.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read(e.path().join("stat")).ok()?;
            Some((pid, running_parent(&String::from_utf8_lossy(&stat))?))
        })
        .collect();
    let mut found = vec![root];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next];
        found.extend(all.iter().filter(|(_, p)| *p == parent).map(|(pid, _)| *pid));
        next += 1;
    }
    found.split_off(1)
}

/// The parent in a `/proc/<pid>/stat` line; `None` if the process has ended.
/// The name before it is in brackets and may contain spaces and brackets.
#[cfg(target_os = "linux")]
fn running_parent(stat: &str) -> Option<i32> {
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    let state = fields.next()?;
    let parent = fields.next()?.parse().ok()?;
    (!matches!(state, "Z" | "X")).then_some(parent)
}

/// How relaying a job's messages ended.
#[cfg(target_os = "linux")]
enum Relayed {
    /// Finished; the summary for the log.
    Done(String),
    /// The sandbox reported a failure, already passed on.
    Failed(String),
    /// The sandbox stopped talking without a result.
    ChildGone,
}

/// Messages from the sandbox child, read on their own thread so the relay
/// can send heartbeats while the child is quiet.
#[cfg(target_os = "linux")]
fn child_messages<R: std::io::Read + Send + 'static>(mut from_child: R) -> std::sync::mpsc::Receiver<Result<ChildMsg>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        loop {
            let msg = read_frame::<_, ChildMsg>(&mut from_child);
            let more = matches!(msg, Ok(ChildMsg::Fs(_)));
            if tx.send(msg).is_err() || !more {
                return;
            }
        }
    });
    rx
}

/// Passes the child's file system requests on and its result back, with a
/// heartbeat to `corefarmd` whenever the child is quiet for [`HEARTBEAT`].
/// Errors are problems talking to `corefarmd`.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn relay<C: std::io::Read + std::io::Write + ?Sized, W: std::io::Write>(
    conn: &mut C,
    cas: &Cas,
    meta: &MetaCache,
    job: &ExecJob,
    from_child: &std::sync::mpsc::Receiver<Result<ChildMsg>>,
    to_child: &mut W,
    cancel: &Cancel,
    stats: &mut Transfer,
) -> Result<Relayed> {
    use std::sync::mpsc::RecvTimeoutError;
    loop {
        let msg = match from_child.recv_timeout(HEARTBEAT) {
            Ok(Ok(msg)) => msg,
            Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => return Ok(Relayed::ChildGone),
            Err(RecvTimeoutError::Timeout) => {
                write_frame(conn, &ExecEvent::Working)?;
                continue;
            }
        };
        match msg {
            ChildMsg::Fs(req) => {
                let reply = serve(conn, cas, meta, job, req, stats)?;
                if write_frame(to_child, &reply).is_err() {
                    return Ok(Relayed::ChildGone);
                }
            }
            // Its program was killed: that is not the result of the job.
            ChildMsg::Done(_) if cancel.asked() => return Ok(Relayed::ChildGone),
            ChildMsg::Done(res) => {
                let summary = format!(
                    "{} exit={} outputs={} network={} ({})",
                    job.label,
                    res.exit_code,
                    res.outputs.len(),
                    if job.allow_network { "yes" } else { "isolated" },
                    stats.summary()
                );
                write_frame(conn, &ExecEvent::Done(res))?;
                return Ok(Relayed::Done(summary));
            }
            ChildMsg::Failed(why) => {
                write_frame(conn, &ExecEvent::Rejected(why.clone()))?;
                return Ok(Relayed::Failed(why));
            }
        }
    }
}

struct RemoveDir<'a>(&'a Path);

impl Drop for RemoveDir<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0);
    }
}

// Exec mode (the only user) is Linux-only; blobs are read-only files, which
// Windows refuses to delete.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use corefarm_proto::chunk::BlockRef;
    use corefarm_proto::{Blob, FileKind, digest};
    use std::collections::VecDeque;
    use std::io::Write;

    /// Fake corefarmd: records requests, answers from a queue.
    struct FakeDaemon {
        sent: Vec<u8>,
        replies: VecDeque<u8>,
    }

    impl FakeDaemon {
        fn new(replies: &[FsReply]) -> Self {
            let mut buf = Vec::new();
            for r in replies {
                write_frame(&mut buf, r).unwrap();
            }
            FakeDaemon { sent: Vec::new(), replies: buf.into() }
        }
        fn requests(&self) -> Vec<FsRequest> {
            let mut s = self.sent.as_slice();
            let mut out = Vec::new();
            while !s.is_empty() {
                match read_frame::<_, ExecEvent>(&mut s).unwrap() {
                    ExecEvent::Fs(r) => out.push(r),
                    other => panic!("unexpected {other:?}"),
                }
            }
            out
        }
    }

    impl Read for FakeDaemon {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.replies.read(buf)
        }
    }

    impl Write for FakeDaemon {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.sent.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn job() -> ExecJob {
        ExecJob {
            argv: vec!["/usr/bin/true".into()],
            env: vec![],
            cwd: "/src".into(),
            uid: 1,
            gid: 1,
            umask: 0o22,
            label: "t".into(),
            session: 42,
            immutable: vec!["/usr".into()],
            project: "/src".into(),
            allow_network: false,
        }
    }

    fn meta(kind: FileKind, hash: Option<[u8; 32]>) -> Meta {
        Meta { kind, size: 3, mode: 0o644, uid: 0, gid: 0, mtime_ns: 0, target: None, hash }
    }

    fn cas(tag: &str) -> Cas {
        let d = std::env::temp_dir().join(format!("corefarm-proxy-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        Cas::open(d, 1 << 30).unwrap()
    }

    #[test]
    fn immutable_prefixes() {
        let j = job();
        assert!(is_immutable(&j, "/usr"));
        assert!(is_immutable(&j, "/usr/include/stdio.h"));
        assert!(!is_immutable(&j, "/usrx/file"));
        assert!(!is_immutable(&j, "/src/a.c"));
    }

    #[test]
    fn caches_immutable_metadata_per_session() {
        let cas = cas("meta");
        let mc = MetaCache::new(Duration::from_secs(60), 1000);
        let j = job();
        let mut d = FakeDaemon::new(&[
            FsReply::Stat(Ok(meta(FileKind::File, None))),
            FsReply::Stat(Err(ENOENT)),
            FsReply::Stat(Ok(meta(FileKind::File, None))),
            FsReply::Stat(Ok(meta(FileKind::File, None))),
        ]);
        for _ in 0..3 {
            assert!(matches!(
                serve(&mut d, &cas, &mc, &j, FsRequest::Stat("/usr/include/a.h".into()), &mut Transfer::default())
                    .unwrap(),
                ParentMsg::Stat(Ok(_))
            ));
        }
        // Negative answers are cached too.
        for _ in 0..2 {
            assert!(matches!(
                serve(
                    &mut d,
                    &cas,
                    &mc,
                    &j,
                    FsRequest::Stat("/usr/include/missing.h".into()),
                    &mut Transfer::default()
                )
                .unwrap(),
                ParentMsg::Stat(Err(ENOENT))
            ));
        }
        // Project files are never cached.
        for _ in 0..2 {
            serve(&mut d, &cas, &mc, &j, FsRequest::Stat("/src/a.c".into()), &mut Transfer::default()).unwrap();
        }
        assert_eq!(d.requests().len(), 4, "1 + 1 cached lookups, 2 uncached project lookups");

        // Another session does not see the cache.
        let mut j2 = job();
        j2.session = 43;
        let mut d2 = FakeDaemon::new(&[FsReply::Stat(Ok(meta(FileKind::File, None)))]);
        serve(&mut d2, &cas, &mc, &j2, FsRequest::Stat("/usr/include/a.h".into()), &mut Transfer::default()).unwrap();
        assert_eq!(d2.requests().len(), 1);
    }

    #[test]
    fn reads_go_through_content_store() {
        let cas = cas("read");
        let mc = MetaCache::new(Duration::from_secs(60), 1000);
        let j = job();
        let content = b"int x;".to_vec();
        let h = digest(&content);
        let mut d = FakeDaemon::new(&[FsReply::Read(Ok(Blob::pack(&content)))]);
        for _ in 0..3 {
            let ParentMsg::File(Ok(p)) = serve(
                &mut d,
                &cas,
                &mc,
                &j,
                FsRequest::Read { path: "/src/x.h".into(), hash: Some(h) },
                &mut Transfer::default(),
            )
            .unwrap() else {
                panic!("expected file")
            };
            assert_eq!(std::fs::read(p).unwrap(), content);
        }
        assert_eq!(d.requests().len(), 1, "fetched once, then served from the store");
    }

    #[test]
    fn content_mismatch_is_stale() {
        let cas = cas("stale");
        let mc = MetaCache::new(Duration::from_secs(60), 1000);
        let mut d = FakeDaemon::new(&[FsReply::Read(Ok(Blob::pack(b"changed")))]);
        let r = serve(
            &mut d,
            &cas,
            &mc,
            &job(),
            FsRequest::Read { path: "/src/x".into(), hash: Some(digest(b"orig")) },
            &mut Transfer::default(),
        )
        .unwrap();
        assert!(matches!(r, ParentMsg::File(Err(ESTALE))));
    }

    #[test]
    fn network_needs_both_sides() {
        assert!(!network_allowed(false, false));
        assert!(!network_allowed(false, true), "helper forbids");
        assert!(!network_allowed(true, false), "job did not ask");
        assert!(network_allowed(true, true));
    }

    fn range(data: &[u8], offset: u64) -> BlockRange {
        BlockRange { offset, len: data.len() as u32, hash: digest(data) }
    }

    #[test]
    fn block_lists_are_cached_by_content() {
        let cas = cas("lists");
        let mc = MetaCache::new(Duration::from_secs(60), 1000);
        let list = vec![BlockRef { len: 3, hash: digest(b"abc") }, BlockRef { len: 3, hash: digest(b"def") }];
        let file = digest(b"abcdef");
        let mut d = FakeDaemon::new(&[FsReply::Blocks(Ok(list.clone()))]);
        let mut t = Transfer::default();
        for session in [1, 2] {
            let mut j = job();
            j.session = session;
            let req = FsRequest::Blocks { path: "/src/big".into(), hash: file };
            let ParentMsg::Blocks(Ok(got)) = serve(&mut d, &cas, &mc, &j, req, &mut t).unwrap() else { panic!() };
            assert_eq!(got, list);
        }
        assert_eq!(d.requests().len(), 1, "block lists never go stale");
        assert_eq!(t.files, 12);

        // Once the whole file is stored, it is served as such.
        cas.put(b"abcdef", None).unwrap();
        let req = FsRequest::Blocks { path: "/src/big".into(), hash: file };
        assert!(matches!(serve(&mut d, &cas, &mc, &job(), req, &mut t).unwrap(), ParentMsg::File(Ok(_))));
    }

    #[test]
    fn only_missing_blocks_are_fetched() {
        let cas = cas("blocks");
        let mc = MetaCache::new(Duration::from_secs(60), 1000);
        // Version 1 of a file: blocks a, b. Version 2: a, c (b changed).
        let (a, b, c) = (b"aaaa".as_slice(), b"bbbb".as_slice(), b"cccc".as_slice());
        let mut d = FakeDaemon::new(&[
            FsReply::ReadBlocks(Ok(vec![Blob::pack(a), Blob::pack(b)])),
            FsReply::ReadBlocks(Ok(vec![Blob::pack(c)])),
        ]);
        let mut t = Transfer::default();
        let v1 = FsRequest::ReadBlocks { path: "/src/f".into(), blocks: vec![range(a, 0), range(b, 4)] };
        let ParentMsg::BlockFiles(Ok(p1)) = serve(&mut d, &cas, &mc, &job(), v1, &mut t).unwrap() else { panic!() };
        assert_eq!(std::fs::read(&p1[1]).unwrap(), b);
        let v2 = FsRequest::ReadBlocks { path: "/src/f".into(), blocks: vec![range(a, 0), range(c, 4)] };
        let ParentMsg::BlockFiles(Ok(p2)) = serve(&mut d, &cas, &mc, &job(), v2, &mut t).unwrap() else { panic!() };
        assert_eq!(p2[0], p1[0], "unchanged block reused");
        assert_eq!(std::fs::read(&p2[1]).unwrap(), c);
        let reqs = d.requests();
        assert_eq!(reqs.len(), 2);
        assert!(matches!(&reqs[1], FsRequest::ReadBlocks { blocks, .. } if blocks == &[range(c, 4)]));
        assert_eq!((t.blocks_fetched, t.blocks_cached, t.fetched), (3, 1, 12));
    }

    #[test]
    fn corrupt_block_is_stale() {
        let cas = cas("badblock");
        let mc = MetaCache::new(Duration::from_secs(60), 1000);
        let mut d = FakeDaemon::new(&[FsReply::ReadBlocks(Ok(vec![Blob::pack(b"evil")]))]);
        let req = FsRequest::ReadBlocks { path: "/src/f".into(), blocks: vec![range(b"good", 0)] };
        let r = serve(&mut d, &cas, &mc, &job(), req, &mut Transfer::default()).unwrap();
        assert!(matches!(r, ParentMsg::BlockFiles(Err(ESTALE))));
        assert!(cas.get(&digest(b"evil")).is_none());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn parent_of_a_running_process() {
        assert_eq!(running_parent("12 (sh) S 7 12 12 0"), Some(7));
        assert_eq!(running_parent("12 (a) b (c) R 8 12"), Some(8));
        assert_eq!(running_parent("12 (sh) Z 7 12 12 0"), None);
        assert_eq!(running_parent("12 (sh) X 7 12 12 0"), None);
        assert_eq!(running_parent("12 (sh"), None);
        assert_eq!(running_parent(""), None);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn kills_programs_started_by_the_job() {
        let script = "sh -c 'sleep 60; :' & exec sleep 60";
        let mut sandbox = std::process::Command::new("sh").args(["-c", script]).spawn().unwrap();
        let root = sandbox.id() as i32;
        let deadline = Instant::now() + Duration::from_secs(10);
        while descendants(root).len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let programs = descendants(root);
        assert_eq!(programs.len(), 2, "sh and sleep");
        kill_job(root);
        assert!(!sandbox.wait().unwrap().success());
        let runs = |pid: &i32| {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            running_parent(&stat).is_some()
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while programs.iter().any(runs) {
            assert!(Instant::now() < deadline, "still running");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
