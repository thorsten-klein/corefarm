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
//! locally. Late jobs are also started locally, failed ones retried locally
//! (see `watch.rs`).

mod command;
mod denials;
mod exports;
mod own;
mod sched;
mod status;
mod toolchain;
mod update;
mod watch;
mod workspace;

use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::exit;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use corefarm_proto::failover::{self, RECHECK_PRIMARY};
use corefarm_proto::ipc::{self, LocalStream};
use corefarm_proto::names::{host_name, initiator_name};
use corefarm_proto::status::BuildTag;
use corefarm_proto::{
    CompileJob, Conn, CoordReply, CoordRequest, DaemonMsg, ExecEvent, ExecJob, ExecRules, HelperReply, HelperRequest,
    JobOutcome, JobReport, JobScope, Mode, PAUSED_PREFIX, PROTOCOL_VERSION, Platform, StubMsg, read_frame,
    read_frame_with, write_frame, write_frame_with,
};

use crate::denials::Denials;
use crate::exports::{Access, Exports, HashCache, JobFs, SYSTEM_ROOTS, normalize};
use crate::sched::{Helper, LaneGuard, Lanes, Need, Scheduler, Slot, SlotGuard};
use crate::toolchain::Toolchains;
use crate::watch::{Cancel, History, Policy};
use crate::workspace::{Projects, Rules};
use corefarm_proto::gcc::MatchMode;

const USAGE: &str = "\
usage: corefarmd [OPTIONS]

  --socket ENDPOINT    where stubs connect. Unix: socket path (default: $COREFARM_SOCKET,
                       $XDG_RUNTIME_DIR/corefarm.sock or /tmp/corefarm-<uid>.sock).
                       Windows: loopback HOST:PORT (default: $COREFARM_SOCKET or 127.0.0.1:7799)
  --local-slots N      jobs run on this machine before using helpers (default:
                       $COREFARM_LOCAL_SLOTS, else the number of CPUs)
  --helper ADDR=SLOTS  helper address and its slot count (default slots: 4); repeatable
  --export DIR         let sandboxed jobs read DIR (besides system dirs, the project and the
                       compiler's own installation); repeatable
  --tls DIR            use mutual TLS; uses DIR/ca.pem, DIR/initiator.pem, DIR/initiator.key
  --timeout SECS       give up on a remote attempt after SECS; the job then runs locally
                       (default: 300)
  --stall-timeout SECS a helper that sends no heartbeat for SECS counts as stopped (default: 10)
  --straggler-secs N   start a remote job locally as well once it runs longer than
                       max(N, 4 x the median of comparable jobs); first result wins (default: 30)
  --no-speculate       never start late remote jobs locally as well
  --no-local-retry     report remote failures as they are instead of retrying them locally
  --coordinator ADDR   get helpers from a coordinator (host:port) and report jobs to it;
                       several (comma-separated or repeated) are tried in order
  --pool NAME          use only the coordinator's helpers of this pool (default: default)
  --priority N         weight in the coordinator's fair share of helper slots (default: 1)
  --allow-network      ask helpers to give exec jobs network access (granted only by
                       helpers started with --allow-network; default: isolated)
  --toolchain-match M  GCC compile jobs go to helpers with the same compiler: \"version\"
                       (target, version, --version banner; default) or \"exact\" (also
                       identical binaries, i.e. the same install on the same OS)
  --config FILE        config file (default: $COREFARM_CONFIG, ~/.config/corefarm/config.toml,
                       /etc/corefarm/config.toml); options override it";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

struct Config {
    socket: String,
    local_slots: usize,
    helpers: Vec<(String, usize)>,
    exports: Vec<PathBuf>,
    tls: Option<PathBuf>,
    policy: Policy,
    coordinators: Vec<String>,
    pool: Option<String>,
    priority: Option<u32>,
    allow_network: bool,
    toolchain_match: MatchMode,
    auto_export_toolchain: bool,
    project_markers: Vec<String>,
    detect_workspace: bool,
    /// The config file in use, for `corefarm doctor`.
    config_file: Option<PathBuf>,
    update: corefarm_proto::updater::Policy,
}

/// Defaults, overridden by the config file's `[daemon]` section, overridden
/// by command line options. `--helper` and `--export` on the command line
/// replace the lists from the file.
fn parse_args(args: Vec<String>) -> Result<Config> {
    let file = config_file(&args)?.daemon;
    let policy = Policy::new(&file);
    let mut cfg = Config {
        // Same order as the `corefarm` wrapper: $COREFARM_SOCKET, then the file.
        socket: std::env::var("COREFARM_SOCKET")
            .ok()
            .filter(|p| !p.is_empty())
            .or(file.socket)
            .unwrap_or_else(ipc::default_endpoint),
        local_slots: watch::env_number("COREFARM_LOCAL_SLOTS")
            .or(file.local_slots)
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
            .map(|p| exports::with_links(p).with_context(|| format!("[daemon] exports: {}", p.display())))
            .collect::<Result<Vec<_>>>()?
            .concat(),
        policy,
        tls: file.tls,
        coordinators: failover::parse_list(&file.coordinator),
        pool: file.pool,
        priority: file.priority,
        allow_network: file.allow_network.unwrap_or(false),
        toolchain_match: match file.toolchain_match.as_deref() {
            Some(m) => MatchMode::parse(m).map_err(anyhow::Error::msg).context("[daemon] toolchain_match")?,
            None => MatchMode::default(),
        },
        auto_export_toolchain: file.auto_export_toolchain.unwrap_or(true),
        project_markers: file.project_markers.clone(),
        detect_workspace: file.detect_workspace.unwrap_or(true),
        config_file: match args.iter().position(|a| a == "--config") {
            Some(i) => args.get(i + 1).map(PathBuf::from),
            None => corefarm_proto::config::Config::path(),
        },
        update: corefarm_proto::updater::Policy::new(
            file.auto_update,
            corefarm_proto::updater::Install::OnRequest,
            file.update_version,
        ),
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
                cli_exports.extend(exports::with_links(Path::new(&v)).with_context(|| format!("--export {v}"))?);
            }
            "--tls" => cfg.tls = Some(value()?.into()),
            "--timeout" => cfg.policy.timeout = Duration::from_secs(value()?.parse().context("--timeout")?),
            "--stall-timeout" => {
                cfg.policy.stall = Duration::from_secs(value()?.parse::<u64>().context("--stall-timeout")?.max(3));
            }
            "--straggler-secs" => {
                cfg.policy.straggler = Duration::from_secs(value()?.parse().context("--straggler-secs")?);
            }
            "--no-speculate" => cfg.policy.speculate = false,
            "--no-local-retry" => cfg.policy.retry_failed_locally = false,
            "--allow-network" => cfg.allow_network = true,
            "--toolchain-match" => cfg.toolchain_match = MatchMode::parse(&value()?).map_err(anyhow::Error::msg)?,
            "-h" | "--help" => {
                println!("{USAGE}");
                exit(0);
            }
            "-V" | "--version" => {
                println!("corefarmd {}", corefarm_proto::VERSION);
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
/// Size of their commands. Further jobs are reported without one.
const MAX_PENDING_COMMANDS: usize = 16 << 20;

#[derive(Default)]
struct Pending {
    reports: Vec<JobReport>,
    /// The command of each report, for jobs that were given to a helper.
    commands: Vec<Option<String>>,
    command_bytes: usize,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Where and how a finished job ran, for the coordinator.
struct Ran {
    outcome: JobOutcome,
    lane: Option<u32>,
    success: bool,
    served_bytes: u64,
    /// Of a job given to a helper.
    command: Option<String>,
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
    policy: Policy,
    /// Durations of recent remote jobs, to tell when one is late.
    history: History,
    session: u64,
    /// Ask helpers for network access for every exec job.
    allow_network: bool,
    toolchain_match: MatchMode,
    lanes: Lanes,
    /// `Some` when a coordinator is configured.
    reports: Option<Mutex<Pending>>,
    projects: Projects,
    /// Project roots already logged.
    seen_projects: Mutex<std::collections::HashSet<PathBuf>>,
    toolchains: Toolchains,
    denials: Denials,
    /// For `corefarm doctor`.
    facts: status::Facts,
    notes: status::Notes,
}

/// An exec job ready to go to a helper.
struct Prepared {
    job: ExecJob,
    project: PathBuf,
    exports: Exports,
}

impl Daemon {
    fn report(&self, label: &str, build: Option<&BuildTag>, start: Instant, ran: Ran) {
        if let Some(r) = &self.reports {
            let millis = start.elapsed().as_millis() as u64;
            let mut r = r.lock().unwrap();
            if r.reports.len() < MAX_PENDING_REPORTS {
                let command = ran.command.filter(|c| r.command_bytes + c.len() <= MAX_PENDING_COMMANDS);
                r.command_bytes += command.as_ref().map_or(0, String::len);
                r.commands.push(command);
                r.reports.push(JobReport {
                    label: label.to_owned(),
                    outcome: ran.outcome,
                    started_ms: now_ms().saturating_sub(millis),
                    millis,
                    served_bytes: ran.served_bytes,
                    lane: ran.lane,
                    success: ran.success,
                    build: build.cloned(),
                });
            }
        }
    }

    /// A rejection because the helper paused itself: skip it for a while.
    fn note_rejection(&self, i: usize, why: &str) {
        if why.starts_with(PAUSED_PREFIX) {
            self.notes.helper_failed(&self.sched.helper_addr(i), why.to_owned());
            self.sched.mark_down(i);
        }
    }

    fn register(&self, addr: &str, link: &CoordLink) -> Result<Box<dyn Conn>> {
        let mut c = self.connect(addr, Duration::from_secs(30))?;
        write_frame_with(
            &mut c,
            &CoordRequest::DaemonRegister {
                version: PROTOCOL_VERSION,
                name: initiator_name(),
                pool: link.pool.clone(),
                priority: link.priority,
                local_slots: link.local_slots,
            },
            &corefarm_proto::machine::info(),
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
        self.notes.coordinator_connected(addr);
        corefarm_proto::updater::check_soon();
        if idx == 0 {
            eprintln!("[corefarmd] connected to coordinator {addr}");
        } else {
            eprintln!("[corefarmd] connected to coordinator {addr} (standby; {} unreachable)", link.addrs[0]);
        }
        *logged = false;
        // Without local slots, the own helper is the only one that uses this machine.
        let mut own = (link.local_slots > 0).then(|| own::OwnHelper::new(host_name()));
        let since = Instant::now();
        loop {
            if idx > 0 && since.elapsed() >= RECHECK_PRIMARY {
                return Ok(());
            }
            let done = self.reports.as_ref().map(|r| std::mem::take(&mut *r.lock().unwrap())).unwrap_or_default();
            let report = CoordRequest::DaemonReport { reports: done.reports, demand: self.sched.demand() };
            write_frame_with(&mut c, &report, &done.commands)?;
            match read_frame(&mut c)? {
                CoordReply::Helpers { mut helpers, max_remote } => {
                    let offered = helpers.len();
                    self.notes.switched_off(offered == 0 && max_remote == Some(0));
                    for line in own.iter_mut().flat_map(|o| o.remove(&mut helpers)) {
                        eprintln!("[corefarmd] {line}");
                    }
                    self.notes.own_helper(helpers.len() < offered);
                    for line in self.sched.sync_coordinator(&helpers, max_remote) {
                        eprintln!("[corefarmd] {line}");
                    }
                }
                CoordReply::UpdateNow => corefarm_proto::updater::install_now(),
                other => bail!("unexpected reply {other:?}"),
            }
            thread::sleep(Duration::from_secs(2));
        }
    }

    /// Opens a connection to a helper, over TLS when configured.
    fn connect(&self, addr: &str, timeout: Duration) -> Result<Box<dyn Conn>> {
        self.wrap(tcp(addr, timeout)?)
    }

    /// A connection for one job: reads and writes time out after the stall
    /// timeout (helpers send heartbeats), and `cancel` can cut it.
    fn connect_job(&self, addr: &str, cancel: &Cancel) -> Result<Box<dyn Conn>> {
        let s = tcp(addr, self.policy.stall)?;
        cancel.attach(&s);
        self.wrap(s)
    }

    fn wrap(&self, s: TcpStream) -> Result<Box<dyn Conn>> {
        Ok(match &self.tls {
            Some(cfg) => Box::new(corefarm_proto::tls::connect(cfg, s)?),
            None => Box::new(s),
        })
    }

    /// Turns a timed-out read into a message users can act on.
    fn explain(&self, e: anyhow::Error) -> anyhow::Error {
        if watch::is_timeout(&e) {
            anyhow::anyhow!("no heartbeat for {} s (helper stopped or unreachable)", self.policy.stall.as_secs())
        } else {
            e
        }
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
                let msvc: Vec<String> = info
                    .toolchains
                    .iter()
                    .map(|t| format!(", {} {}", t.kind.driver(), t.version))
                    .chain(info.gcc_toolchains.iter().map(|t| {
                        format!(", {} {} for {}", t.drivers.first().map_or("gcc", String::as_str), t.version, t.target)
                    }))
                    .collect();
                eprintln!(
                    "[corefarmd] helper {addr}: {}/{}, sandbox: {}, slots: {}{}",
                    info.platform.os,
                    info.platform.arch,
                    if info.sandbox { "yes" } else { "no" },
                    info.slots,
                    msvc.concat()
                );
                self.notes.helper_ok(&addr);
                self.sched.set_info(i, info);
            }
            Ok(info) => {
                let why = format!("speaks protocol {}, need {PROTOCOL_VERSION}", info.version);
                eprintln!("[corefarmd] helper {addr} {why}");
                self.notes.helper_failed(&addr, why);
                self.sched.mark_down(i);
            }
            Err(e) => {
                eprintln!("[corefarmd] helper {addr} unreachable: {e:#}");
                self.notes.helper_failed(&addr, format!("unreachable: {e:#}"));
                self.sched.mark_down(i);
            }
        }
    }

    fn forward_compile(&self, addr: &str, job: CompileJob, cancel: &Cancel) -> Result<HelperReply> {
        let mut c = self.connect_job(addr, cancel)?;
        write_frame(&mut c, &HelperRequest::Compile { version: PROTOCOL_VERSION, job })?;
        loop {
            match read_frame(&mut c).map_err(|e| self.explain(e))? {
                HelperReply::Working => {}
                reply => return Ok(reply),
            }
        }
    }

    /// Runs an exec job on a helper, serving its file system requests.
    fn forward_exec(&self, addr: &str, job: ExecJob, fs: &mut JobFs, cancel: &Cancel) -> Result<ExecEvent> {
        let mut c = self.connect_job(addr, cancel)?;
        write_frame(&mut c, &HelperRequest::Exec { version: PROTOCOL_VERSION, job })?;
        loop {
            match read_frame(&mut c).map_err(|e| self.explain(e))? {
                ExecEvent::Fs(req) => write_frame(&mut c, &fs.serve(req))?,
                ExecEvent::Working => {}
                done => return Ok(done),
            }
        }
    }

    /// A failed remote attempt: the helper is marked down, unless the attempt
    /// was cancelled on purpose (the job already finished locally).
    fn remote_error(&self, i: usize, label: &str, addr: &str, e: &anyhow::Error, cancel: &Cancel) -> DaemonMsg {
        if cancel.is_cancelled() {
            return DaemonMsg::Fallback("remote attempt cancelled".into());
        }
        self.sched.mark_down(i);
        eprintln!("[corefarmd] fallback {label}: {addr}: {e:#} (helper marked down)");
        DaemonMsg::Fallback(format!("{addr}: {e:#}"))
    }

    /// Directories from the stub's `COREFARM_EXPORT` that exist.
    fn scope_exports(label: &str, scope: &JobScope) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for e in &scope.exports {
            match exports::with_links(Path::new(e)) {
                Ok(p) => out.extend(p),
                Err(err) => eprintln!("[corefarmd] {label}: COREFARM_EXPORT {e}: {err}"),
            }
        }
        out
    }

    /// The job's project, logged the first time it shows up.
    fn project_for(&self, cwd: &Path, scope: &JobScope) -> PathBuf {
        let requested = scope.project.as_deref().and_then(|p| std::fs::canonicalize(p).ok());
        let found = self.projects.find(cwd, requested.as_deref());
        if self.seen_projects.lock().unwrap().insert(found.root.clone()) {
            eprintln!("[corefarmd] project {} (found by: {})", found.root.display(), found.why);
        }
        found.root
    }

    /// Works out what the job may read and write, or why it runs locally.
    fn prepare_exec(&self, label: &str, mut job: ExecJob, scope: &JobScope) -> Result<Prepared, String> {
        let cwd = normalize(&job.cwd).ok_or("relative cwd")?;
        let project = self.project_for(&cwd, scope);
        if let Some(arg) = exports::private_path_arg(&project, &cwd, &job.argv) {
            return Err(format!("{arg} is in a directory private to each machine, outside the project"));
        }
        let program = job.argv.first().cloned().unwrap_or_default();
        let toolchain = self.toolchains.exports_for(&program);
        let roots = SYSTEM_ROOTS
            .iter()
            .map(PathBuf::from)
            .chain(self.exports.iter().cloned())
            .chain(Self::scope_exports(label, scope))
            .chain(toolchain.iter().cloned())
            .chain([project.clone()]);
        let exports = Exports::new(roots);
        if let Some(why) = self.denials.check(&job.argv, &exports) {
            return Err(why);
        }
        job.session = self.session;
        job.allow_network |= self.allow_network;
        job.project = project.display().to_string();
        job.immutable = SYSTEM_ROOTS
            .iter()
            .filter(|r| Path::new(r).exists() && !project.starts_with(r))
            .map(|r| r.to_string())
            // A toolchain doesn't change while the daemon runs, either.
            .chain(
                toolchain
                    .iter()
                    .filter(|t| !project.starts_with(t) && !t.starts_with(&project))
                    .map(|t| t.display().to_string()),
            )
            .collect();
        Ok(Prepared { job, project, exports })
    }

    fn exec_remote(&self, i: usize, label: &str, job: ExecJob, scope: &JobScope, cancel: &Cancel) -> (DaemonMsg, u64) {
        let start = Instant::now();
        let addr = self.sched.helper_addr(i);
        let Prepared { job, project, exports } = match self.prepare_exec(label, job, scope) {
            Ok(p) => p,
            Err(why) => {
                eprintln!("[corefarmd] fallback {label}: {why}");
                return (DaemonMsg::Fallback(why), 0);
            }
        };
        let argv = job.argv.clone();
        let mut fs = JobFs::new(exports, &self.hashes);
        let r = self.forward_exec(&addr, job, &mut fs, cancel);
        let ctx = ExecCtx { i, label, addr: &addr, argv: &argv, project: &project, start };
        let msg = match r {
            Ok(ExecEvent::Done(res)) => self.exec_done(&ctx, &fs, res),
            Ok(ExecEvent::Rejected(why)) => self.exec_rejected(&ctx, &fs, &why),
            Ok(ExecEvent::Fs(_) | ExecEvent::Working) => unreachable!("forward_exec handles these"),
            Err(e) => self.remote_error(i, label, &addr, &e, cancel),
        };
        (msg, fs.bytes_served)
    }

    fn exec_done(&self, ctx: &ExecCtx, fs: &JobFs, mut res: corefarm_proto::ExecResult) -> DaemonMsg {
        if let Some(first) = fs.denied.first() {
            return self.denied_fallback(ctx, Path::new(first));
        }
        if let Err(why) = exports::validate_outputs(ctx.project, &res.outputs) {
            eprintln!("[corefarmd] fallback {}: {why}", ctx.label);
            return DaemonMsg::Fallback(why);
        }
        res.outputs = exports::relevant_outputs(ctx.project, res.outputs);
        eprintln!(
            "[corefarmd] remote {} exec {} {}ms (served {} KiB, {} KiB on the wire)",
            ctx.addr,
            ctx.label,
            ctx.start.elapsed().as_millis(),
            fs.bytes_served / 1024,
            fs.wire_bytes / 1024
        );
        DaemonMsg::ExecDone(res)
    }

    /// A helper refused or couldn't start the job. When that is because it
    /// needed an unexported path (the compiler itself, often), say which.
    fn exec_rejected(&self, ctx: &ExecCtx, fs: &JobFs, why: &str) -> DaemonMsg {
        let program = ctx.argv.first().map(PathBuf::from).unwrap_or_default();
        let denied = match fs.denied.first() {
            Some(d) => Some(PathBuf::from(d)),
            None => (fs.exports.classify(&program) != Access::Allowed && program.exists()).then_some(program),
        };
        if let Some(d) = denied {
            return self.denied_fallback(ctx, &d);
        }
        self.note_rejection(ctx.i, why);
        eprintln!("[corefarmd] fallback {}: {} rejected job: {why}", ctx.label, ctx.addr);
        DaemonMsg::Fallback(format!("{} rejected job: {why}", ctx.addr))
    }

    fn denied_fallback(&self, ctx: &ExecCtx, denied: &Path) -> DaemonMsg {
        let home = self.toolchains.home.as_deref();
        let why = denials::message(denied, ctx.project, home);
        let prefix = ctx
            .argv
            .first()
            .and_then(|p| std::fs::canonicalize(p).ok())
            .and_then(|real| toolchain::install_prefix(&real));
        self.denials.remember(ctx.argv, denied, prefix.as_deref(), &why);
        eprintln!("[corefarmd] fallback {}: {why}", ctx.label);
        DaemonMsg::Fallback(why)
    }

    fn compile_remote(&self, i: usize, label: &str, job: CompileJob, cancel: &Cancel) -> DaemonMsg {
        let start = Instant::now();
        let addr = self.sched.helper_addr(i);
        match self.forward_compile(&addr, job, cancel) {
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
            Err(e) => self.remote_error(i, label, &addr, &e, cancel),
        }
    }

    fn handle_stub(&self, mut s: LocalStream) -> Result<()> {
        let (build, first) = match read_frame(&mut s)? {
            StubMsg::Tagged { build, msg } => (Some(build), *msg),
            msg => (None, msg),
        };
        let build = build.as_ref();
        let (label, modes, need) = match first {
            StubMsg::Acquire { label, modes } => (label, modes, None),
            StubMsg::AcquireMsvc { label, modes, need } => (label, modes, Some(Need::Msvc(need))),
            StubMsg::AcquireGcc { label, modes, need } => {
                (label, modes, Some(Need::Gcc(self.toolchain_match.apply(need))))
            }
            StubMsg::Capacity => {
                let (local, remote) = self.sched.capacity();
                write_frame(&mut s, &DaemonMsg::Capacity { local: local as u32, remote: remote as u32 })?;
                return Ok(());
            }
            StubMsg::CacheHit { label } => {
                eprintln!("[corefarmd] cached {label}");
                let ran =
                    Ran { outcome: JobOutcome::Cached, lane: None, success: true, served_bytes: 0, command: None };
                self.report(&label, build, Instant::now(), ran);
                return Ok(());
            }
            StubMsg::Status { cwd, paths } => {
                let project = normalize(&cwd).map(|c| self.project_for(&c, &JobScope::default()));
                let st = status::status(&self.facts, &self.sched, &self.notes, project, &paths);
                return write_frame(&mut s, &DaemonMsg::Status(Box::new(st)));
            }
            other => bail!("expected Acquire, got {other:?}"),
        };
        let guard = SlotGuard { sched: &self.sched, slot: self.sched.acquire_with(modes, need.as_ref()) };
        match guard.slot {
            Slot::Local | Slot::Unmetered => {
                let why = self.sched.missing_toolchain(modes, need.as_ref());
                self.run_local(s, &label, build, why)?;
            }
            Slot::Remote(i, mode) => self.serve_remote(&mut s, i, mode, &label, build, need.as_ref())?,
        }
        Ok(())
    }

    /// Lets the stub run the job here; `why` explains when a helper would
    /// have been wanted.
    fn run_local(&self, mut s: LocalStream, label: &str, build: Option<&BuildTag>, why: Option<String>) -> Result<()> {
        let start = Instant::now();
        let lane = LaneGuard::new(&self.lanes, "");
        let msg = match &why {
            Some(w) => DaemonMsg::RunLocalBecause(w.clone()),
            None => DaemonMsg::RunLocal,
        };
        write_frame(&mut s, &msg)?;
        // The stub keeps the connection open while the job runs and
        // says how it ended; EOF (stub exit) frees the slot.
        let success = match read_frame(&mut s) {
            Ok(StubMsg::LocalDone { exit_code }) => exit_code == 0,
            _ => true,
        };
        let _ = s.read(&mut [0u8; 1]);
        let because = why.map(|w| format!(" ({w})")).unwrap_or_default();
        eprintln!("[corefarmd] local {label} {}ms{because}", start.elapsed().as_millis());
        let ran = Ran { outcome: JobOutcome::Local, lane: Some(lane.lane), success, served_bytes: 0, command: None };
        self.report(label, build, start, ran);
        Ok(())
    }
}

impl Daemon {
    /// Runs the stub's job on helper `i`, watching it (see `watch.rs`).
    fn serve_remote(
        &self,
        s: &mut LocalStream,
        i: usize,
        mode: Mode,
        label: &str,
        build: Option<&BuildTag>,
        need: Option<&Need>,
    ) -> Result<()> {
        let start = Instant::now();
        let addr = self.sched.helper_addr(i);
        let lane = LaneGuard::new(&self.lanes, &addr);
        write_frame(s, &DaemonMsg::RunRemote(mode))?;
        let (msg, rules) = match read_frame_with::<_, StubMsg, ExecRules>(s) {
            Ok((msg, rules)) => (Ok(msg), rules),
            Err(e) => (Err(e), ExecRules::default()),
        };
        let job = match (mode, msg) {
            (Mode::Compile, Ok(StubMsg::Compile(mut job))) => {
                match need {
                    // MSVC jobs: tell the helper which of its toolchains matched.
                    Some(Need::Msvc(n)) => {
                        if let Some(kind) = self.sched.helper_toolchain(i, n) {
                            job.compiler = kind.driver().to_owned();
                        }
                    }
                    // GCC jobs: the helper picks its toolchain that matches.
                    Some(Need::Gcc(n)) => job.toolchain = Some(n.clone()),
                    None => {}
                }
                RemoteJob::Compile(job)
            }
            (Mode::Exec, Ok(StubMsg::Exec(job))) => RemoteJob::Exec(job, JobScope::default()),
            (Mode::Exec, Ok(StubMsg::ExecScoped { job, scope })) => RemoteJob::Exec(job, scope),
            // Stub exited without sending a job, e.g. preprocessing failed.
            (_, Err(_)) => return Ok(()),
            (_, Ok(other)) => bail!("expected a {mode:?} job, got {other:?}"),
        };
        let key = job.key();
        let command = self.reports.is_some().then(|| job.command());
        // The MSVC driver handles failures itself and doesn't race.
        let job_ctx = JobCtx { label, addr: &addr, mode, msvc: matches!(need, Some(Need::Msvc(_))), test: rules.test };
        let ended = self.watch(s, i, &job_ctx, &key, |cancel| self.run_remote(i, label, job, cancel));
        let (outcome, success, served, reply) = self.conclude(ended, &job_ctx);
        if let (JobOutcome::Remote { .. }, true) = (&outcome, success) {
            self.history.record(&key, start.elapsed());
        }
        let ran = Ran { outcome, lane: Some(lane.lane), success, served_bytes: served, command };
        self.report(label, build, start, ran);
        if let Some(reply) = reply {
            write_frame(s, &reply)?;
        }
        Ok(())
    }

    fn run_remote(&self, i: usize, label: &str, job: RemoteJob, cancel: &Cancel) -> (DaemonMsg, u64) {
        match job {
            RemoteJob::Compile(job) => (self.compile_remote(i, label, job, cancel), 0),
            RemoteJob::Exec(job, scope) => self.exec_remote(i, label, job, &scope, cancel),
        }
    }

    /// Waits for `work` (the remote attempt), telling the stub to start the
    /// job locally as well once it is late, and giving up after the timeout.
    fn watch(
        &self,
        s: &LocalStream,
        i: usize,
        job: &JobCtx,
        key: &str,
        work: impl FnOnce(&Cancel) -> (DaemonMsg, u64) + Send,
    ) -> Ended {
        let cancel = Cancel::default();
        let late = self.history.late_after(key, self.policy.straggler);
        let start = Instant::now();
        let may_speculate = self.policy.speculate && !job.msvc && !job.test;
        let stopped = job.test.then(|| stub_gone(s)).flatten();
        thread::scope(|sc| {
            let (tx, rx) = mpsc::channel();
            let c = &cancel;
            sc.spawn(move || {
                let _ = tx.send(work(c));
            });
            let mut race: Option<Speculation> = None;
            loop {
                match rx.recv_timeout(WATCH_TICK) {
                    Ok((msg, served)) => return Ended::Reply { msg, served, speculating: race.is_some() },
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        let msg = DaemonMsg::Fallback("remote attempt ended without a result".into());
                        return Ended::Reply { msg, served: 0, speculating: race.is_some() };
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let watched = Watched { s, i, label: job.label, start, late, may_speculate, stopped: stopped.as_ref() };
                if let Some(ended) = self.check(&watched, &cancel, &mut race) {
                    return ended;
                }
            }
        })
    }

    /// One look at a running remote job: did the local run win, is the
    /// attempt over time, should a local run start?
    fn check(&self, w: &Watched, cancel: &Cancel, race: &mut Option<Speculation>) -> Option<Ended> {
        if let Some(exit_code) = race.as_ref().and_then(Speculation::local_finished) {
            cancel.cancel();
            let why = race.take().map(|r| r.why).unwrap_or_default();
            return Some(Ended::LocalWon { exit_code, why });
        }
        // A test has its own time limit: whoever started it then stops the stub.
        if let Some(stopped) = w.stopped {
            if stopped.try_recv().is_ok() {
                cancel.cancel();
                eprintln!("[corefarmd] stopped {}: {}", w.label, self.sched.helper_addr(w.i));
                return Some(Ended::Stopped);
            }
            return None;
        }
        let elapsed = w.start.elapsed();
        if elapsed >= self.policy.timeout {
            cancel.cancel();
            let why = format!("no result after {} s (timeout)", elapsed.as_secs());
            eprintln!("[corefarmd] fallback {}: {}: {why}", w.label, self.sched.helper_addr(w.i));
            return Some(Ended::Reply { msg: DaemonMsg::Fallback(why), served: 0, speculating: race.is_some() });
        }
        if race.is_none() && w.may_speculate {
            if let Some(why) = self.lateness(w.i, elapsed, w.late) {
                *race = Speculation::start(w.s, w.label, why);
            }
        }
        None
    }

    /// Why a running remote job should get a local twin, if it should.
    fn lateness(&self, i: usize, elapsed: Duration, late: Duration) -> Option<String> {
        if let Some(t) = self.sched.trouble(i) {
            return Some(format!("helper {} {t}", self.sched.helper_addr(i)));
        }
        (elapsed >= late).then(|| {
            format!(
                "still running on {} after {} s (late after {} s)",
                self.sched.helper_addr(i),
                elapsed.as_secs(),
                late.as_secs()
            )
        })
    }

    /// Outcome for the coordinator, success, bytes served and the reply for
    /// the stub (none when its local run already won).
    fn conclude(&self, ended: Ended, job: &JobCtx) -> (JobOutcome, bool, u64, Option<DaemonMsg>) {
        let helper = job.addr.to_owned();
        let (msg, served, speculating) = match ended {
            Ended::LocalWon { exit_code, why } => {
                let reason = format!("{why}; local run finished first");
                eprintln!("[corefarmd] fallback {}: {reason}", job.label);
                return (JobOutcome::FallbackFrom { helper, reason }, exit_code == Some(0), 0, None);
            }
            Ended::Stopped => return (JobOutcome::Remote { helper, mode: job.mode }, false, 0, None),
            Ended::Reply { msg, served, speculating } => (msg, served, speculating),
        };
        let msg = self.retry_if_failed(msg, job, speculating);
        let (outcome, success) = match &msg {
            DaemonMsg::Fallback(why) => (JobOutcome::FallbackFrom { helper, reason: why.clone() }, true),
            DaemonMsg::Done(r) => (JobOutcome::Remote { helper, mode: job.mode }, r.exit_code == 0),
            DaemonMsg::ExecDone(r) => (JobOutcome::Remote { helper, mode: job.mode }, r.exit_code == 0),
            _ => (JobOutcome::Remote { helper, mode: job.mode }, true),
        };
        (outcome, success, served, Some(msg))
    }

    /// A job that failed remotely runs once more locally (only that run's
    /// output counts), unless switched off. While a local run is already
    /// going, it is used in any case.
    fn retry_if_failed(&self, msg: DaemonMsg, job: &JobCtx, speculating: bool) -> DaemonMsg {
        let code = match &msg {
            DaemonMsg::Done(r) => r.exit_code,
            DaemonMsg::ExecDone(r) => r.exit_code,
            _ => return msg,
        };
        if code == 0 || job.msvc || job.test || !(self.policy.retry_failed_locally || speculating) {
            return msg;
        }
        eprintln!("[corefarmd] fallback {}: {} exited with {code}; {}", job.label, job.addr, watch::RETRY_REASON);
        DaemonMsg::Fallback(watch::RETRY_REASON.into())
    }
}

/// How often a running remote job is looked at.
const WATCH_TICK: Duration = Duration::from_millis(200);

/// A job the stub sent for a remote slot.
enum RemoteJob {
    Compile(CompileJob),
    Exec(ExecJob, JobScope),
}

impl RemoteJob {
    fn key(&self) -> String {
        match self {
            RemoteJob::Compile(j) => watch::job_key(Mode::Compile, &j.compiler),
            RemoteJob::Exec(j, _) => watch::job_key(Mode::Exec, j.argv.first().map_or("", String::as_str)),
        }
    }

    /// For the web UI. In compile mode, the source is preprocessed already.
    fn command(&self) -> String {
        match self {
            RemoteJob::Compile(j) => {
                let args = j.args.iter().map(String::as_str);
                let argv = std::iter::once(j.compiler.as_str()).chain(args).chain(["-c", &j.source]);
                command::line(&j.cwd, argv, cfg!(windows))
            }
            RemoteJob::Exec(j, _) => command::line(&j.cwd, j.argv.iter().map(String::as_str), cfg!(windows)),
        }
    }
}

/// What reports and logs about a remote job need.
struct JobCtx<'a> {
    label: &'a str,
    addr: &'a str,
    mode: Mode,
    msvc: bool,
    /// From `remote_tests`: runs only once.
    test: bool,
}

/// A remote job being watched.
struct Watched<'a> {
    s: &'a LocalStream,
    i: usize,
    label: &'a str,
    start: Instant,
    /// When it counts as late.
    late: Duration,
    may_speculate: bool,
    /// Only for a test: gets a message when the stub is gone.
    stopped: Option<&'a mpsc::Receiver<()>>,
}

/// How a watched remote job ended.
enum Ended {
    /// The answer for the stub.
    Reply { msg: DaemonMsg, served: u64, speculating: bool },
    /// The stub's local run finished first (`None`: the stub went away).
    LocalWon { exit_code: Option<i32>, why: String },
    /// The stub is gone, so nobody waits for the result.
    Stopped,
}

/// The stub runs the job locally as well; this learns when that run ends.
struct Speculation {
    why: String,
    local: mpsc::Receiver<Option<i32>>,
}

impl Speculation {
    /// Tells the stub to start the job locally. `None` if the stub is gone.
    fn start(s: &LocalStream, label: &str, why: String) -> Option<Speculation> {
        let mut reader = s.try_clone().ok()?;
        let mut w = s;
        write_frame(&mut w, &DaemonMsg::Speculate(why.clone())).ok()?;
        eprintln!("[corefarmd] speculate {label}: {why}; running it locally as well");
        let (tx, rx) = mpsc::channel();
        // Ends with the stub's connection at the latest.
        thread::spawn(move || {
            let code = match read_frame(&mut reader) {
                Ok(StubMsg::LocalDone { exit_code }) => Some(exit_code),
                _ => None,
            };
            let _ = tx.send(code);
        });
        Some(Speculation { why, local: rx })
    }

    /// `Some` once the local run ended (with its exit code, if the stub said).
    fn local_finished(&self) -> Option<Option<i32>> {
        self.local.try_recv().ok()
    }
}

/// Gives a message once the stub closes its connection.
fn stub_gone(s: &LocalStream) -> Option<mpsc::Receiver<()>> {
    let mut reader = s.try_clone().ok()?;
    let (tx, rx) = mpsc::channel();
    // Ends with the stub's connection at the latest.
    thread::spawn(move || {
        while matches!(reader.read(&mut [0u8; 64]), Ok(n) if n > 0) {}
        let _ = tx.send(());
    });
    Some(rx)
}

fn tcp(addr: &str, timeout: Duration) -> Result<TcpStream> {
    let sa = addr.to_socket_addrs()?.next().with_context(|| format!("cannot resolve {addr}"))?;
    let s = TcpStream::connect_timeout(&sa, CONNECT_TIMEOUT)?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    Ok(s)
}

/// What the result handlers of an exec job need to know.
struct ExecCtx<'a> {
    i: usize,
    label: &'a str,
    addr: &'a str,
    argv: &'a [String],
    project: &'a Path,
    start: Instant,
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

/// Keeps a session with a coordinator, reconnecting every 5 s.
fn spawn_coordinator(d: Arc<Daemon>, link: CoordLink) {
    thread::spawn(move || {
        let mut logged = false;
        loop {
            match d.coordinator_session(&link, &mut logged) {
                Ok(()) => continue,
                Err(e) if !logged => {
                    eprintln!("[corefarmd] coordinator: {e:#} (keeping the last helper list)");
                    d.notes.coordinator_failed(format!("{e:#}"));
                    logged = true;
                }
                Err(e) => d.notes.coordinator_failed(format!("{e:#}")),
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
    let cfg = parse_args(std::env::args().skip(1).collect())?;
    let tls = match &cfg.tls {
        Some(dir) => {
            Some(corefarm_proto::tls::client_config(&corefarm_proto::tls::TlsFiles::in_dir(dir, "initiator"))?)
        }
        None => None,
    };
    let helpers = cfg.helpers.iter().map(|(a, n)| Helper::new(a.clone(), *n)).collect();
    let home = corefarm_proto::config::home_dir().and_then(|h| std::fs::canonicalize(h).ok());
    let daemon = Arc::new(Daemon {
        sched: Scheduler::new(cfg.local_slots, helpers, Platform::current()),
        hashes: HashCache::default(),
        exports: cfg.exports.clone(),
        tls,
        policy: cfg.policy.clone(),
        history: History::default(),
        session: session_id(),
        allow_network: cfg.allow_network,
        toolchain_match: cfg.toolchain_match,
        lanes: Lanes::default(),
        reports: (!cfg.coordinators.is_empty()).then(Mutex::default),
        projects: Projects::new(Rules {
            markers: cfg.project_markers.clone(),
            detect_workspace: cfg.detect_workspace,
            home: home.clone(),
        }),
        seen_projects: Mutex::default(),
        toolchains: Toolchains::new(cfg.auto_export_toolchain, home),
        denials: Denials::default(),
        facts: status::Facts {
            config: cfg.config_file.clone(),
            endpoint: cfg.socket.clone(),
            local_slots: cfg.local_slots,
            coordinators: cfg.coordinators.clone(),
            tls: cfg.tls.is_some(),
            exports: cfg.exports.clone(),
        },
        notes: status::Notes::default(),
    });
    if !cfg.coordinators.is_empty() {
        let link = CoordLink {
            addrs: cfg.coordinators.clone(),
            pool: cfg.pool.clone(),
            priority: cfg.priority,
            local_slots: cfg.local_slots as u32,
        };
        spawn_coordinator(Arc::clone(&daemon), link);
        update::spawn(&daemon, cfg.coordinators.clone(), cfg.update.clone());
    }

    start_probes(&daemon);

    prepare_endpoint(&cfg.socket)?;
    let listener = ipc::bind(&cfg.socket).with_context(|| format!("bind {}", cfg.socket))?;
    restrict_endpoint(&cfg.socket)?;
    eprintln!("[corefarmd] listening on {} ({})", cfg.socket, startup_summary(&cfg));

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

/// The settings shown when the daemon starts: helpers and coordinator only
/// when there are any.
fn startup_summary(cfg: &Config) -> String {
    let mut parts = vec![format!("local slots: {}", cfg.local_slots)];
    if !cfg.helpers.is_empty() {
        let list: Vec<String> = cfg.helpers.iter().map(|(a, n)| format!("{a}={n}")).collect();
        parts.push(format!("helpers: {}", list.join(", ")));
    }
    if !cfg.coordinators.is_empty() {
        parts.push(format!("coordinator: {}", cfg.coordinators.join(",")));
    }
    if cfg.helpers.is_empty() && cfg.coordinators.is_empty() {
        parts.push("no helpers or coordinator configured: all jobs run locally".into());
    }
    parts.push(format!("tls: {}", if cfg.tls.is_some() { "yes" } else { "no" }));
    parts.join(", ")
}

fn main() {
    if let Err(e) = run() {
        eprintln!("corefarmd: {e:#}");
        exit(1);
    }
}
