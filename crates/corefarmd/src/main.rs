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
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use corefarm_proto::failover::{self, RECHECK_PRIMARY};
use corefarm_proto::ipc::{self, LocalStream};
use corefarm_proto::{
    CompileJob, Conn, CoordReply, CoordRequest, DaemonMsg, ExecEvent, ExecJob, HelperReply, HelperRequest, JobOutcome,
    JobReport, Mode, PAUSED_PREFIX, PROTOCOL_VERSION, Platform, StubMsg, read_frame, write_frame,
};

use crate::exports::{Exports, HashCache, JobFs, SYSTEM_ROOTS, normalize, project_root};
use crate::sched::{Helper, LaneGuard, Lanes, Scheduler, Slot, SlotGuard};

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
  --coordinator ADDR   get helpers from a coordinator (host:port) and report jobs to it;
                       several (comma-separated or repeated) are tried in order
  --pool NAME          use only the coordinator's helpers of this pool (default: default)
  --priority N         weight in the coordinator's fair share of helper slots (default: 1)
  --allow-network      ask helpers to give exec jobs network access (granted only by
                       helpers started with --allow-network; default: isolated)
  --config FILE        config file (default: $COREFARM_CONFIG, ~/.config/corefarm/config.toml,
                       /etc/corefarm/config.toml); options override it

gen-certs DIR          create a farm CA and certificates for helpers and initiators in DIR";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

struct Config {
    socket: String,
    local_slots: usize,
    helpers: Vec<(String, usize)>,
    exports: Vec<PathBuf>,
    tls: Option<PathBuf>,
    timeout: Duration,
    coordinators: Vec<String>,
    pool: Option<String>,
    priority: Option<u32>,
    allow_network: bool,
}

/// Defaults, overridden by the config file's `[daemon]` section, overridden
/// by command line options. `--helper` and `--export` on the command line
/// replace the lists from the file.
fn parse_args(args: Vec<String>) -> Result<Config> {
    let file = config_file(&args)?.daemon;
    let mut cfg = Config {
        // Same order as the `corefarm` wrapper: $COREFARM_SOCKET, then the file.
        socket: std::env::var("COREFARM_SOCKET")
            .ok()
            .filter(|p| !p.is_empty())
            .or(file.socket)
            .unwrap_or_else(ipc::default_endpoint),
        local_slots: file
            .local_slots
            .unwrap_or_else(|| thread::available_parallelism().map(std::num::NonZero::get).unwrap_or(1)),
        helpers: file
            .helpers
            .iter()
            .map(|h| corefarm_proto::config::parse_helper(h, 4))
            .collect::<Result<_>>()
            .context("[daemon] helpers")?,
        exports: file
            .exports
            .iter()
            .map(|p| std::fs::canonicalize(p).with_context(|| format!("[daemon] exports: {}", p.display())))
            .collect::<Result<_>>()?,
        tls: file.tls,
        timeout: Duration::from_secs(file.timeout.unwrap_or(600)),
        coordinators: failover::parse_list(&file.coordinator),
        pool: file.pool,
        priority: file.priority,
        allow_network: file.allow_network.unwrap_or(false),
    };
    let (mut cli_helpers, mut cli_exports, mut cli_coords) = (Vec::new(), Vec::new(), Vec::new());
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--config" => {
                value()?;
            }
            "--coordinator" => cli_coords.push(value()?),
            "--pool" => cfg.pool = Some(value()?),
            "--priority" => cfg.priority = Some(value()?.parse().context("--priority")?),
            "--socket" => cfg.socket = value()?,
            "--local-slots" => cfg.local_slots = value()?.parse().context("--local-slots")?,
            "--helper" => cli_helpers.push(corefarm_proto::config::parse_helper(&value()?, 4).context("--helper")?),
            "--export" => {
                let v = value()?;
                let p = std::fs::canonicalize(&v).with_context(|| format!("--export {v}"))?;
                cli_exports.push(p);
            }
            "--tls" => cfg.tls = Some(value()?.into()),
            "--timeout" => cfg.timeout = Duration::from_secs(value()?.parse().context("--timeout")?),
            "--allow-network" => cfg.allow_network = true,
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
    if !cli_helpers.is_empty() {
        cfg.helpers = cli_helpers;
    }
    if !cli_exports.is_empty() {
        cfg.exports = cli_exports;
    }
    if !cli_coords.is_empty() {
        cfg.coordinators = failover::parse_list(&cli_coords);
    }
    if cfg.priority == Some(0) {
        bail!("--priority must be at least 1");
    }
    Ok(cfg)
}

/// The config file named by `--config`, or the default one.
fn config_file(args: &[String]) -> Result<corefarm_proto::config::Config> {
    match args.iter().position(|a| a == "--config") {
        Some(i) => {
            let path = args.get(i + 1).context("--config needs a value")?;
            corefarm_proto::config::Config::from_file(Path::new(path))
        }
        None => corefarm_proto::config::Config::load_strict(),
    }
}

/// Finished jobs waiting to be sent to the coordinator.
const MAX_PENDING_REPORTS: usize = 10_000;

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Where and how a finished job ran, for the coordinator.
struct Ran {
    outcome: JobOutcome,
    lane: Option<u32>,
    success: bool,
    served_bytes: u64,
}

/// How this daemon registers with the coordinator.
struct CoordLink {
    addrs: Vec<String>,
    pool: Option<String>,
    priority: Option<u32>,
    local_slots: u32,
}

/// State shared by all stub connections.
struct Daemon {
    sched: Scheduler,
    hashes: HashCache,
    exports: Vec<PathBuf>,
    tls: Option<Arc<rustls::ClientConfig>>,
    timeout: Duration,
    session: u64,
    /// Ask helpers for network access for every exec job.
    allow_network: bool,
    lanes: Lanes,
    /// `Some` when a coordinator is configured.
    reports: Option<Mutex<Vec<JobReport>>>,
}

impl Daemon {
    fn report(&self, label: &str, start: Instant, ran: Ran) {
        if let Some(r) = &self.reports {
            let millis = start.elapsed().as_millis() as u64;
            let mut r = r.lock().unwrap();
            if r.len() < MAX_PENDING_REPORTS {
                r.push(JobReport {
                    label: label.to_owned(),
                    outcome: ran.outcome,
                    started_ms: now_ms().saturating_sub(millis),
                    millis,
                    served_bytes: ran.served_bytes,
                    lane: ran.lane,
                    success: ran.success,
                });
            }
        }
    }

    /// A rejection because the helper paused itself: skip it for a while.
    fn note_rejection(&self, i: usize, why: &str) {
        if why.starts_with(PAUSED_PREFIX) {
            self.sched.mark_down(i);
        }
    }

    fn register(&self, addr: &str, link: &CoordLink) -> Result<Box<dyn Conn>> {
        let mut c = self.connect(addr, Duration::from_secs(30))?;
        write_frame(
            &mut c,
            &CoordRequest::DaemonRegister {
                version: PROTOCOL_VERSION,
                name: initiator_name(),
                pool: link.pool.clone(),
                priority: link.priority,
                local_slots: link.local_slots,
            },
        )?;
        match read_frame(&mut c)? {
            CoordReply::Welcome => Ok(c),
            CoordReply::Rejected(why) => bail!("rejected: {why}"),
            other => bail!("unexpected reply {other:?}"),
        }
    }

    /// One coordinator session with the first coordinator that answers:
    /// register, then report jobs and demand every two seconds and get the
    /// helper list back. Returns `Ok` to go back to the first coordinator
    /// after a while on a standby. While no coordinator answers, the helpers
    /// from the last list stay in use.
    fn coordinator_session(&self, link: &CoordLink, logged: &mut bool) -> Result<()> {
        let (idx, mut c) = failover::first_reachable(&link.addrs, |a| self.register(a, link))?;
        let addr = &link.addrs[idx];
        if idx == 0 {
            eprintln!("[corefarmd] connected to coordinator {addr}");
        } else {
            eprintln!("[corefarmd] connected to coordinator {addr} (standby; {} unreachable)", link.addrs[0]);
        }
        *logged = false;
        let since = Instant::now();
        loop {
            if idx > 0 && since.elapsed() >= RECHECK_PRIMARY {
                return Ok(());
            }
            let reports = self.reports.as_ref().map(|r| std::mem::take(&mut *r.lock().unwrap())).unwrap_or_default();
            write_frame(&mut c, &CoordRequest::DaemonReport { reports, demand: self.sched.demand() })?;
            match read_frame(&mut c)? {
                CoordReply::Helpers { helpers, max_remote } => {
                    for line in self.sched.sync_coordinator(&helpers, max_remote) {
                        eprintln!("[corefarmd] {line}");
                    }
                }
                other => bail!("unexpected reply {other:?}"),
            }
            thread::sleep(Duration::from_secs(2));
        }
    }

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
                let msvc: Vec<String> =
                    info.toolchains.iter().map(|t| format!(", {} {}", t.kind.driver(), t.version)).collect();
                eprintln!(
                    "[corefarmd] helper {addr}: {}/{}, sandbox: {}, slots: {}{}",
                    info.platform.os,
                    info.platform.arch,
                    if info.sandbox { "yes" } else { "no" },
                    info.slots,
                    msvc.concat()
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

    fn exec_remote(&self, i: usize, label: &str, mut job: ExecJob, start: Instant, served: &mut u64) -> DaemonMsg {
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
        job.allow_network |= self.allow_network;
        job.project = project.display().to_string();
        job.immutable = SYSTEM_ROOTS
            .iter()
            .filter(|r| Path::new(r).exists() && !project.starts_with(r))
            .map(|r| r.to_string())
            .collect();

        let r = self.forward_exec(&addr, job, &mut fs);
        *served = fs.bytes_served;
        match r {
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
                    "[corefarmd] remote {addr} exec {label} {}ms (served {} KiB, {} KiB on the wire)",
                    start.elapsed().as_millis(),
                    fs.bytes_served / 1024,
                    fs.wire_bytes / 1024
                );
                DaemonMsg::ExecDone(res)
            }
            Ok(ExecEvent::Rejected(why)) => {
                self.note_rejection(i, &why);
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
                self.note_rejection(i, &why);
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
        let (label, modes, need) = match read_frame(&mut s)? {
            StubMsg::Acquire { label, modes } => (label, modes, None),
            StubMsg::AcquireMsvc { label, modes, need } => (label, modes, Some(need)),
            StubMsg::CacheHit { label } => {
                eprintln!("[corefarmd] cached {label}");
                let ran = Ran { outcome: JobOutcome::Cached, lane: None, success: true, served_bytes: 0 };
                self.report(&label, Instant::now(), ran);
                return Ok(());
            }
            other => bail!("expected Acquire, got {other:?}"),
        };
        let guard = SlotGuard { sched: &self.sched, slot: self.sched.acquire_with(modes, need.as_ref()) };
        let start = Instant::now();

        match guard.slot {
            Slot::Local | Slot::Unmetered => {
                let lane = LaneGuard::new(&self.lanes, "");
                write_frame(&mut s, &DaemonMsg::RunLocal)?;
                // The stub keeps the connection open while the job runs and
                // says how it ended; EOF (stub exit) frees the slot.
                let success = match read_frame(&mut s) {
                    Ok(StubMsg::LocalDone { exit_code }) => exit_code == 0,
                    _ => true,
                };
                let _ = s.read(&mut [0u8; 1]);
                eprintln!("[corefarmd] local {label} {}ms", start.elapsed().as_millis());
                let ran = Ran { outcome: JobOutcome::Local, lane: Some(lane.lane), success, served_bytes: 0 };
                self.report(&label, start, ran);
            }
            Slot::Remote(i, mode) => {
                let addr = self.sched.helper_addr(i);
                let lane = LaneGuard::new(&self.lanes, &addr);
                write_frame(&mut s, &DaemonMsg::RunRemote(mode))?;
                let mut served = 0;
                let reply = match (mode, read_frame(&mut s)) {
                    (Mode::Compile, Ok(StubMsg::Compile(mut job))) => {
                        // MSVC jobs: tell the helper which of its toolchains matched.
                        if let Some(kind) = need.as_ref().and_then(|n| self.sched.helper_toolchain(i, n)) {
                            job.compiler = kind.driver().to_owned();
                        }
                        self.compile_remote(i, &label, job, start)
                    }
                    (Mode::Exec, Ok(StubMsg::Exec(job))) => self.exec_remote(i, &label, job, start, &mut served),
                    // Stub exited without sending a job, e.g. preprocessing failed.
                    (_, Err(_)) => return Ok(()),
                    (_, Ok(other)) => bail!("expected a {mode:?} job, got {other:?}"),
                };
                let (outcome, success) = match &reply {
                    DaemonMsg::Fallback(why) => (JobOutcome::FallbackFrom { helper: addr, reason: why.clone() }, true),
                    DaemonMsg::Done(r) => (JobOutcome::Remote { helper: addr, mode }, r.exit_code == 0),
                    DaemonMsg::ExecDone(r) => (JobOutcome::Remote { helper: addr, mode }, r.exit_code == 0),
                    _ => (JobOutcome::Remote { helper: addr, mode }, true),
                };
                let ran = Ran { outcome, lane: Some(lane.lane), success, served_bytes: served };
                self.report(&label, start, ran);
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

/// `corefarmd gen-certs DIR`.
fn gen_certs(dir: Option<String>) -> Result<()> {
    let dir = dir.context("gen-certs needs a directory")?;
    let written = corefarm_proto::tls::generate(Path::new(&dir))?;
    for p in &written {
        println!("wrote {}", p.display());
    }
    println!(
        "\nHelpers need ca.pem, helper.pem and helper.key   (corefarm-helper --tls DIR)\n\
         Initiators need ca.pem, initiator.pem and initiator.key   (corefarmd --tls DIR)\n\
         Keep ca.key offline; it can issue certificates the whole farm trusts."
    );
    Ok(())
}

/// Keeps a session with a coordinator, reconnecting every 5 s.
fn spawn_coordinator(d: Arc<Daemon>, link: CoordLink) {
    thread::spawn(move || {
        let mut logged = false;
        loop {
            match d.coordinator_session(&link, &mut logged) {
                Ok(()) => continue,
                Err(e) if !logged => {
                    eprintln!("[corefarmd] coordinator: {e:#} (keeping the last helper list)");
                    logged = true;
                }
                Err(_) => {}
            }
            thread::sleep(Duration::from_secs(5));
        }
    });
}

/// Learns helper capabilities before taking jobs, then keeps checking.
fn start_probes(daemon: &Arc<Daemon>) {
    let probes: Vec<_> = (0..daemon.sched.helper_count())
        .map(|i| {
            let d = Arc::clone(daemon);
            thread::spawn(move || d.probe(i))
        })
        .collect();
    for p in probes {
        let _ = p.join();
    }
    let d = Arc::clone(daemon);
    thread::spawn(move || {
        let mut round = 0u64;
        loop {
            thread::sleep(Duration::from_secs(5));
            round += 1;
            for i in 0..d.sched.helper_count() {
                // Down or unknown helpers every 5 s, healthy ones every minute.
                if d.sched.needs_probe(i) || (round % 12 == 0 && d.sched.is_static(i)) {
                    d.probe(i);
                }
            }
        }
    });
}

fn run() -> Result<()> {
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().map(String::as_str) == Some("gen-certs") {
        return gen_certs(args.nth(1));
    }
    let cfg = parse_args(args.collect())?;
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
        allow_network: cfg.allow_network,
        lanes: Lanes::default(),
        reports: (!cfg.coordinators.is_empty()).then(|| Mutex::new(Vec::new())),
    });
    if !cfg.coordinators.is_empty() {
        let link = CoordLink {
            addrs: cfg.coordinators.clone(),
            pool: cfg.pool.clone(),
            priority: cfg.priority,
            local_slots: cfg.local_slots as u32,
        };
        spawn_coordinator(Arc::clone(&daemon), link);
    }

    start_probes(&daemon);

    prepare_endpoint(&cfg.socket)?;
    let listener = ipc::bind(&cfg.socket).with_context(|| format!("bind {}", cfg.socket))?;
    restrict_endpoint(&cfg.socket)?;
    eprintln!(
        "[corefarmd] listening on {} (local slots: {}, helpers: {}, coordinator: {}, tls: {})",
        cfg.socket,
        cfg.local_slots,
        cfg.helpers.iter().map(|(a, n)| format!("{a}={n}")).collect::<Vec<_>>().join(", "),
        if cfg.coordinators.is_empty() { "none".into() } else { cfg.coordinators.join(",") },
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

/// How this initiator shows up in the coordinator: `user@host`.
fn initiator_name() -> String {
    let user = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "user".into());
    let host = std::env::var("HOSTNAME")
        .ok()
        .or_else(|| first_line("/proc/sys/kernel/hostname"))
        .or_else(|| first_line("/etc/hostname"))
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "localhost".into());
    format!("{user}@{host}")
}

/// First line of a file that is neither empty nor a `#` comment.
fn first_line(path: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_owned)
}

fn main() {
    if let Err(e) = run() {
        eprintln!("corefarmd: {e:#}");
        exit(1);
    }
}
