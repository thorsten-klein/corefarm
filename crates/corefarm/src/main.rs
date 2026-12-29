//! `corefarm`: the initiator-side wrapper.
//!
//! ```text
//! corefarm <program> [args...]                 run one job through corefarmd
//! corefarm run [--intercept a,b] -- <cmd...>   run a build with interception (Linux)
//! corefarm tasks FILE [-j N]                   run the commands of a task file
//! corefarm cache [stats|clear|serve]           local result cache, shared cache server
//! corefarm certs init|issue|bundle|list|revoke the farm's certificates, see `certs`
//! corefarm init [--helper H | --coordinator C] write the config file, set up corefarmd
//! corefarm upgrade [FILE]                       install the coordinator's version, or a downloaded one
//! corefarm doctor [--json] [-- <cmd...>]       check the setup, explain where jobs would go
//! corefarm cl [args...]                        MSVC driver, see `msvc` (also: installed as cl.exe)
//! ```
//!
//! As a wrapper (`CC="corefarm gcc"`, or via the interception shim), it asks
//! `corefarmd` for a slot:
//! - local slot: runs the program here, holding the socket so the slot stays taken;
//! - remote, `Compile` mode: preprocesses here, the helper compiles, writes the object;
//! - remote, `Exec` mode: the helper runs the original command in a sandbox,
//!   reading this machine's files; the files it wrote are applied here.
//!
//! Anything that can't be distributed, or any failure on the way, falls back
//! to running the program locally, so a build never breaks because of corefarm.

mod args;
mod autostart;
mod basedir;
mod cache;
mod cache_server;
mod certs;
mod doctor;
mod http;
mod init;
mod msvc;
mod outputs;
mod race;
mod remote;
mod rsp;
mod run;
mod summary;
mod tasks;
mod toolchain;
mod upgrade;

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio, exit};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use corefarm_proto::gcc::GccNeed;
use corefarm_proto::ipc::{self, LocalStream};
use corefarm_proto::{
    Blob, CompileJob, DaemonMsg, Digest, ExecJob, Lang, Mode, Modes, StubMsg, compiler_basename, exit_code,
    is_compiler_name, read_frame, write_frame,
};

/// Set in the environment of everything this wrapper runs locally, so the
/// interception shim leaves those processes alone.
pub const NESTED_ENV: &str = "COREFARM_NESTED";

enum Outcome {
    /// Finished remotely with this exit code.
    Done(i32),
    /// Run the program locally. Holds the corefarmd connection (if any) until done.
    Local(Option<LocalStream>),
    /// A late remote job was also run locally, and the local run was used
    /// (see `race.rs`); exit code of that run.
    Raced(i32),
}

fn main() {
    // Installed as cl.exe / clang-cl.exe (MSBuild's CLToolPath).
    if let Some(code) = msvc::masquerade() {
        exit(code);
    }
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    match argv.first().and_then(|a| a.to_str()) {
        None | Some("-h" | "--help") => {
            println!("{}", run::USAGE);
            exit(if argv.is_empty() { 2 } else { 0 });
        }
        Some("--version") => {
            println!("corefarm {}", corefarm_proto::VERSION);
            exit(0);
        }
        Some("run") => exit(run::main(&argv[1..])),
        Some("tasks") => exit(tasks::main(&argv[1..])),
        Some("cache") => exit(cache_cmd(&argv[1..])),
        Some("certs") => exit(certs::main(&argv[1..])),
        Some("doctor") => exit(doctor::main(&argv[1..])),
        Some("init") => exit(init::main(&argv[1..])),
        Some("upgrade") => exit(upgrade::main(&argv[1..])),
        _ => {}
    }
    if let Some(code) = doctor::trace_hook(&argv) {
        exit(code);
    }
    if argv[0].to_str().is_some_and(msvc::is_driver) {
        exit(msvc::compile_all(&argv));
    }
    // SAFETY: still single-threaded.
    unsafe { std::env::set_var(NESTED_ENV, "1") };
    summary::mark_start();

    let miss = match prepare_cache(&argv) {
        Ok(Prepared::Done(code)) => exit(code),
        Ok(Prepared::Miss(m)) => Some(*m),
        Ok(Prepared::Skip) => None,
        Err(e) => {
            if verbose() {
                eprintln!("corefarm: result cache: {e:#}");
            }
            None
        }
    };

    // Base directories add options to the command (see `basedir.rs`).
    let argv = miss.as_ref().and_then(|m| m.argv.clone()).unwrap_or(argv);
    let code = match try_remote(&argv, miss.as_ref()) {
        Ok(Outcome::Done(code)) => {
            summary::record(summary::Kind::Remote, None);
            code
        }
        Ok(Outcome::Raced(code)) => {
            summary::record(summary::Kind::Fallback, summary::take_fallback().as_deref());
            code
        }
        Ok(Outcome::Local(slot)) => {
            let code = run_local(&argv);
            let had_slot = slot.is_some();
            if let Some(mut sock) = slot {
                let _ = write_frame(&mut sock, &StubMsg::LocalDone { exit_code: code });
            }
            match (had_slot, summary::take_fallback()) {
                (_, Some(why)) => summary::record(summary::Kind::Fallback, Some(&why)),
                (true, None) => summary::record(summary::Kind::Local, None),
                (false, None) => summary::record(summary::Kind::Other, None),
            }
            code
        }
        Err(e) => {
            eprintln!("corefarm: {e:#}; running locally");
            summary::record(summary::Kind::Fallback, Some(&format!("{e:#}")));
            run_local(&argv)
        }
    };
    if let Some(m) = miss {
        if code == 0 {
            if let Err(e) = m.store() {
                if verbose() {
                    eprintln!("corefarm: result cache: {e:#}");
                }
            }
        }
    }
    exit(code);
}

/// `corefarm cache [stats|clear|serve]`.
const CACHE_USAGE: &str = "\
usage: corefarm cache [stats]   entries, size and hit counters of the local result cache
       corefarm cache clear     remove all entries
       corefarm cache serve ... run a shared cache server (see corefarm cache serve --help)";

fn cache_cmd(args: &[OsString]) -> i32 {
    if args.first().is_some_and(|a| a == "serve") {
        return cache_server::main(&args[1..]);
    }
    if args.iter().any(|a| a.to_str().is_some_and(corefarm_proto::cli::is_help)) {
        println!("{CACHE_USAGE}");
        return 0;
    }
    if let Some(extra) = args.get(1) {
        eprintln!("corefarm cache: unexpected argument {}\n{CACHE_USAGE}", extra.to_string_lossy());
        return 2;
    }
    let enabled = cache::Settings::from_env();
    let is_enabled = enabled.is_some();
    // Inspecting or clearing works while the cache is switched off, too.
    let settings = enabled.or_else(|| {
        // SAFETY: single-threaded.
        unsafe { std::env::set_var("COREFARM_CACHE", "1") };
        cache::Settings::from_env()
    });
    let Some(settings) = settings else {
        eprintln!("corefarm cache: no cache directory (set COREFARM_CACHE_DIR)");
        return 1;
    };
    let c = cache::Cache::new(settings);
    match args.first().and_then(|a| a.to_str()).unwrap_or("stats") {
        "stats" => {
            let (n, bytes) = c.stats();
            println!("directory: {}", c.settings().dir.display());
            println!("enabled:   {}", if is_enabled { "yes" } else { "no (set COREFARM_CACHE=1 or [cache] enabled)" });
            println!("entries:   {n}");
            println!("size:      {:.1} MiB of {} MiB", bytes as f64 / 1048576.0, c.settings().max_bytes / 1048576);
            print_counters(&c);
            0
        }
        "clear" => match c.clear() {
            Ok(()) => {
                println!("cleared {}", c.settings().dir.display());
                0
            }
            Err(e) => {
                eprintln!("corefarm cache: {e:#}");
                1
            }
        },
        other => {
            eprintln!("corefarm cache: unknown command {other:?} (use stats, clear or serve)");
            2
        }
    }
}

fn print_counters(c: &cache::Cache) {
    use cache::Counter;
    println!("hits:      {} local, {} shared", c.counter(Counter::LocalHit), c.counter(Counter::RemoteHit));
    println!("misses:    {}", c.counter(Counter::Miss));
    match &c.settings().remote {
        Some(r) => {
            let mode = if r.read_only { "read-only" } else { "read-write" };
            println!("shared:    {} ({mode})", r.url);
            println!("uploads:   {}", c.counter(Counter::Upload));
            println!("errors:    {} (shared cache unreachable or refused)", c.counter(Counter::RemoteError));
        }
        None => println!("shared:    none"),
    }
}

/// Output of the job, kept while it runs so it can be cached.
static CAPTURE: Mutex<Option<(Vec<u8>, Vec<u8>)>> = Mutex::new(None);

fn emit_stdout(b: &[u8]) {
    let _ = std::io::stdout().write_all(b);
    if let Some(c) = CAPTURE.lock().unwrap().as_mut() {
        c.0.extend_from_slice(b);
    }
}

fn emit_stderr(b: &[u8]) {
    let _ = std::io::stderr().write_all(b);
    if let Some(c) = CAPTURE.lock().unwrap().as_mut() {
        c.1.extend_from_slice(b);
    }
}

fn capturing() -> bool {
    CAPTURE.lock().unwrap().is_some()
}

enum Prepared {
    /// Answered from the cache, or preprocessing failed: exit with this code.
    Done(i32),
    /// Not cached yet; run the job and store its result.
    Miss(Box<CacheMiss>),
    /// Cache off, or this job can't be cached.
    Skip,
}

struct CacheMiss {
    /// The command with the base directory prefix maps added, run instead
    /// of the original one so the object matches its key.
    argv: Option<Vec<OsString>>,
    cache: cache::Cache,
    remote: Option<remote::Remote>,
    key: Digest,
    output: PathBuf,
    preprocessed: Vec<u8>,
    preprocess_stderr: Vec<u8>,
}

impl CacheMiss {
    fn store(self) -> Result<()> {
        let object = std::fs::read(&self.output).with_context(|| format!("read {}", self.output.display()))?;
        let (stdout, stderr) = CAPTURE.lock().unwrap().take().unwrap_or_default();
        let data = cache::encode(&cache::Entry { object: Blob::pack(&object), stdout, stderr })?;
        self.cache.put_raw(&self.key, &data)?;
        upload(&self.cache, self.remote.as_ref(), &self.key, &data);
        Ok(())
    }
}

/// Uploads an encoded entry to the shared cache unless it is read-only or
/// backing off. Failures only count; they never fail the build.
pub(crate) fn upload(cache: &cache::Cache, remote: Option<&remote::Remote>, key: &Digest, data: &[u8]) {
    if let Some(r) = remote.filter(|r| !r.read_only() && !r.backing_off()) {
        match r.put(key, data) {
            Ok(()) => cache.count(cache::Counter::Upload),
            Err(e) => remote_error(cache, "upload", &e),
        }
    }
}

fn remote_error(cache: &cache::Cache, what: &str, e: &anyhow::Error) {
    cache.count(cache::Counter::RemoteError);
    if verbose() {
        eprintln!("corefarm: shared cache {what}: {e:#}");
    }
}

/// The shared cache client, if one is configured and usable.
pub(crate) fn open_remote(settings: &cache::Settings) -> Option<remote::Remote> {
    let r = settings.remote.as_ref()?;
    match remote::Remote::new(r, &settings.dir) {
        Ok(remote) => Some(remote),
        Err(e) => {
            if verbose() {
                eprintln!("corefarm: shared cache {}: {e:#}", r.url);
            }
            None
        }
    }
}

/// Looks a key up locally, then in the shared cache. Shared hits are kept
/// locally, so the next build doesn't need the network.
pub(crate) fn lookup(
    cache: &cache::Cache,
    remote: Option<&remote::Remote>,
    key: &Digest,
) -> Option<(cache::Entry, bool)> {
    if let Some(hit) = cache.get(key) {
        return Some((hit, false));
    }
    let r = remote.filter(|r| !r.backing_off())?;
    let data = match r.get(key) {
        Ok(data) => data?,
        Err(e) => {
            remote_error(cache, "lookup", &e);
            return None;
        }
    };
    let Some(entry) = cache::decode(&data) else {
        remote_error(cache, "lookup", &anyhow::anyhow!("undecodable entry"));
        return None;
    };
    let _ = cache.put_raw(key, &data);
    Some((entry, true))
}

/// Looks the compile up in the result cache (when enabled). Preprocesses
/// locally to compute the key; the dependency file (`-MD`) is written by that
/// step, so it is up to date on a hit as well.
fn prepare_cache(argv: &[OsString]) -> Result<Prepared> {
    let Some(settings) = cache::Settings::from_env() else { return Ok(Prepared::Skip) };
    let Some((program, rest)) = command_line(argv) else { return Ok(Prepared::Skip) };
    if !is_compiler_name(compiler_basename(&program)) {
        return Ok(Prepared::Skip);
    }
    let program = &program;
    let Some(plan) = args::analyze(program, &rest).filter(cache::cacheable) else { return Ok(Prepared::Skip) };
    let Some(path) = resolve_program(program) else { return Ok(Prepared::Skip) };
    let id = cache::compiler_id(&path, &plan.target_args)?;
    let (plan, argv) = with_base_dirs(&settings, program, &rest, plan, &id);

    let pre = Command::new(program)
        .args(&plan.preprocess_args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("run {program} -E"))?;
    if !pre.status.success() {
        let _ = std::io::stderr().write_all(&pre.stderr);
        return Ok(Prepared::Done(exit_code(pre.status)));
    }
    let cwd = std::env::current_dir()?;
    let key = cache::key_with(&id, &plan, &cwd, &pre.stdout, &settings.base_dirs);
    let remote = open_remote(&settings);
    let cache = cache::Cache::new(settings);

    if let Some((hit, shared)) = lookup(&cache, remote.as_ref(), &key) {
        let object = hit.object.unpack()?;
        outputs::write_atomic(Path::new(&plan.output), &object, None)?;
        let _ = std::io::stdout().write_all(&hit.stdout);
        let _ = std::io::stderr().write_all(&hit.stderr);
        cache.count(if shared { cache::Counter::RemoteHit } else { cache::Counter::LocalHit });
        if verbose() {
            eprintln!("corefarm: {}cache hit for {}", if shared { "shared " } else { "" }, plan.source);
        }
        report_cache_hit(&plan.source);
        return Ok(Prepared::Done(0));
    }
    cache.count(cache::Counter::Miss);
    *CAPTURE.lock().unwrap() = Some((Vec::new(), Vec::new()));
    Ok(Prepared::Miss(Box::new(CacheMiss {
        argv,
        cache,
        remote,
        key,
        output: PathBuf::from(&plan.output),
        preprocessed: pre.stdout,
        preprocess_stderr: pre.stderr,
    })))
}

/// With base directories configured (and a compiler that understands
/// `-ffile-prefix-map`), the compile gets the prefix maps: returns the plan
/// for the changed command and the command itself. Otherwise the plan as is.
fn with_base_dirs(
    settings: &cache::Settings,
    program: &str,
    rest: &[String],
    plan: args::Plan,
    id: &Digest,
) -> (args::Plan, Option<Vec<OsString>>) {
    let bases = &settings.base_dirs;
    if bases.is_empty() || !basedir::compiler_supports_map(program, &corefarm_proto::digest_hex(id), &settings.dir) {
        return (plan, None);
    }
    let mut args = rest.to_vec();
    args.extend(bases.compiler_flags());
    match args::analyze(program, &args) {
        Some(p) => {
            let argv = std::iter::once(program.to_owned()).chain(args).map(OsString::from).collect();
            (p, Some(argv))
        }
        None => (plan, None),
    }
}

/// Tells corefarmd about a cache hit, for its log and statistics.
fn report_cache_hit(label: &str) {
    summary::record(summary::Kind::Cached, None);
    if let Ok(mut sock) = ipc::connect(&ipc::default_endpoint()) {
        let _ = write_frame(&mut sock, &autostart::first_message(StubMsg::CacheHit { label: label.to_owned() }));
    }
}

/// The program and its arguments as UTF-8, with a compiler's response files
/// expanded. `None` for arguments that aren't UTF-8 (these run locally).
fn command_line(argv: &[OsString]) -> Option<(String, Vec<String>)> {
    let mut argv = argv.iter().map(|a| a.to_str().map(str::to_owned)).collect::<Option<Vec<_>>>()?.into_iter();
    let program = argv.next()?;
    let rest: Vec<String> = argv.collect();
    let rest = if is_compiler_name(compiler_basename(&program)) { rsp::expand(&rest) } else { rest };
    Some((program, rest))
}

fn verbose() -> bool {
    std::env::var_os("COREFARM_VERBOSE").is_some()
}

/// `COREFARM_ALLOW_NETWORK=1`: this job asks for network access in the
/// sandbox. Helpers grant it only when their own `allow_network` is on.
fn allow_network() -> bool {
    std::env::var("COREFARM_ALLOW_NETWORK").is_ok_and(|v| !v.is_empty() && v != "0")
}

/// Programs (by file name) the user allowed to run on helpers besides
/// compilers: `COREFARM_EXEC` (set by `corefarm run --exec` and `corefarm
/// tasks`) plus `[daemon] remote_tools`.
fn extra_programs() -> Vec<String> {
    let mut list: Vec<String> = std::env::var("COREFARM_EXEC")
        .unwrap_or_default()
        .split([':', ','])
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    list.extend(corefarm_proto::config::Config::load().daemon.remote_tools);
    list
}

/// Which remote modes are possible for this invocation.
fn modes_for(program: &str, args: &[String], plan: Option<&args::Plan>) -> Modes {
    let name = compiler_basename(program);
    let exec_supported = cfg!(target_os = "linux") && std::env::var_os("COREFARM_NO_EXEC").is_none();
    let exec =
        exec_supported && if is_compiler_name(name) { args::exec_eligible(args) } else { tool_may_run_remotely(name) };
    Modes { compile: plan.is_some(), exec }
}

/// A non-compiler program may go to a helper when it is allowed and isn't
/// reading data from stdin.
fn tool_may_run_remotely(name: &str) -> bool {
    if !extra_programs().iter().any(|p| p == name) {
        return false;
    }
    if stdin_carries_data() {
        if verbose() {
            eprintln!("corefarm: {name} may read stdin, which remote jobs don't get; running locally");
        }
        return false;
    }
    true
}

/// Whether stdin is a pipe, file or socket, i.e. likely input for the
/// program. Remote jobs get no stdin, so such tools run locally.
#[cfg(unix)]
fn stdin_carries_data() -> bool {
    // SAFETY: fstat only writes into the provided struct.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(0, &mut st) } != 0 {
        return false;
    }
    matches!(st.st_mode & libc::S_IFMT, libc::S_IFIFO | libc::S_IFREG | libc::S_IFSOCK)
}

#[cfg(not(unix))]
fn stdin_carries_data() -> bool {
    false
}

/// What corefarm knows about one invocation before asking `corefarmd`.
struct Job {
    program: String,
    args: Vec<String>,
    plan: Result<args::Plan, args::Skip>,
    /// The GCC toolchain compile mode needs, with the target it reports.
    gcc: Option<GccNeed>,
}

impl Job {
    fn new(program: String, args: Vec<String>) -> Job {
        let plan = if is_compiler_name(compiler_basename(&program)) {
            args::analyze_why(&program, &args)
        } else {
            Err(args::Skip::NotCompile)
        };
        let mut job = Job { program, args, plan, gcc: None };
        job.identify_toolchain();
        job
    }

    /// For GCC compiles: the toolchain identity, and `-specs=` checked.
    fn identify_toolchain(&mut self) {
        let Ok(plan) = &mut self.plan else { return };
        let Some((path, tc)) = toolchain::identify(&self.program) else { return };
        if let Err(why) = toolchain::specs_for_remote(&path, &mut plan.remote_args) {
            self.plan = Err(args::Skip::Why(why));
            return;
        }
        self.gcc = Some(GccNeed::new(compiler_basename(&self.program), &tc, plan.lang == Lang::Cxx));
    }

    fn label(&self) -> String {
        // `corefarm tasks` names jobs by task id.
        match (std::env::var("COREFARM_LABEL").ok().filter(|l| !l.is_empty()), &self.plan) {
            (Some(l), _) => l,
            (None, Ok(p)) => p.source.clone(),
            (None, Err(_)) => args::label(&self.program, &self.args),
        }
    }

    fn acquire(&self, modes: Modes) -> StubMsg {
        let label = self.label();
        match &self.gcc {
            Some(need) if modes.compile => StubMsg::AcquireGcc { label, modes, need: need.clone() },
            _ => StubMsg::Acquire { label, modes },
        }
    }
}

fn try_remote(argv: &[OsString], miss: Option<&CacheMiss>) -> Result<Outcome> {
    let Some((program, rest)) = command_line(argv) else {
        return Ok(Outcome::Local(None));
    };
    let mut job = Job::new(program, rest);
    let modes = modes_for(&job.program, &job.args, job.plan.as_ref().ok());
    if !modes.compile && !modes.exec {
        if let Err(args::Skip::Why(why)) = &job.plan {
            note_local(&job.label(), why);
        }
        return Ok(Outcome::Local(None));
    }
    let mut sock = match autostart::connect() {
        Ok(sock) => sock,
        Err(why) => {
            if verbose() {
                eprintln!("corefarm: {why}; running locally");
            }
            summary::note_fallback(&why);
            return Ok(Outcome::Local(None));
        }
    };

    write_frame(&mut sock, &autostart::first_message(job.acquire(modes)))?;
    let mode = match read_frame(&mut sock)? {
        DaemonMsg::RunLocal => return Ok(Outcome::Local(Some(sock))),
        DaemonMsg::RunLocalBecause(why) => {
            note_local(&job.label(), &why);
            return Ok(Outcome::Local(Some(sock)));
        }
        DaemonMsg::RunRemote(mode) => mode,
        other => bail!("unexpected reply from corefarmd: {other:?}"),
    };
    match mode {
        Mode::Compile => {
            let target = job.gcc.take().map(|n| n.target);
            let argv: Vec<String> = std::iter::once(job.program.clone()).chain(job.args.iter().cloned()).collect();
            let plan = job.plan.ok().context("corefarmd chose compile mode for a non-compile job")?;
            remote_compile(&mut sock, &argv, plan, target, miss)
        }
        Mode::Exec => {
            let argv: Vec<String> = std::iter::once(job.program.clone()).chain(job.args.iter().cloned()).collect();
            remote_exec(&mut sock, &argv)
        }
    }
}

/// A job runs locally for a reason the user should be able to see.
fn note_local(label: &str, why: &str) {
    if verbose() {
        eprintln!("corefarm: {label}: {why}; running locally");
    }
    summary::note_fallback(why);
}

fn handle_fallback(reason: String) -> Result<Outcome> {
    if verbose() {
        eprintln!("corefarm: {reason}; running locally");
    }
    summary::note_fallback(&reason);
    Ok(Outcome::Local(None))
}

/// What the daemon's answer to a remote job came to.
enum Reply {
    Msg(DaemonMsg),
    /// The job was late, ran locally as well, and the local run won.
    Raced(i32),
}

/// Waits for the daemon's answer to a job. When the daemon says the job is
/// late, runs it locally as well and keeps the first result.
fn await_reply(sock: &mut LocalStream, argv: &[String]) -> Result<Reply> {
    let msg = read_frame(sock)?;
    let DaemonMsg::Speculate(why) = msg else { return Ok(Reply::Msg(msg)) };
    if verbose() {
        eprintln!("corefarm: {why}; running {} locally as well", argv[0]);
    }
    let local: Vec<OsString> = argv.iter().map(OsString::from).collect();
    match race::race(sock, &local)? {
        race::Winner::Remote(msg) => Ok(Reply::Msg(msg)),
        race::Winner::Local { code, stdout, stderr, reason } => {
            emit_stdout(&stdout);
            emit_stderr(&stderr);
            summary::note_fallback(&reason);
            let _ = write_frame(sock, &StubMsg::LocalDone { exit_code: code });
            Ok(Reply::Raced(code))
        }
    }
}

fn remote_compile(
    sock: &mut LocalStream,
    argv: &[String],
    plan: args::Plan,
    target: Option<String>,
    miss: Option<&CacheMiss>,
) -> Result<Outcome> {
    let compiler = argv[0].as_str();
    let preprocessed = match miss {
        // Already preprocessed for the cache key.
        Some(m) => {
            emit_stderr(&m.preprocess_stderr);
            m.preprocessed.clone()
        }
        None => {
            let pre = Command::new(compiler)
                .args(&plan.preprocess_args)
                .stdin(Stdio::null())
                .stderr(Stdio::inherit())
                .output()
                .with_context(|| format!("run {compiler} -E"))?;
            if !pre.status.success() {
                // Preprocessor errors are real build errors; they are already on stderr.
                return Ok(Outcome::Done(exit_code(pre.status)));
            }
            pre.stdout
        }
    };

    let target = match target {
        Some(t) => t,
        None => dump_machine(compiler, &plan.target_args)?,
    };

    let job = CompileJob {
        compiler: compiler.to_owned(),
        args: plan.remote_args,
        lang: plan.lang,
        source: plan.source,
        cwd: std::env::current_dir()?.to_string_lossy().into_owned(),
        target,
        preprocessed,
        // Filled in by corefarmd from the need it matched.
        toolchain: None,
    };
    write_frame(sock, &StubMsg::Compile(job))?;

    let msg = match await_reply(sock, argv)? {
        Reply::Msg(msg) => msg,
        Reply::Raced(code) => return Ok(Outcome::Raced(code)),
    };
    match msg {
        DaemonMsg::Done(res) => {
            emit_stdout(&res.stdout);
            emit_stderr(&res.stderr);
            if res.exit_code == 0 {
                let obj = res.object.context("helper reported success but sent no object file")?;
                outputs::write_atomic(Path::new(&plan.output), &obj, None)?;
            }
            Ok(Outcome::Done(res.exit_code))
        }
        DaemonMsg::Fallback(reason) => handle_fallback(reason),
        other => bail!("unexpected reply from corefarmd: {other:?}"),
    }
}

/// The compiler's target triple (`-dumpmachine`).
fn dump_machine(compiler: &str, target_args: &[String]) -> Result<String> {
    let out = Command::new(compiler)
        .args(target_args)
        .arg("-dumpmachine")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("run {compiler} -dumpmachine"))?;
    let target = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if target.is_empty() {
        bail!("{compiler} -dumpmachine printed nothing");
    }
    Ok(target)
}

/// Absolute path of `program`, searching `$PATH` like `execvp`.
pub fn resolve_program(program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        let p = Path::new(program);
        let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().ok()?.join(p) };
        return abs.is_file().then_some(abs);
    }
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(program)).find(|p| is_executable(p))
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    p.is_file()
}

/// Environment for a remote job: everything except corefarm's own variables,
/// the preload shim and likely secrets.
pub fn remote_env() -> Vec<(String, String)> {
    const SECRET_HINTS: &[&str] = &["TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL", "API_KEY", "PRIVATE"];
    std::env::vars()
        .filter(|(k, _)| {
            let upper = k.to_ascii_uppercase();
            !upper.starts_with("COREFARM_")
                && !matches!(upper.as_str(), "LD_PRELOAD" | "LD_AUDIT" | "SSH_AUTH_SOCK" | "GPG_AGENT_INFO")
                && !SECRET_HINTS.iter().any(|h| upper.contains(h))
        })
        .collect()
}

#[cfg(unix)]
fn ids() -> (u32, u32, u32) {
    unsafe {
        let umask = libc::umask(0o022);
        libc::umask(umask);
        (libc::getuid(), libc::getgid(), umask as u32)
    }
}

#[cfg(not(unix))]
fn ids() -> (u32, u32, u32) {
    (0, 0, 0o022)
}

/// Per-build settings for corefarmd: `COREFARM_PROJECT_ROOT` and
/// `COREFARM_EXPORT` (colon-separated), with `~` and variables expanded.
fn job_scope() -> corefarm_proto::JobScope {
    use corefarm_proto::config::expand;
    let project = std::env::var("COREFARM_PROJECT_ROOT").ok().filter(|p| !p.is_empty()).map(|p| expand(&p));
    let exports =
        std::env::var("COREFARM_EXPORT").unwrap_or_default().split(':').filter(|s| !s.is_empty()).map(expand).collect();
    corefarm_proto::JobScope { project, exports }
}

fn remote_exec(sock: &mut LocalStream, argv: &[String]) -> Result<Outcome> {
    let (program, args) = argv.split_first().expect("argv checked non-empty");
    let Some(abs) = resolve_program(program) else {
        return handle_fallback(format!("{program} not found in PATH"));
    };
    let (uid, gid, umask) = ids();
    let mut remote_argv = vec![abs.to_string_lossy().into_owned()];
    remote_argv.extend(args.iter().cloned());
    let job = ExecJob {
        argv: remote_argv,
        env: remote_env(),
        cwd: std::env::current_dir()?.to_string_lossy().into_owned(),
        uid,
        gid,
        umask,
        label: args::label(program, args),
        // Filled in by corefarmd.
        session: 0,
        immutable: Vec::new(),
        project: String::new(),
        allow_network: allow_network(),
    };
    write_frame(sock, &StubMsg::ExecScoped { job, scope: job_scope() })?;
    let msg = match await_reply(sock, argv)? {
        Reply::Msg(msg) => msg,
        Reply::Raced(code) => return Ok(Outcome::Raced(code)),
    };
    match msg {
        DaemonMsg::ExecDone(res) => {
            outputs::apply(res.outputs)?;
            emit_stdout(&res.stdout);
            emit_stderr(&res.stderr);
            Ok(Outcome::Done(res.exit_code))
        }
        DaemonMsg::Fallback(reason) => handle_fallback(reason),
        other => bail!("unexpected reply from corefarmd: {other:?}"),
    }
}

fn run_local(argv: &[OsString]) -> i32 {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    if capturing() {
        // Collected for the result cache. stdin stays connected.
        return match cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).output() {
            Ok(out) => {
                emit_stdout(&out.stdout);
                emit_stderr(&out.stderr);
                exit_code(out.status)
            }
            Err(e) => {
                eprintln!("corefarm: cannot run {}: {e}", argv[0].to_string_lossy());
                127
            }
        };
    }
    match cmd.status() {
        Ok(status) => exit_code(status),
        Err(e) => {
            eprintln!("corefarm: cannot run {}: {e}", argv[0].to_string_lossy());
            127
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_filter_drops_secrets_and_preload() {
        unsafe {
            std::env::set_var("COREFARM_TEST_SECRET_TOKEN", "x");
            std::env::set_var("MY_API_KEY", "x");
            std::env::set_var("LD_PRELOAD", "/x.so");
            std::env::set_var("CFLAGS_FOR_TEST", "-O2");
        }
        let env = remote_env();
        let has = |k: &str| env.iter().any(|(n, _)| n == k);
        assert!(!has("COREFARM_TEST_SECRET_TOKEN"));
        assert!(!has("MY_API_KEY"));
        assert!(!has("LD_PRELOAD"));
        assert!(has("CFLAGS_FOR_TEST"));
    }

    // Exec mode (the only user) is Unix-only, and so are these paths.
    #[cfg(unix)]
    #[test]
    fn resolves_programs_in_path() {
        let sh = resolve_program("sh").expect("sh in PATH");
        assert!(sh.is_absolute());
        assert!(resolve_program("definitely-not-a-program-xyz").is_none());
        assert_eq!(resolve_program("/bin/sh").as_deref(), Some(Path::new("/bin/sh")));
    }

    #[test]
    fn modes() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let args = v(&["-c", "a.c", "-o", "a.o"]);
        let plan = args::analyze("gcc", &args);
        let m = modes_for("gcc", &args, plan.as_ref());
        assert!(m.compile);
        assert_eq!(m.exec, cfg!(target_os = "linux"));
        // Linking: neither.
        let link = v(&["a.o", "-o", "app"]);
        assert_eq!(modes_for("gcc", &link, None), Modes { compile: false, exec: false });
        // Unknown tools only when listed.
        assert!(!modes_for("protoc", &v(&["x.proto"]), None).exec);
    }
}
