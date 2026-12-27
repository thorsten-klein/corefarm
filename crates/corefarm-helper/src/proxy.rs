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
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use corefarm_proto::{ExecEvent, ExecJob, ExecResult, FsReply, FsRequest, Meta, read_frame, write_frame};
use serde::{Deserialize, Serialize};

use crate::cas::Cas;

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
    File(Result<String, i32>),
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
pub struct MetaCache {
    ttl: Duration,
    max_entries: usize,
    map: Mutex<HashMap<MetaKey, (Instant, Cached)>>,
}

impl MetaCache {
    pub fn new(ttl: Duration, max_entries: usize) -> Self {
        MetaCache { ttl, max_entries, map: Mutex::new(HashMap::new()) }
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

/// Answers one file system request from a sandbox child.
pub fn serve<C: std::io::Read + std::io::Write + ?Sized>(
    conn: &mut C,
    cas: &Cas,
    meta: &MetaCache,
    job: &ExecJob,
    req: FsRequest,
) -> Result<ParentMsg> {
    Ok(match req {
        FsRequest::Stat(path) => {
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
            ParentMsg::Stat(r)
        }
        FsRequest::ReadDir(path) => {
            let imm = is_immutable(job, &path);
            if imm {
                if let Some(Cached::Dir(r)) = meta.get(job.session, true, &path) {
                    return Ok(ParentMsg::ReadDir(r));
                }
            }
            let FsReply::ReadDir(r) = ask(conn, FsRequest::ReadDir(path.clone()))? else {
                bail!("expected ReadDir reply")
            };
            if imm && cacheable(&r) {
                meta.put(job.session, true, &path, Cached::Dir(r.clone()));
            }
            ParentMsg::ReadDir(r)
        }
        FsRequest::Read { path, hash } => {
            // Held until the blob is stored (or the fetch failed).
            let _claim = match hash.as_ref().map(|h| cas.claim(h)) {
                Some(Ok(p)) => return Ok(ParentMsg::File(Ok(p.to_string_lossy().into_owned()))),
                Some(Err(claim)) => Some(claim),
                None => None,
            };
            let FsReply::Read(r) = ask(conn, FsRequest::Read { path, hash })? else { bail!("expected Read reply") };
            match r {
                Ok(blob) => {
                    let data = blob.unpack()?;
                    match cas.put(&data, hash.as_ref()) {
                        Ok((_, p)) => ParentMsg::File(Ok(p.to_string_lossy().into_owned())),
                        Err(_) => ParentMsg::File(Err(ESTALE)),
                    }
                }
                Err(e) => ParentMsg::File(Err(e)),
            }
        }
    })
}

/// Runs an `Exec` job: spawns the sandbox child, relays until it reports a
/// result, and sends the final `ExecEvent` to `corefarmd`.
#[cfg(target_os = "linux")]
pub fn run_exec<C: std::io::Read + std::io::Write + ?Sized>(
    conn: &mut C,
    cas: &Cas,
    meta: &MetaCache,
    workdir: &Path,
    job: ExecJob,
    timeout: Duration,
) -> Result<String> {
    use std::process::{Command, Stdio};
    use std::sync::Arc;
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
    let mut from_child = std::io::BufReader::new(child.stdout.take().expect("piped"));
    let mut child_err = child.stderr.take().expect("piped");
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut child_err).take(64 * 1024).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });

    // Kill the sandbox (and with it the job) on timeout.
    let pid = child.id() as i32;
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
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        })
    };

    let label = job.label.clone();
    write_frame(&mut to_child, &ParentMsg::Job(job.clone()))?;
    let outcome = loop {
        match read_frame::<_, ChildMsg>(&mut from_child) {
            Ok(ChildMsg::Fs(req)) => {
                let reply = serve(conn, cas, meta, &job, req)?;
                write_frame(&mut to_child, &reply)?;
            }
            Ok(ChildMsg::Done(res)) => {
                let summary = format!("{label} exit={} outputs={}", res.exit_code, res.outputs.len());
                write_frame(conn, &ExecEvent::Done(res))?;
                break Ok(summary);
            }
            Ok(ChildMsg::Failed(why)) => {
                write_frame(conn, &ExecEvent::Rejected(why.clone()))?;
                break Err(why);
            }
            Err(_) => {
                let _ = child.kill();
                let status = child.wait()?;
                let stderr = err_reader.join().unwrap_or_default();
                let why = format!("sandbox ended ({status}): {}", stderr.trim());
                write_frame(conn, &ExecEvent::Rejected(why.clone()))?;
                finished.store(true, Ordering::Relaxed);
                let _ = watchdog.join();
                return Err(anyhow::anyhow!(why));
            }
        }
    };
    finished.store(true, Ordering::Relaxed);
    drop(to_child);
    let _ = child.wait();
    let _ = watchdog.join();
    let _ = err_reader.join();
    outcome.map_err(|e| anyhow::anyhow!(e))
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
                serve(&mut d, &cas, &mc, &j, FsRequest::Stat("/usr/include/a.h".into())).unwrap(),
                ParentMsg::Stat(Ok(_))
            ));
        }
        // Negative answers are cached too.
        for _ in 0..2 {
            assert!(matches!(
                serve(&mut d, &cas, &mc, &j, FsRequest::Stat("/usr/include/missing.h".into())).unwrap(),
                ParentMsg::Stat(Err(ENOENT))
            ));
        }
        // Project files are never cached.
        for _ in 0..2 {
            serve(&mut d, &cas, &mc, &j, FsRequest::Stat("/src/a.c".into())).unwrap();
        }
        assert_eq!(d.requests().len(), 4, "1 + 1 cached lookups, 2 uncached project lookups");

        // Another session does not see the cache.
        let mut j2 = job();
        j2.session = 43;
        let mut d2 = FakeDaemon::new(&[FsReply::Stat(Ok(meta(FileKind::File, None)))]);
        serve(&mut d2, &cas, &mc, &j2, FsRequest::Stat("/usr/include/a.h".into())).unwrap();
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
            let ParentMsg::File(Ok(p)) =
                serve(&mut d, &cas, &mc, &j, FsRequest::Read { path: "/src/x.h".into(), hash: Some(h) }).unwrap()
            else {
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
        let r =
            serve(&mut d, &cas, &mc, &job(), FsRequest::Read { path: "/src/x".into(), hash: Some(digest(b"orig")) })
                .unwrap();
        assert!(matches!(r, ParentMsg::File(Err(ESTALE))));
    }
}
