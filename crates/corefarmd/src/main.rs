//! `corefarmd`: initiator daemon.
//!
//! Listens on a local socket for `corefarm` connections. Each job gets a slot:
//! a local one first (local-first), else a free slot on a helper that can run
//! it. Remote jobs run in one of two modes:
//!
//! - `Compile`: the stub preprocessed the source; the helper compiles it.
//! - `Exec`: the helper runs the original command in a sandbox and reads this
//!   machine's files through `corefarmd` (see `exports.rs` for what it may read).
//!
//! If a helper fails, it is marked down for a while and the stub runs the job
//! locally.

mod exports;
mod sched;

use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::exit;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use corefarm_proto::ipc::{self, LocalStream};
use corefarm_proto::{
    CompileJob, Conn, DaemonMsg, ExecEvent, ExecJob, HelperReply, HelperRequest, Mode, PROTOCOL_VERSION, Platform,
    StubMsg, read_frame, write_frame,
};

use crate::exports::{Exports, HashCache, JobFs, SYSTEM_ROOTS, normalize, project_root};
use crate::sched::{Helper, Scheduler, Slot, SlotGuard};

const USAGE: &str = "\
usage: corefarmd [OPTIONS]
       corefarmd gen-certs DIR

  --socket ENDPOINT    where stubs connect. Unix: socket path (default: $COREFARM_SOCKET,
                       $XDG_RUNTIME_DIR/corefarm.sock or /tmp/corefarm-<uid>.sock).
                       Windows: loopback HOST:PORT (default: $COREFARM_SOCKET or 127.0.0.1:7799)
  --local-slots N      jobs run on this machine before using helpers (default: number of CPUs)
  --helper ADDR=SLOTS  helper address and its slot count (default slots: 4); repeatable
  --export DIR         let sandboxed jobs read DIR (besides system dirs and the project); repeatable
  --tls DIR            use mutual TLS; uses DIR/ca.pem, DIR/initiator.pem, DIR/initiator.key
  --timeout SECS       max time to wait for a helper result (default: 600)

gen-certs DIR          create a farm CA and certificates for helpers and initiators in DIR";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

struct Config {
    socket: String,
    local_slots: usize,
    helpers: Vec<(String, usize)>,
    exports: Vec<PathBuf>,
    tls: Option<PathBuf>,
    timeout: Duration,
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Config> {
    let mut cfg = Config {
        socket: ipc::default_endpoint(),
        local_slots: thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
        helpers: Vec::new(),
        exports: Vec::new(),
        tls: None,
        timeout: Duration::from_secs(600),
    };
    let mut it = args;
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
            "--export" => {
                let v = value()?;
                let p = std::fs::canonicalize(&v).with_context(|| format!("--export {v}"))?;
                cfg.exports.push(p);
            }
            "--tls" => cfg.tls = Some(value()?.into()),
            "--timeout" => cfg.timeout = Duration::from_secs(value()?.parse().context("--timeout")?),
            "-h" | "--help" => {
                println!("{USAGE}");
                exit(0);
            }
            "-V" | "--version" => {
                println!("corefarmd {}", env!("CARGO_PKG_VERSION"));
                exit(0);
            }
            other => bail!("unknown argument: {other}\n{USAGE}"),
        }
    }
    Ok(cfg)
}

/// State shared by all stub connections.
struct Daemon {
    sched: Scheduler,
    hashes: HashCache,
    exports: Vec<PathBuf>,
    tls: Option<Arc<rustls::ClientConfig>>,
    timeout: Duration,
    session: u64,
}

impl Daemon {
    /// Opens a connection to a helper, over TLS when configured.
    fn connect(&self, addr: &str, timeout: Duration) -> Result<Box<dyn Conn>> {
        let sa = addr.to_socket_addrs()?.next().with_context(|| format!("cannot resolve {addr}"))?;
        let s = TcpStream::connect_timeout(&sa, CONNECT_TIMEOUT)?;
        s.set_nodelay(true)?;
        s.set_read_timeout(Some(timeout))?;
        s.set_write_timeout(Some(timeout))?;
        Ok(match &self.tls {
            Some(cfg) => Box::new(corefarm_proto::tls::connect(cfg, s)?),
            None => Box::new(s),
        })
    }

    fn probe(&self, i: usize) {
        let addr = self.sched.helper_addr(i);
        let r = (|| -> Result<_> {
            let mut c = self.connect(&addr, Duration::from_secs(5))?;
            write_frame(&mut c, &HelperRequest::Hello { version: PROTOCOL_VERSION })?;
            match read_frame(&mut c)? {
                HelperReply::Hello(info) => Ok(info),
                other => bail!("unexpected reply {other:?}"),
            }
        })();
        match r {
            Ok(info) if info.version == PROTOCOL_VERSION => {
                eprintln!(
                    "[corefarmd] helper {addr}: {}/{}, sandbox: {}, slots: {}",
                    info.platform.os,
                    info.platform.arch,
                    if info.sandbox { "yes" } else { "no" },
                    info.slots
                );
                self.sched.set_info(i, info);
            }
            Ok(info) => {
                eprintln!("[corefarmd] helper {addr} speaks protocol {}, need {PROTOCOL_VERSION}", info.version);
                self.sched.mark_down(i);
            }
            Err(e) => {
                eprintln!("[corefarmd] helper {addr} unreachable: {e:#}");
                self.sched.mark_down(i);
            }
        }
    }

    fn forward_compile(&self, addr: &str, job: CompileJob) -> Result<HelperReply> {
        let mut c = self.connect(addr, self.timeout)?;
        write_frame(&mut c, &HelperRequest::Compile { version: PROTOCOL_VERSION, job })?;
        read_frame(&mut c)
    }

    /// Runs an exec job on a helper, serving its file system requests.
    fn forward_exec(&self, addr: &str, job: ExecJob, fs: &mut JobFs) -> Result<ExecEvent> {
        let mut c = self.connect(addr, self.timeout)?;
        write_frame(&mut c, &HelperRequest::Exec { version: PROTOCOL_VERSION, job })?;
        loop {
            match read_frame(&mut c)? {
                ExecEvent::Fs(req) => write_frame(&mut c, &fs.serve(req))?,
                done => return Ok(done),
            }
        }
    }

    fn exec_remote(&self, i: usize, label: &str, mut job: ExecJob, start: Instant) -> DaemonMsg {
        let addr = self.sched.helper_addr(i);
        let Some(cwd) = normalize(&job.cwd) else { return DaemonMsg::Fallback("relative cwd".into()) };
        let project = project_root(&cwd);
        if let Some(arg) = exports::private_path_arg(&project, &job.argv) {
            let why = format!("argument {arg} points into a directory private to the sandbox");
            eprintln!("[corefarmd] fallback {label}: {why}");
            return DaemonMsg::Fallback(why);
        }
        let roots = SYSTEM_ROOTS.iter().map(PathBuf::from).chain(self.exports.iter().cloned()).chain([project.clone()]);
        let mut fs = JobFs::new(Exports::new(roots), &self.hashes);
        job.session = self.session;
        job.project = project.display().to_string();
        job.immutable = SYSTEM_ROOTS
            .iter()
            .filter(|r| Path::new(r).exists() && !project.starts_with(r))
            .map(|r| r.to_string())
            .collect();

        match self.forward_exec(&addr, job, &mut fs) {
            Ok(ExecEvent::Done(mut res)) => {
                if let Some(first) = fs.denied.first() {
                    let why = format!("job used {first}, which is not exported (add --export to allow it)");
                    eprintln!("[corefarmd] fallback {label}: {why}");
                    return DaemonMsg::Fallback(why);
                }
                if let Err(why) = exports::validate_outputs(&project, &res.outputs) {
                    eprintln!("[corefarmd] fallback {label}: {why}");
                    return DaemonMsg::Fallback(why);
                }
                res.outputs = exports::relevant_outputs(&project, res.outputs);
                eprintln!(
                    "[corefarmd] remote {addr} exec {label} {}ms (served {} KiB)",
                    start.elapsed().as_millis(),
                    fs.bytes_served / 1024
                );
                DaemonMsg::ExecDone(res)
            }
            Ok(ExecEvent::Rejected(why)) => {
                eprintln!("[corefarmd] fallback {label}: {addr} rejected job: {why}");
                DaemonMsg::Fallback(format!("{addr} rejected job: {why}"))
            }
            Ok(ExecEvent::Fs(_)) => unreachable!("forward_exec handles Fs"),
            Err(e) => {
                self.sched.mark_down(i);
                eprintln!("[corefarmd] fallback {label}: {addr}: {e:#} (helper marked down)");
                DaemonMsg::Fallback(format!("{addr}: {e:#}"))
            }
        }
    }

    fn compile_remote(&self, i: usize, label: &str, job: CompileJob, start: Instant) -> DaemonMsg {
        let addr = self.sched.helper_addr(i);
        match self.forward_compile(&addr, job) {
            Ok(HelperReply::Done(res)) => {
                eprintln!("[corefarmd] remote {addr} compile {label} {}ms", start.elapsed().as_millis());
                DaemonMsg::Done(res)
            }
            Ok(HelperReply::Rejected(why)) => {
                eprintln!("[corefarmd] fallback {label}: {addr} rejected job: {why}");
                DaemonMsg::Fallback(format!("{addr} rejected job: {why}"))
            }
            Ok(other) => DaemonMsg::Fallback(format!("{addr}: unexpected reply {other:?}")),
            Err(e) => {
                self.sched.mark_down(i);
                eprintln!("[corefarmd] fallback {label}: {addr}: {e:#} (helper marked down)");
                DaemonMsg::Fallback(format!("{addr}: {e:#}"))
            }
        }
    }

    fn handle_stub(&self, mut s: LocalStream) -> Result<()> {
        let (label, modes) = match read_frame(&mut s)? {
            StubMsg::Acquire { label, modes } => (label, modes),
            StubMsg::CacheHit { label } => {
                eprintln!("[corefarmd] cached {label}");
                return Ok(());
            }
            other => bail!("expected Acquire, got {other:?}"),
        };
        let guard = SlotGuard { sched: &self.sched, slot: self.sched.acquire(modes) };
        let start = Instant::now();

        match guard.slot {
            Slot::Local | Slot::Unmetered => {
                write_frame(&mut s, &DaemonMsg::RunLocal)?;
                // The stub keeps the connection open while the job runs;
                // EOF (stub exit) frees the slot.
                let _ = s.read(&mut [0u8; 1]);
                eprintln!("[corefarmd] local {label} {}ms", start.elapsed().as_millis());
            }
            Slot::Remote(i, mode) => {
                write_frame(&mut s, &DaemonMsg::RunRemote(mode))?;
                let reply = match (mode, read_frame(&mut s)) {
                    (Mode::Compile, Ok(StubMsg::Compile(job))) => self.compile_remote(i, &label, job, start),
                    (Mode::Exec, Ok(StubMsg::Exec(job))) => self.exec_remote(i, &label, job, start),
                    // Stub exited without sending a job, e.g. preprocessing failed.
                    (_, Err(_)) => return Ok(()),
                    (_, Ok(other)) => bail!("expected a {mode:?} job, got {other:?}"),
                };
                write_frame(&mut s, &reply)?;
            }
        }
        Ok(())
    }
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

fn session_id() -> u64 {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    nanos ^ (u64::from(std::process::id()) << 32)
}

fn run() -> Result<()> {
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().map(String::as_str) == Some("gen-certs") {
        let dir = args.nth(1).context("gen-certs needs a directory")?;
        let written = corefarm_proto::tls::generate(Path::new(&dir))?;
        for p in &written {
            println!("wrote {}", p.display());
        }
        println!(
            "\nHelpers need ca.pem, helper.pem and helper.key   (corefarm-helper --tls DIR)\n\
             Initiators need ca.pem, initiator.pem and initiator.key   (corefarmd --tls DIR)\n\
             Keep ca.key offline; it can issue certificates the whole farm trusts."
        );
        return Ok(());
    }
    let cfg = parse_args(args)?;
    let tls = match &cfg.tls {
        Some(dir) => {
            Some(corefarm_proto::tls::client_config(&corefarm_proto::tls::TlsFiles::in_dir(dir, "initiator"))?)
        }
        None => None,
    };
    let helpers = cfg.helpers.iter().map(|(a, n)| Helper::new(a.clone(), *n)).collect();
    let daemon = Arc::new(Daemon {
        sched: Scheduler::new(cfg.local_slots, helpers, Platform::current()),
        hashes: HashCache::default(),
        exports: cfg.exports.clone(),
        tls,
        timeout: cfg.timeout,
        session: session_id(),
    });

    // Learn helper capabilities before taking jobs, then keep checking.
    let probes: Vec<_> = (0..daemon.sched.helper_count())
        .map(|i| {
            let d = Arc::clone(&daemon);
            thread::spawn(move || d.probe(i))
        })
        .collect();
    for p in probes {
        let _ = p.join();
    }
    {
        let d = Arc::clone(&daemon);
        thread::spawn(move || {
            let mut round = 0u64;
            loop {
                thread::sleep(Duration::from_secs(5));
                round += 1;
                for i in 0..d.sched.helper_count() {
                    // Down or unknown helpers every 5 s, healthy ones every minute.
                    if d.sched.needs_probe(i) || round % 12 == 0 {
                        d.probe(i);
                    }
                }
            }
        });
    }

    prepare_endpoint(&cfg.socket)?;
    let listener = ipc::bind(&cfg.socket).with_context(|| format!("bind {}", cfg.socket))?;
    restrict_endpoint(&cfg.socket)?;
    eprintln!(
        "[corefarmd] listening on {} (local slots: {}, helpers: {}, tls: {})",
        cfg.socket,
        cfg.local_slots,
        cfg.helpers.iter().map(|(a, n)| format!("{a}={n}")).collect::<Vec<_>>().join(", "),
        if cfg.tls.is_some() { "yes" } else { "no" },
    );

    for conn in listener.incoming() {
        let s = match conn {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[corefarmd] accept: {e}");
                continue;
            }
        };
        let d = Arc::clone(&daemon);
        thread::spawn(move || {
            if let Err(e) = d.handle_stub(s) {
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
