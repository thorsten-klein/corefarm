//! `corefarm-helper`: runs jobs for `corefarmd` instances.
//!
//! Two job types:
//!
//! - **Compile** (any OS): compiles preprocessed source with this machine's
//!   compiler. GCC jobs name the toolchain they need (target, version,
//!   banner); the helper runs its matching registered or discovered
//!   toolchain by path (see `gcc.rs`). Other jobs (clang) need a compiler
//!   with the same name as the initiator's:
//!   - helper compiler targets the job's triple: compile as-is;
//!   - otherwise, if both sides use clang: add `--target=<triple>`. The source
//!     is already preprocessed, so no target headers or SDK are needed;
//!   - otherwise reject, and the initiator compiles locally.
//!
//!   MSVC jobs (`cl` / `clang-cl`) use `clang-cl --target=...` or a `cl.exe`
//!   of the initiator's version instead (see `msvc.rs`).
//! - **Exec** (Linux, same OS/arch as the initiator): runs the initiator's own
//!   command with the initiator's own binaries in a sandbox whose root file
//!   system is the initiator's tree, served over the network (see `sandbox.rs`,
//!   `vfs.rs`, `proxy.rs`). No toolchain needed on the helper.
//!
//! SECURITY: without `--tls`, anyone who can reach the listen address can make
//! this machine run jobs. With `--tls DIR`, only initiators holding a
//! certificate from the farm's CA are accepted (see `corefarm certs init`).

// Only exec mode (Linux) uses these; their unit tests run everywhere.
#[cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]
mod cas;
mod control;
mod endpoint;
mod gcc;
mod local;
mod msvc;
#[cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]
mod proxy;
#[cfg(target_os = "linux")]
mod sandbox;
#[cfg(target_os = "linux")]
mod vfs;

use std::collections::HashMap;
use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio, exit};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use corefarm_proto::{
    CompileJob, CompileResult, Conn, ExecEvent, HEARTBEAT, HelperInfo, HelperReply, HelperRequest, PAUSED_PREFIX,
    PROTOCOL_VERSION, Platform, compiler_basename, exit_code, is_compiler_name as is_allowed_compiler,
    normalize_triple, read_frame, write_frame,
};

use crate::cas::Cas;
use crate::control::{CANCELED, Cancel};
use crate::proxy::MetaCache;

const USAGE: &str = "\
usage: corefarm-helper [OPTIONS]
       corefarm-helper status | pause [--for DURATION] | resume   (see corefarm-helper status --help)
       corefarm-helper service install | uninstall | start | stop   (Windows)

  --listen ADDR       TCP address to listen on (default: 127.0.0.1:7700)
  --slots N           concurrent jobs (default: number of CPUs minus 1)
  --workdir DIR       scratch space and content cache (default: $TMPDIR/corefarm-helper)
  --cache-size MB     content cache limit (default: 10240)
  --tls DIR           require mutual TLS; uses DIR/ca.pem, DIR/helper.pem, DIR/helper.key
  --revoked FILE      refuse certificates listed in FILE (default: DIR/revoked.txt from
                      --tls; re-read when it changes)
  --timeout SECS      max run time of one job (default: 600)
  --no-sandbox        never run Exec jobs (only preprocessed compiles)
  --allow-network     let Exec jobs use the network when their initiator asks for it
                      (default: each job gets its own network namespace with only loopback)
  --coordinator ADDR  register with a coordinator (host:port) and follow its settings;
                      several (comma-separated or repeated) are tried in order
  --pool NAME[,NAME]  pools this helper belongs to (default: default)
  --name NAME         name shown in the coordinator (default: host name)
  --advertise ADDR    address initiators should use (default: as seen by the coordinator)
  --schedule HH:MM-HH:MM
                      only take jobs in this daily window (local time); repeatable
  --max-load X        pause while the machine's load per CPU (not counting own jobs) exceeds X
  --control PATH      local control endpoint for status/pause/resume
                      (default: control.sock, on Windows control.addr, in --workdir)
  --clang-cl PATH     clang-cl for MSVC jobs, or \"none\" (default: search PATH)
  --cl PATH           cl.exe for MSVC jobs, or \"none\" (default: search PATH on Windows)
  --toolchain PATH    GCC driver for compile jobs, e.g. /opt/sdk-1.0/bin/arm-none-eabi-gcc;
                      repeatable (GCC drivers on PATH are found automatically)
  --toolchain-dir DIR search DIR/bin, DIR/*/bin and DIR/*/*/bin for GCC drivers; repeatable
  --list-toolchains   print the GCC toolchains this helper offers and exit
  --config FILE       config file (default: $COREFARM_CONFIG, ~/.config/corefarm/config.toml,
                      /etc/corefarm/config.toml); options override it
  --service           run as a Windows service (set by `service install`)";

struct Config {
    listen: String,
    slots: usize,
    workdir: PathBuf,
    cache_mb: u64,
    tls: Option<PathBuf>,
    revoked: Option<PathBuf>,
    timeout: Duration,
    no_sandbox: bool,
    coordinators: Vec<String>,
    pool: Option<String>,
    name: String,
    advertise: Option<String>,
    schedule: Vec<control::Window>,
    max_load: Option<f64>,
    allow_network: bool,
    control: PathBuf,
    clang_cl: Option<String>,
    cl: Option<String>,
    toolchains: Vec<String>,
    toolchain_dirs: Vec<String>,
    list_toolchains: bool,
    update: corefarm_proto::updater::Policy,
}

/// Defaults, overridden by the config file's `[helper]` section, overridden
/// by command line options.
fn parse_args(args: Vec<String>) -> Result<Config> {
    let file = config_file(&args)?.helper;
    let schedule = file.schedule.iter().map(|w| control::Window::parse(w)).collect::<Result<Vec<_>>>()?;
    let mut cfg = Config {
        listen: file.listen.unwrap_or_else(|| "127.0.0.1:7700".into()),
        slots: file.slots.unwrap_or_else(corefarm_proto::config::default_slots),
        workdir: file.workdir.unwrap_or_else(|| std::env::temp_dir().join("corefarm-helper")),
        cache_mb: file.cache_size_mb.unwrap_or(10240),
        tls: file.tls,
        revoked: file.revoked,
        timeout: Duration::from_secs(file.timeout.unwrap_or(600)),
        no_sandbox: file.no_sandbox.unwrap_or(false),
        coordinators: corefarm_proto::failover::parse_list(&file.coordinator),
        pool: file.pool,
        name: file.name.unwrap_or_else(control::host_name),
        advertise: file.advertise,
        schedule,
        max_load: file.max_load,
        allow_network: file.allow_network.unwrap_or(false),
        control: PathBuf::new(),
        clang_cl: file.clang_cl,
        cl: file.cl,
        toolchains: file.toolchains,
        toolchain_dirs: file.toolchain_dirs,
        list_toolchains: false,
        update: corefarm_proto::updater::Policy::new(
            file.auto_update,
            corefarm_proto::updater::Install::Always,
            file.update_version,
        ),
    };
    let mut control = None;
    let (mut cli_schedule, mut cli_coords) = (Vec::new(), Vec::new());
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--config" => {
                value()?;
            }
            "--coordinator" => cli_coords.push(value()?),
            "--pool" => cfg.pool = Some(value()?),
            "--name" => cfg.name = value()?,
            "--advertise" => cfg.advertise = Some(value()?),
            "--schedule" => cli_schedule.push(control::Window::parse(&value()?)?),
            "--max-load" => cfg.max_load = Some(value()?.parse().context("--max-load")?),
            "--listen" => cfg.listen = value()?,
            "--slots" => cfg.slots = value()?.parse().context("--slots")?,
            "--workdir" => cfg.workdir = value()?.into(),
            "--cache-size" => cfg.cache_mb = value()?.parse().context("--cache-size")?,
            "--tls" => cfg.tls = Some(value()?.into()),
            "--revoked" => cfg.revoked = Some(value()?.into()),
            "--timeout" => cfg.timeout = Duration::from_secs(value()?.parse().context("--timeout")?),
            "--no-sandbox" => cfg.no_sandbox = true,
            "--allow-network" => cfg.allow_network = true,
            "--control" => control = Some(PathBuf::from(value()?)),
            "--clang-cl" => cfg.clang_cl = Some(value()?),
            "--cl" => cfg.cl = Some(value()?),
            "--toolchain" => cfg.toolchains.push(value()?),
            "--toolchain-dir" => cfg.toolchain_dirs.push(value()?),
            "--list-toolchains" => cfg.list_toolchains = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                exit(0);
            }
            "-V" | "--version" => {
                println!("corefarm-helper {}", corefarm_proto::VERSION);
                exit(0);
            }
            other => bail!("unknown argument: {other}\n{USAGE}"),
        }
    }
    if cfg.slots == 0 {
        bail!("--slots must be at least 1");
    }
    if !cli_schedule.is_empty() {
        cfg.schedule = cli_schedule;
    }
    cfg.control = control.unwrap_or_else(|| endpoint::default_path(&cfg.workdir));
    if !cli_coords.is_empty() {
        cfg.coordinators = corefarm_proto::failover::parse_list(&cli_coords);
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

/// What a compiler on this machine is, probed once per compiler name.
#[derive(Clone)]
struct CompilerInfo {
    triple: String,
    is_clang: bool,
}

// The exec-mode fields are unused on other platforms.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct Shared {
    control: Arc<control::Control>,
    workdir: PathBuf,
    compilers: Mutex<HashMap<String, Option<CompilerInfo>>>,
    msvc: msvc::Tools,
    gcc: gcc::Registry,
    sandbox: bool,
    /// Whether jobs can get their own network namespace (see `sandbox.rs`).
    netns: bool,
    allow_network: bool,
    cas: Cas,
    meta: MetaCache,
    timeout: Duration,
    tls: Option<Arc<rustls::ServerConfig>>,
    /// File transfer of all exec jobs since start, for the log.
    transfer: Mutex<proxy::Transfer>,
}

impl Shared {
    fn compiler_info(&self, compiler: &str) -> Option<CompilerInfo> {
        if let Some(info) = self.compilers.lock().unwrap().get(compiler) {
            return info.clone();
        }
        let info = probe_compiler(compiler);
        self.compilers.lock().unwrap().insert(compiler.to_owned(), info.clone());
        info
    }

    /// Extra flags so that `compiler` produces objects for the job's target,
    /// or the reason why it can't.
    fn target_args(&self, job: &CompileJob) -> Result<Vec<String>, String> {
        let compiler = compiler_basename(&job.compiler);
        if job.target.is_empty() {
            return Err("job has no target triple".into());
        }
        let info = self.compiler_info(compiler).ok_or_else(|| format!("{compiler} is not usable on this helper"))?;
        if normalize_triple(&info.triple) == normalize_triple(&job.target) {
            return Ok(Vec::new());
        }
        // Only retarget when the initiator also uses clang: gcc flags may not
        // be accepted by clang, and that would surface as a build error.
        if info.is_clang && compiler.contains("clang") {
            let has_target = job.args.iter().any(|a| a == "-target" || a.starts_with("--target="));
            return Ok(if has_target { Vec::new() } else { vec![format!("--target={}", job.target)] });
        }
        Err(format!("{compiler} here targets {}, job needs {}", info.triple, job.target))
    }
}

fn probe_compiler(compiler: &str) -> Option<CompilerInfo> {
    let run = |arg: &str| {
        Command::new(compiler)
            .arg(arg)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let triple = run("-dumpmachine")?.trim().to_owned();
    let is_clang = run("--version")?.contains("clang");
    (!triple.is_empty()).then_some(CompilerInfo { triple, is_clang })
}

fn validate(job: &CompileJob) -> Result<(), String> {
    if !is_allowed_compiler(compiler_basename(&job.compiler)) {
        return Err(format!("compiler {:?} is not allowed", job.compiler));
    }
    const FORBIDDEN_PREFIXES: &[&str] =
        &["-fplugin", "-specs", "--specs", "-B", "-wrapper", "--sysroot", "-save-temps", "-Xclang", "@"];
    // GCC jobs may name specs files of their toolchain (see `gcc::resolve_specs`).
    let specs_ok = job.toolchain.is_some();
    for a in &job.args {
        let allowed_specs = specs_ok && corefarm_proto::gcc::specs_value(a).is_some();
        if matches!(a.as_str(), "-o" | "-c" | "-x")
            || (!allowed_specs && FORBIDDEN_PREFIXES.iter().any(|p| a.starts_with(p)))
        {
            return Err(format!("argument {a:?} is not allowed"));
        }
    }
    Ok(())
}

/// How the helper runs one compile job.
enum Plan {
    Msvc,
    /// `program args...` (plus `-x`, input, `-c`, `-o`).
    Gcc {
        program: PathBuf,
        args: Vec<String>,
    },
}

impl Shared {
    /// Checks the job and picks the compiler to run, or says why not.
    fn plan(&self, job: &CompileJob) -> Result<Plan, String> {
        if corefarm_proto::msvc::is_msvc_driver(&job.compiler) {
            self.msvc.check(job)?;
            return Ok(Plan::Msvc);
        }
        validate(job)?;
        match &job.toolchain {
            Some(need) => {
                let tc = self.gcc.find(need).ok_or_else(|| format!("no {} on this helper", need.describe()))?;
                Ok(Plan::Gcc { program: tc.path.clone(), args: gcc::resolve_specs(tc, &job.args)? })
            }
            None => {
                let mut args = self.target_args(job)?;
                args.extend(job.args.iter().cloned());
                Ok(Plan::Gcc { program: compiler_basename(&job.compiler).into(), args })
            }
        }
    }
}

struct RemoveDirOnDrop<'a>(&'a Path);

impl Drop for RemoveDirOnDrop<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0);
    }
}

fn execute(
    workdir: &Path,
    job: &CompileJob,
    compiler: &Path,
    args: &[String],
    cancel: &Cancel,
) -> Result<CompileResult> {
    static NEXT_JOB: AtomicU64 = AtomicU64::new(0);
    let dir = workdir.join(format!("job-{}-{}", std::process::id(), NEXT_JOB.fetch_add(1, Ordering::Relaxed)));
    fs::create_dir(&dir).with_context(|| format!("create {}", dir.display()))?;
    let _cleanup = RemoveDirOnDrop(&dir);

    let input = dir.join(format!("input.{}", job.lang.preprocessed_ext()));
    fs::write(&input, &job.preprocessed).context("write preprocessed input")?;
    let object = dir.join("output.o");

    let mut cmd = Command::new(compiler);
    cmd.args(args)
        .arg("-x")
        .arg(job.lang.preprocessed_x())
        .arg(&input)
        .arg("-c")
        .arg("-o")
        .arg(&object)
        // Debug info should name the initiator's directory, not our scratch dir.
        .arg(format!("-fdebug-prefix-map={}={}", dir.display(), job.cwd))
        .current_dir(&dir)
        .stdin(Stdio::null());
    let out = cancel.output(&mut cmd).with_context(|| format!("cannot run {}", compiler.display()))?;

    let exit_code = exit_code(out.status);
    let object = if exit_code == 0 { Some(fs::read(&object).context("read object file")?) } else { None };
    Ok(CompileResult { exit_code, stdout: out.stdout, stderr: out.stderr, object })
}

fn handle_compile(sh: &Shared, peer: &str, version: u32, job: CompileJob) -> HelperReply {
    let plan = if version != PROTOCOL_VERSION {
        Err(format!("protocol version {version} not supported (helper speaks {PROTOCOL_VERSION})"))
    } else if let Err(why) = sh.control.check() {
        Err(format!("{PAUSED_PREFIX}{why}"))
    } else {
        sh.plan(&job)
    };
    let reply = match plan {
        Err(why) => HelperReply::Rejected(why),
        Ok(plan) => run_compile(sh, peer, &job, plan),
    };
    if let HelperReply::Rejected(why) = &reply {
        eprintln!("[corefarm-helper] {peer} compile {} rejected: {why}", job.source);
    }
    reply
}

fn run_compile(sh: &Shared, peer: &str, job: &CompileJob, plan: Plan) -> HelperReply {
    let _slot = sh.control.slots.acquire();
    let running = sh.control.track(peer, &format!("compile {}", job.source));
    let start = Instant::now();
    let res = match &plan {
        Plan::Msvc => sh.msvc.execute(&sh.workdir, job, &running.cancel),
        Plan::Gcc { program, args } => execute(&sh.workdir, job, program, args, &running.cancel),
    };
    match res {
        _ if running.cancel.asked() => HelperReply::Rejected(CANCELED.into()),
        Ok(res) => {
            eprintln!(
                "[corefarm-helper] {peer} compile {} exit={} {}ms",
                job.source,
                res.exit_code,
                start.elapsed().as_millis()
            );
            HelperReply::Done(res)
        }
        Err(e) => HelperReply::Rejected(format!("{e:#}")),
    }
}

/// GCC toolchains from the configuration, `PATH` and SDK directories.
fn discover_gcc(cfg: &Config) -> gcc::Registry {
    let reg = gcc::Registry::discover(&cfg.toolchains, &cfg.toolchain_dirs, true);
    if reg.is_empty() {
        eprintln!("[corefarm-helper] GCC toolchains: none (use --toolchain PATH)");
    }
    for line in reg.lines() {
        eprintln!("[corefarm-helper] GCC toolchain: {line}");
    }
    reg
}

fn handle_exec(
    sh: &Shared,
    peer: &str,
    conn: &mut dyn Conn,
    raw: TcpStream,
    version: u32,
    job: corefarm_proto::ExecJob,
) -> Result<()> {
    let reject = |conn: &mut dyn Conn, why: String| -> Result<()> {
        eprintln!("[corefarm-helper] {peer} exec {} rejected: {why}", job.label);
        write_frame(conn, &ExecEvent::Rejected(why))
    };
    if version != PROTOCOL_VERSION {
        return reject(conn, format!("protocol version {version} not supported (helper speaks {PROTOCOL_VERSION})"));
    }
    if !sh.sandbox {
        return reject(conn, "sandbox not available on this helper".into());
    }
    if let Err(why) = sh.control.check() {
        return reject(conn, format!("{PAUSED_PREFIX}{why}"));
    }
    let network = proxy::network_allowed(sh.allow_network, job.allow_network);
    if !network && !sh.netns {
        // Fail closed: never run a job that should be isolated without isolation.
        return reject(conn, "network isolation is not available on this helper".into());
    }
    #[cfg(target_os = "linux")]
    {
        let _slot = sh.control.slots.acquire();
        let running = sh.control.track(peer, &format!("exec {}", job.label));
        running.cancel.connection(raw);
        let start = Instant::now();
        let label = job.label.clone();
        let job = corefarm_proto::ExecJob { allow_network: network, ..job };
        let mut stats = proxy::Transfer::default();
        let r = proxy::run_exec(conn, &sh.cas, &sh.meta, &sh.workdir, job, sh.timeout, &running.cancel, &mut stats);
        let total = {
            let mut t = sh.transfer.lock().unwrap();
            t.add(&stats);
            t.summary()
        };
        match r {
            Ok(summary) => eprintln!("[corefarm-helper] {peer} exec {summary} {}ms", start.elapsed().as_millis()),
            Err(e) => eprintln!("[corefarm-helper] {peer} exec {label} failed: {e:#}"),
        }
        eprintln!("[corefarm-helper] total since start: {total}");
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (&job, &raw);
        unreachable!("sandbox is never enabled off Linux")
    }
}

/// The helper's certificate files, with `--revoked` if given.
fn tls_files(dir: &Path, cfg: &Config) -> corefarm_proto::tls::TlsFiles {
    corefarm_proto::tls::TlsFiles::in_dir(dir, "helper").with_revoked(cfg.revoked.clone())
}

/// How long an initiator may be unreachable before its connection fails.
#[cfg(target_os = "linux")]
const PEER_GONE: Duration = Duration::from_secs(90);

/// Makes reads and writes fail once the initiator has been unreachable for
/// [`PEER_GONE`], e.g. a laptop that went to sleep. Without this, a job waits
/// for its files forever. An initiator that is only slow still answers.
#[cfg(target_os = "linux")]
fn notice_gone_peer(s: &TcpStream) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let secs = PEER_GONE.as_secs() as libc::c_int;
    for (level, option, value) in [
        (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
        (libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, secs / 3),
        (libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, secs / 9),
        (libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 6),
        (libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, secs * 1000),
    ] {
        let size = size_of::<libc::c_int>() as libc::socklen_t;
        if unsafe { libc::setsockopt(s.as_raw_fd(), level, option, (&raw const value).cast(), size) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

fn handle_conn(sh: &Shared, s: TcpStream) -> Result<()> {
    s.set_nodelay(true)?;
    // Only Linux runs jobs that read files from the initiator.
    #[cfg(target_os = "linux")]
    notice_gone_peer(&s)?;
    let mut peer = s.peer_addr()?.to_string();
    if sh.tls.is_some() {
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
    }
    // Closed without a word: the coordinator checks that way if this port is reachable.
    if matches!(s.peek(&mut [0]), Ok(0)) {
        return Ok(());
    }
    let raw = s.try_clone()?;
    let mut conn: Box<dyn Conn> = match &sh.tls {
        Some(cfg) => {
            let tls = corefarm_proto::tls::accept(cfg, s).with_context(|| format!("TLS from {peer}"))?;
            tls.sock.set_read_timeout(None)?;
            // Logs and `status` show who sent a job, not just from where.
            if let Some(who) = corefarm_proto::tls::peer_label(&tls.conn) {
                peer = format!("{who} {peer}");
            }
            Box::new(tls)
        }
        None => Box::new(s),
    };
    match read_frame(&mut conn)? {
        HelperRequest::Hello { .. } => {
            let info = HelperInfo {
                version: PROTOCOL_VERSION,
                platform: Platform::current(),
                sandbox: sh.sandbox,
                slots: sh.control.slots.total() as u32,
                toolchains: sh.msvc.advertised(),
                gcc_toolchains: sh.gcc.advertised(),
            };
            write_frame(&mut conn, &HelperReply::Hello(info))
        }
        HelperRequest::Compile { version, job } => {
            let reply = with_heartbeats(&mut *conn, || handle_compile(sh, &peer, version, job));
            write_frame(&mut conn, &reply)
        }
        HelperRequest::Exec { version, job } => handle_exec(sh, &peer, &mut *conn, raw, version, job),
    }
}

/// Runs `work` while telling `corefarmd` every [`HEARTBEAT`] that the job is
/// still alive (waiting for a slot or compiling), so a stopped or cut-off
/// helper is noticed in seconds. Once a heartbeat can't be sent, the
/// initiator is gone; the job still finishes, but quietly.
fn with_heartbeats<T: Send>(conn: &mut dyn Conn, work: impl FnOnce() -> T + Send) -> T {
    thread::scope(|s| {
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let job = s.spawn(move || {
            let r = work();
            let _ = done_tx.send(());
            r
        });
        let mut connected = true;
        while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = done_rx.recv_timeout(HEARTBEAT) {
            connected = connected && write_frame(&mut *conn, &HelperReply::Working).is_ok();
        }
        job.join().unwrap_or_else(|p| std::panic::resume_unwind(p))
    })
}

/// What the sandbox can do on this machine.
#[derive(Debug, PartialEq, Eq)]
struct SandboxSupport {
    /// Jobs can get their own network namespace.
    netns: bool,
}

/// Exit code of `sandbox-probe` when everything but the network namespace works.
const PROBE_NO_NETNS: i32 = 2;

/// Whether this machine can run `Exec` jobs, with the reason if not.
fn detect_sandbox(cfg: &Config) -> Result<SandboxSupport, String> {
    if cfg.no_sandbox {
        return Err("disabled by --no-sandbox".into());
    }
    if !cfg!(target_os = "linux") {
        return Err("only supported on Linux".into());
    }
    #[cfg(unix)]
    if unsafe { libc::getuid() } == 0 {
        return Err("refusing to sandbox jobs as root; run the helper as an unprivileged user".into());
    }
    let dir = cfg.workdir.join(format!("probe-{}", std::process::id()));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let out = Command::new("/proc/self/exe").arg("sandbox-probe").arg(&dir).stdin(Stdio::null()).output();
    let _ = fs::remove_dir_all(&dir);
    let o = out.map_err(|e| e.to_string())?;
    let why = String::from_utf8_lossy(&o.stderr).trim().to_owned();
    match o.status.code() {
        Some(0) => Ok(SandboxSupport { netns: true }),
        Some(PROBE_NO_NETNS) => sandbox_without_netns(cfg, &why),
        _ => Err(why),
    }
}

/// Without network namespaces, only jobs allowed on the network could run.
/// If this helper never allows that, no exec job could, so exec mode is off
/// (initiators then send compile jobs instead of getting a refusal per job).
fn sandbox_without_netns(cfg: &Config, why: &str) -> Result<SandboxSupport, String> {
    if cfg.allow_network {
        eprintln!(
            "[corefarm-helper] WARNING: network isolation unavailable ({why}); only exec jobs whose \
             initiator asks for network access will run"
        );
        Ok(SandboxSupport { netns: false })
    } else {
        Err(format!("network isolation unavailable: {why}"))
    }
}

fn run(args: Vec<String>) -> Result<()> {
    let mut args = args.into_iter().peekable();
    match args.peek().map(String::as_str) {
        #[cfg(target_os = "linux")]
        Some("sandbox") => {
            let dir = args.nth(1).context("sandbox needs a directory")?;
            sandbox::main(Path::new(&dir));
        }
        #[cfg(target_os = "linux")]
        Some("sandbox-probe") => {
            let dir = args.nth(1).context("sandbox-probe needs a directory")?;
            sandbox::probe(Path::new(&dir));
        }
        Some(cmd @ ("status" | "pause" | "resume")) => {
            let cmd = cmd.to_owned();
            let rest = args.skip(1).collect();
            return local::client(&cmd, rest, |rest| parse_args(rest).map(|c| c.control));
        }
        _ => {}
    }
    let cfg = parse_args(args.collect())?;
    if cfg.list_toolchains {
        let reg = gcc::Registry::discover(&cfg.toolchains, &cfg.toolchain_dirs, true);
        for line in reg.lines() {
            println!("{line}");
        }
        return Ok(());
    }
    fs::create_dir_all(&cfg.workdir).with_context(|| format!("create {}", cfg.workdir.display()))?;
    let tls = match &cfg.tls {
        Some(dir) => Some(corefarm_proto::tls::server_config(&tls_files(dir, &cfg))?),
        None => None,
    };
    let (sandbox, netns) = match detect_sandbox(&cfg) {
        Ok(s) => (true, s.netns),
        Err(why) => {
            eprintln!("[corefarm-helper] exec jobs disabled: {why}");
            (false, false)
        }
    };
    let cas = Cas::open(cfg.workdir.join("cas"), cfg.cache_mb * 1024 * 1024)?;
    let msvc = msvc::detect(cfg.clang_cl.as_deref(), cfg.cl.as_deref());
    let gcc = discover_gcc(&cfg);
    let listener = TcpListener::bind(&cfg.listen).with_context(|| format!("bind {}", cfg.listen))?;
    let local = listener.local_addr()?;
    // MSVC toolchains only matter to Windows builds; mention them when found.
    let msvc_note = match msvc.describe() {
        d if d == "none" => String::new(),
        d => format!(", msvc: {d}"),
    };
    eprintln!(
        "[corefarm-helper] listening on {local} (slots: {}, sandbox: {}, network: {}, tls: {}{msvc_note})",
        cfg.slots,
        if sandbox { "yes" } else { "no" },
        if cfg.allow_network { "on request" } else { "isolated" },
        if tls.is_some() { "yes" } else { "no" },
    );
    if !local.ip().is_loopback() && tls.is_none() {
        eprintln!(
            "[corefarm-helper] WARNING: no --tls. Anyone who can reach {local} can run jobs on this \
             machine. Use only on a trusted network, or enable --tls."
        );
    }

    let control = control::Control::new(control::Policy {
        slots: cfg.slots,
        schedule: cfg.schedule.clone(),
        max_load: cfg.max_load,
    });
    if cfg.coordinators.is_empty() {
        control::spawn_monitor(Arc::clone(&control));
    } else {
        let tls = match &cfg.tls {
            Some(dir) => Some(corefarm_proto::tls::client_config(&tls_files(dir, &cfg))?),
            None => None,
        };
        control::spawn_coordinator(
            Arc::clone(&control),
            control::CoordinatorLink {
                addrs: cfg.coordinators.clone(),
                pool: cfg.pool.clone(),
                name: cfg.name.clone(),
                port: local.port(),
                advertise: cfg.advertise.clone(),
                info: HelperInfo {
                    version: PROTOCOL_VERSION,
                    platform: Platform::current(),
                    sandbox,
                    slots: cfg.slots as u32,
                    toolchains: msvc.advertised(),
                    gcc_toolchains: gcc.advertised(),
                },
                tls: tls.clone(),
            },
        );
        let agent = corefarm_proto::updater::Agent {
            program: corefarm_proto::update::HELPER,
            name: cfg.name.clone(),
            coordinators: cfg.coordinators.clone(),
            tls,
            policy: cfg.update.clone(),
            staging: cfg.workdir.join("update"),
            // A job may take `timeout`. If one still runs after that, it hangs.
            max_wait: Some(cfg.timeout + Duration::from_secs(60)),
        };
        corefarm_proto::updater::spawn(agent, Arc::clone(&control) as _);
    }
    // Not fatal: the helper is useful without local status and pause.
    let info = local::Info { name: cfg.name.clone(), listen: local.to_string(), sandbox };
    match local::serve(Arc::clone(&control), info, &cfg.control) {
        Ok(()) => eprintln!("[corefarm-helper] control endpoint: {}", cfg.control.display()),
        Err(e) => eprintln!("[corefarm-helper] no control endpoint (status/pause/resume unavailable): {e:#}"),
    }
    let shared = Arc::new(Shared {
        control: Arc::clone(&control),
        workdir: cfg.workdir,
        compilers: Mutex::new(HashMap::new()),
        msvc,
        gcc,
        sandbox,
        netns,
        allow_network: cfg.allow_network,
        cas,
        meta: MetaCache::new(Duration::from_secs(600), 500_000),
        timeout: cfg.timeout,
        tls,
        transfer: Mutex::default(),
    });
    for conn in listener.incoming() {
        let s = match conn {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[corefarm-helper] accept: {e}");
                continue;
            }
        };
        let shared = Arc::clone(&shared);
        thread::spawn(move || {
            if let Err(e) = handle_conn(&shared, s) {
                eprintln!("[corefarm-helper] connection: {e:#}");
            }
        });
    }
    Ok(())
}

const SERVICE: corefarm_proto::service::Service = corefarm_proto::service::Service {
    name: "corefarm-helper",
    display_name: "corefarm helper",
    description: "Runs compile jobs for corefarm builds on this machine's idle cores.",
};

fn main() {
    if let Err(e) = corefarm_proto::service::main(&SERVICE, std::env::args().skip(1).collect(), run) {
        eprintln!("corefarm-helper: {e:#}");
        exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corefarm_proto::Lang;

    #[test]
    fn compiler_allowlist() {
        for ok in
            ["gcc", "g++", "cc", "c++", "clang", "clang++", "gcc-13", "clang-17.0", "x86_64-linux-gnu-gcc-12", "GCC"]
        {
            assert!(is_allowed_compiler(ok), "{ok}");
        }
        for bad in ["sh", "python3", "bash", "gccx", "evilgcc", "rm", "gcc-", "ld"] {
            assert!(!is_allowed_compiler(bad), "{bad}");
        }
    }

    fn job(compiler: &str, args: &[&str]) -> CompileJob {
        CompileJob {
            compiler: compiler.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            lang: Lang::C,
            source: "a.c".into(),
            cwd: "/src".into(),
            target: "x86_64-linux-gnu".into(),
            preprocessed: Vec::new(),
            toolchain: None,
        }
    }

    #[test]
    fn rejects_dangerous_args() {
        assert!(validate(&job("/usr/bin/gcc", &["-O2", "-g", "-Wall"])).is_ok());
        assert!(validate(&job("sh", &[])).is_err());
        for bad in ["-o", "-fplugin=x.so", "-B/tmp", "-specs=x", "--specs=x", "@rsp", "-wrapper"] {
            assert!(validate(&job("gcc", &[bad])).is_err(), "{bad}");
        }
    }

    #[test]
    fn gcc_jobs_may_name_specs() {
        let t = corefarm_proto::gcc::GccToolchain {
            target: "arm-none-eabi".into(),
            version: "12.2.0".into(),
            banner: "(SDK) 12.2.0".into(),
            fingerprint: "f".into(),
            cxx: false,
            drivers: Vec::new(),
        };
        let with_tc = |args: &[&str]| CompileJob {
            toolchain: Some(corefarm_proto::gcc::GccNeed::new("arm-none-eabi-gcc", &t, false)),
            ..job("arm-none-eabi-gcc", args)
        };
        assert!(validate(&with_tc(&["--specs=nano.specs", "-specs=nosys.specs"])).is_ok());
        // Paths are checked when the toolchain is known (`gcc::resolve_specs`);
        // everything else stays forbidden.
        assert!(validate(&with_tc(&["-fplugin=x.so"])).is_err());
        assert!(validate(&with_tc(&["-B/tmp"])).is_err());
    }

    /// Compiles one preprocessed function for each major target with the
    /// local clang and checks the object format. This is what lets a helper
    /// on any OS serve initiators on any OS. Skipped when clang is missing.
    #[test]
    fn clang_cross_targets() {
        let workdir = std::env::temp_dir().join(format!("corefarm-helper-test-{}", std::process::id()));
        let shared = Shared {
            control: control::Control::new(control::Policy { slots: 1, ..Default::default() }),
            workdir: workdir.clone(),
            compilers: Mutex::new(HashMap::new()),
            msvc: msvc::Tools::default(),
            gcc: gcc::Registry::default(),
            sandbox: false,
            netns: false,
            allow_network: false,
            cas: Cas::open(workdir.join("cas"), 1 << 30).unwrap(),
            meta: MetaCache::new(Duration::from_secs(1), 10),
            timeout: Duration::from_secs(60),
            tls: None,
            transfer: Mutex::default(),
        };
        if shared.compiler_info("clang").is_none() {
            eprintln!("clang not found, skipping");
            return;
        }
        fs::create_dir_all(&shared.workdir).unwrap();

        // (initiator triple, object file magic)
        let cases: &[(&str, &[u8])] = &[
            ("x86_64-linux-gnu", b"\x7fELF"),
            ("aarch64-linux-gnu", b"\x7fELF"),
            ("x86_64-pc-windows-msvc", &[0x64, 0x86]), // COFF machine AMD64
            ("arm64-apple-darwin", &[0xcf, 0xfa, 0xed, 0xfe]), // Mach-O 64-bit
        ];
        for (triple, magic) in cases {
            let mut j = job("clang", &["-O2"]);
            j.target = triple.to_string();
            j.preprocessed = b"# 1 \"add.c\"\nint add(int a, int b) { return a + b; }\n".to_vec();
            let Ok(Plan::Gcc { program, args }) = shared.plan(&j) else { panic!("{triple}: no plan") };
            let res = execute(&shared.workdir, &j, &program, &args, &Cancel::default()).unwrap();
            assert_eq!(res.exit_code, 0, "{triple}: {}", String::from_utf8_lossy(&res.stderr));
            let obj = res.object.unwrap();
            assert!(obj.starts_with(magic), "{triple}: unexpected object header {:02x?}", &obj[..4]);
        }

        // gcc jobs are never retargeted.
        let mut j = job("gcc", &[]);
        j.target = "riscv64-unknown-elf".into();
        if shared.compiler_info("gcc").is_some() {
            assert!(shared.target_args(&j).is_err());
        }
        let _ = fs::remove_dir_all(&shared.workdir);
    }
}
