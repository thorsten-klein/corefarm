//! `corefarmd`: initiator daemon.
//!
//! Listens on a unix socket for `corefarm` connections. Each job gets a slot:
//! a local one first (local-first), else a free helper slot. Remote jobs are
//! forwarded to the helper over TCP. If a helper fails, it is marked down for
//! a while and the stub is told to compile locally.

use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::process::exit;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use corefarm_proto::ipc::{self, LocalStream};
use corefarm_proto::{
    CompileJob, DaemonMsg, HelperReply, HelperRequest, PROTOCOL_VERSION, StubMsg, read_frame, write_frame,
};

const USAGE: &str = "\
usage: corefarmd [--socket ENDPOINT] [--local-slots N] [--helper HOST:PORT[=SLOTS]]... [--timeout SECS]

  --socket ENDPOINT    where stubs connect. Unix: socket path (default: $COREFARM_SOCKET,
                       $XDG_RUNTIME_DIR/corefarm.sock or /tmp/corefarm-<uid>.sock).
                       Windows: loopback HOST:PORT (default: $COREFARM_SOCKET or 127.0.0.1:7799)
  --local-slots N      jobs run on this machine before using helpers (default: number of CPUs)
  --helper ADDR=SLOTS  helper address and its slot count (default slots: 4); repeatable
  --timeout SECS       max time to wait for a helper result (default: 600)";

const HELPER_DOWN_FOR: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

struct Config {
    socket: String,
    local_slots: usize,
    helpers: Vec<(String, usize)>,
    timeout: Duration,
}

fn parse_args() -> Result<Config> {
    let mut cfg = Config {
        socket: ipc::default_endpoint(),
        local_slots: thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
        helpers: Vec::new(),
        timeout: Duration::from_secs(600),
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut value = || it.next().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--socket" => cfg.socket = value()?,
            "--local-slots" => cfg.local_slots = value()?.parse().context("--local-slots")?,
            "--helper" => {
                let v = value()?;
                let (addr, slots) = match v.split_once('=') {
                    Some((addr, slots)) => (addr.to_owned(), slots.parse().context("--helper slots")?),
                    None => (v, 4),
                };
                cfg.helpers.push((addr, slots));
            }
            "--timeout" => cfg.timeout = Duration::from_secs(value()?.parse().context("--timeout")?),
            "-h" | "--help" => {
                println!("{USAGE}");
                exit(0);
            }
            other => bail!("unknown argument: {other}\n{USAGE}"),
        }
    }
    Ok(cfg)
}

#[derive(Clone, Copy, Debug)]
enum Slot {
    Local,
    /// Local run that doesn't count against slots: used when there are no
    /// local slots and no helper is up, so jobs never wait forever.
    Unmetered,
    Remote(usize),
}

struct Helper {
    addr: String,
    free: usize,
    down_until: Option<Instant>,
}

impl Helper {
    fn is_up(&self, now: Instant) -> bool {
        self.down_until.is_none_or(|t| t <= now)
    }
}

struct State {
    local_free: usize,
    helpers: Vec<Helper>,
}

struct Scheduler {
    local_total: usize,
    state: Mutex<State>,
    cv: Condvar,
}

impl Scheduler {
    fn new(cfg: &Config) -> Self {
        let helpers = cfg
            .helpers
            .iter()
            .map(|(addr, slots)| Helper { addr: addr.clone(), free: *slots, down_until: None })
            .collect();
        Scheduler {
            local_total: cfg.local_slots,
            state: Mutex::new(State { local_free: cfg.local_slots, helpers }),
            cv: Condvar::new(),
        }
    }

    fn acquire(&self) -> Slot {
        let mut st = self.state.lock().unwrap();
        loop {
            let now = Instant::now();
            if st.local_free > 0 {
                st.local_free -= 1;
                return Slot::Local;
            }
            let best = st
                .helpers
                .iter()
                .enumerate()
                .filter(|(_, h)| h.free > 0 && h.is_up(now))
                .max_by_key(|(_, h)| h.free)
                .map(|(i, _)| i);
            if let Some(i) = best {
                st.helpers[i].free -= 1;
                return Slot::Remote(i);
            }
            if self.local_total == 0 && !st.helpers.iter().any(|h| h.is_up(now)) {
                return Slot::Unmetered;
            }
            // Timeout so that helpers coming back from "down" are noticed.
            st = self.cv.wait_timeout(st, Duration::from_millis(500)).unwrap().0;
        }
    }

    fn release(&self, slot: Slot) {
        let mut st = self.state.lock().unwrap();
        match slot {
            Slot::Local => st.local_free += 1,
            Slot::Remote(i) => st.helpers[i].free += 1,
            Slot::Unmetered => return,
        }
        drop(st);
        self.cv.notify_one();
    }

    fn mark_down(&self, i: usize) {
        self.state.lock().unwrap().helpers[i].down_until = Some(Instant::now() + HELPER_DOWN_FOR);
    }

    fn helper_addr(&self, i: usize) -> String {
        self.state.lock().unwrap().helpers[i].addr.clone()
    }
}

struct SlotGuard<'a> {
    sched: &'a Scheduler,
    slot: Slot,
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.sched.release(self.slot);
    }
}

fn log(what: &str, source: &str, start: Instant) {
    eprintln!("[corefarmd] {what} {source} {}ms", start.elapsed().as_millis());
}

fn handle_stub(sched: &Scheduler, timeout: Duration, mut s: LocalStream) -> Result<()> {
    let source = match read_frame(&mut s)? {
        StubMsg::Acquire { source } => source,
        other => bail!("expected Acquire, got {other:?}"),
    };
    let guard = SlotGuard { sched, slot: sched.acquire() };
    let start = Instant::now();

    match guard.slot {
        Slot::Local | Slot::Unmetered => {
            write_frame(&mut s, &DaemonMsg::RunLocal)?;
            // The stub keeps the connection open while the compiler runs;
            // EOF (stub exit) frees the slot.
            let _ = s.read(&mut [0u8; 1]);
            log("local", &source, start);
        }
        Slot::Remote(i) => {
            write_frame(&mut s, &DaemonMsg::RunRemote)?;
            let job = match read_frame(&mut s) {
                Ok(StubMsg::Compile(job)) => job,
                // Stub exited without sending a job, e.g. preprocessing failed.
                Err(_) => return Ok(()),
                Ok(other) => bail!("expected Compile, got {other:?}"),
            };
            let addr = sched.helper_addr(i);
            let reply = match forward(&addr, job, timeout) {
                Ok(HelperReply::Done(res)) => {
                    log(&format!("remote {addr}"), &source, start);
                    DaemonMsg::Done(res)
                }
                Ok(HelperReply::Rejected(why)) => {
                    eprintln!("[corefarmd] fallback {source}: {addr} rejected job: {why}");
                    DaemonMsg::Fallback(format!("{addr} rejected job: {why}"))
                }
                Err(e) => {
                    sched.mark_down(i);
                    eprintln!("[corefarmd] fallback {source}: {addr}: {e:#} (helper marked down)");
                    DaemonMsg::Fallback(format!("{addr}: {e:#}"))
                }
            };
            write_frame(&mut s, &reply)?;
        }
    }
    Ok(())
}

fn forward(addr: &str, job: CompileJob, timeout: Duration) -> Result<HelperReply> {
    let sa = addr.to_socket_addrs()?.next().with_context(|| format!("cannot resolve {addr}"))?;
    let mut s = TcpStream::connect_timeout(&sa, CONNECT_TIMEOUT)?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    write_frame(&mut s, &HelperRequest::Compile { version: PROTOCOL_VERSION, job })?;
    read_frame(&mut s)
}

/// Unix: removes a socket left over from a previous run, refusing to touch
/// anything that isn't a socket or that another daemon still listens on.
#[cfg(unix)]
fn prepare_endpoint(path: &str) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    let Ok(meta) = std::fs::symlink_metadata(path) else { return Ok(()) };
    if !meta.file_type().is_socket() {
        bail!("{path} exists and is not a socket");
    }
    if ipc::connect(path).is_ok() {
        bail!("another corefarmd is already listening on {path}");
    }
    std::fs::remove_file(path).with_context(|| format!("remove stale socket {path}"))
}

/// Windows: the endpoint is loopback TCP. Refuse anything else, since stubs
/// trust whatever answers on it.
#[cfg(not(unix))]
fn prepare_endpoint(addr: &str) -> Result<()> {
    let ip = addr.to_socket_addrs()?.next().with_context(|| format!("cannot resolve {addr}"))?.ip();
    if !ip.is_loopback() {
        bail!("--socket must be a loopback address on this platform, got {addr}");
    }
    Ok(())
}

#[cfg(unix)]
fn restrict_endpoint(path: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).context("chmod socket")
}

#[cfg(not(unix))]
fn restrict_endpoint(_addr: &str) -> Result<()> {
    Ok(())
}

fn run() -> Result<()> {
    let cfg = parse_args()?;
    prepare_endpoint(&cfg.socket)?;
    let listener = ipc::bind(&cfg.socket).with_context(|| format!("bind {}", cfg.socket))?;
    restrict_endpoint(&cfg.socket)?;
    eprintln!(
        "[corefarmd] listening on {} (local slots: {}, helpers: {})",
        cfg.socket,
        cfg.local_slots,
        cfg.helpers.iter().map(|(a, n)| format!("{a}={n}")).collect::<Vec<_>>().join(", "),
    );

    let sched = Arc::new(Scheduler::new(&cfg));
    for conn in listener.incoming() {
        let s = match conn {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[corefarmd] accept: {e}");
                continue;
            }
        };
        let sched = Arc::clone(&sched);
        let timeout = cfg.timeout;
        thread::spawn(move || {
            if let Err(e) = handle_stub(&sched, timeout, s) {
                eprintln!("[corefarmd] stub connection: {e:#}");
            }
        });
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("corefarmd: {e:#}");
        exit(1);
    }
}
