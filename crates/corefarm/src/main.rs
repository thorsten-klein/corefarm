//! `corefarm`: the initiator-side wrapper.
//!
//! ```text
//! corefarm <program> [args...]                 run one job through corefarmd
//! corefarm run [--intercept a,b] -- <cmd...>   run a build with interception (Linux)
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
mod cache;
mod outputs;
mod run;
mod summary;

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio, exit};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use corefarm_proto::ipc::{self, LocalStream};
use corefarm_proto::{
    Blob, CompileJob, DaemonMsg, Digest, ExecJob, Mode, Modes, StubMsg, compiler_basename, exit_code, is_compiler_name,
    read_frame, write_frame,
};

/// Set in the environment of everything this wrapper runs locally, so the
/// interception shim leaves those processes alone.
pub const NESTED_ENV: &str = "COREFARM_NESTED";

enum Outcome {
    /// Finished remotely with this exit code.
    Done(i32),
    /// Run the program locally. Holds the corefarmd connection (if any) until done.
    Local(Option<LocalStream>),
}

fn main() {
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    match argv.first().and_then(|a| a.to_str()) {
        None | Some("-h" | "--help") => {
            println!("{}", run::USAGE);
            exit(if argv.is_empty() { 2 } else { 0 });
        }
        Some("--version") => {
            println!("corefarm {}", env!("CARGO_PKG_VERSION"));
            exit(0);
        }
        Some("run") => exit(run::main(&argv[1..])),
        Some("cache") => exit(cache_cmd(&argv[1..])),
        _ => {}
    }
    // SAFETY: still single-threaded.
    unsafe { std::env::set_var(NESTED_ENV, "1") };

    let miss = match prepare_cache(&argv) {
        Ok(Prepared::Done(code)) => exit(code),
        Ok(Prepared::Miss(m)) => Some(m),
        Ok(Prepared::Skip) => None,
        Err(e) => {
            if verbose() {
                eprintln!("corefarm: result cache: {e:#}");
            }
            None
        }
    };

    let code = match try_remote(&argv, miss.as_ref()) {
        Ok(Outcome::Done(code)) => {
            summary::record(summary::Kind::Remote, None);
            code
        }
        Ok(Outcome::Local(slot)) => {
            let code = run_local(&argv);
            match (slot, summary::take_fallback()) {
                (_, Some(why)) => summary::record(summary::Kind::Fallback, Some(&why)),
                (Some(mut sock), None) => {
                    summary::record(summary::Kind::Local, None);
                    let _ = write_frame(&mut sock, &StubMsg::LocalDone { exit_code: code });
                }
                (None, None) => summary::record(summary::Kind::Other, None),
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

/// `corefarm cache [stats|clear]`.
fn cache_cmd(args: &[OsString]) -> i32 {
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
            eprintln!("corefarm cache: unknown command {other:?} (use stats or clear)");
            2
        }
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
    Miss(CacheMiss),
    /// Cache off, or this job can't be cached.
    Skip,
}

struct CacheMiss {
    cache: cache::Cache,
    key: Digest,
    output: PathBuf,
    preprocessed: Vec<u8>,
    preprocess_stderr: Vec<u8>,
}

impl CacheMiss {
    fn store(self) -> Result<()> {
        let object = std::fs::read(&self.output).with_context(|| format!("read {}", self.output.display()))?;
        let (stdout, stderr) = CAPTURE.lock().unwrap().take().unwrap_or_default();
        self.cache.put(&self.key, &cache::Entry { object: Blob::pack(&object), stdout, stderr })
    }
}

/// Looks the compile up in the result cache (when enabled). Preprocesses
/// locally to compute the key; the dependency file (`-MD`) is written by that
/// step, so it is up to date on a hit as well.
fn prepare_cache(argv: &[OsString]) -> Result<Prepared> {
    let Some(settings) = cache::Settings::from_env() else { return Ok(Prepared::Skip) };
    let Some(argv) = argv.iter().map(|a| a.to_str().map(str::to_owned)).collect::<Option<Vec<_>>>() else {
        return Ok(Prepared::Skip);
    };
    let (program, rest) = argv.split_first().expect("argv checked non-empty");
    if !is_compiler_name(compiler_basename(program)) {
        return Ok(Prepared::Skip);
    }
    let Some(plan) = args::analyze(program, rest).filter(cache::cacheable) else { return Ok(Prepared::Skip) };
    let Some(path) = resolve_program(program) else { return Ok(Prepared::Skip) };
    let id = cache::compiler_id(&path, &plan.target_args)?;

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
    let key = cache::key(&id, &plan, &cwd, &pre.stdout);
    let cache = cache::Cache::new(settings);

    if let Some(hit) = cache.get(&key) {
        let object = hit.object.unpack()?;
        outputs::write_atomic(Path::new(&plan.output), &object, None)?;
        let _ = std::io::stdout().write_all(&hit.stdout);
        let _ = std::io::stderr().write_all(&hit.stderr);
        if verbose() {
            eprintln!("corefarm: cache hit for {}", plan.source);
        }
        report_cache_hit(&plan.source);
        return Ok(Prepared::Done(0));
    }
    *CAPTURE.lock().unwrap() = Some((Vec::new(), Vec::new()));
    Ok(Prepared::Miss(CacheMiss {
        cache,
        key,
        output: PathBuf::from(&plan.output),
        preprocessed: pre.stdout,
        preprocess_stderr: pre.stderr,
    }))
}

/// Tells corefarmd about a cache hit, for its log and statistics.
fn report_cache_hit(label: &str) {
    summary::record(summary::Kind::Cached, None);
    if let Ok(mut sock) = ipc::connect(&ipc::default_endpoint()) {
        let _ = write_frame(&mut sock, &StubMsg::CacheHit { label: label.to_owned() });
    }
}

fn verbose() -> bool {
    std::env::var_os("COREFARM_VERBOSE").is_some()
}

/// Programs (by file name) the user asked to distribute besides compilers.
fn extra_programs() -> Vec<String> {
    std::env::var("COREFARM_EXEC")
        .unwrap_or_default()
        .split([':', ','])
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// Which remote modes are possible for this invocation.
fn modes_for(program: &str, args: &[String], plan: Option<&args::Plan>) -> Modes {
    let name = compiler_basename(program);
    let exec_supported = cfg!(target_os = "linux") && std::env::var_os("COREFARM_NO_EXEC").is_none();
    let exec = exec_supported
        && if is_compiler_name(name) { args::exec_eligible(args) } else { extra_programs().iter().any(|p| p == name) };
    Modes { compile: plan.is_some(), exec }
}

fn try_remote(argv: &[OsString], miss: Option<&CacheMiss>) -> Result<Outcome> {
    let Some(argv) = argv.iter().map(|a| a.to_str().map(str::to_owned)).collect::<Option<Vec<_>>>() else {
        return Ok(Outcome::Local(None));
    };
    let (program, rest) = argv.split_first().expect("argv checked non-empty");
    let plan = if is_compiler_name(compiler_basename(program)) { args::analyze(program, rest) } else { None };
    let modes = modes_for(program, rest, plan.as_ref());
    if !modes.compile && !modes.exec {
        return Ok(Outcome::Local(None));
    }
    let endpoint = ipc::default_endpoint();
    let mut sock = match ipc::connect(&endpoint) {
        Ok(sock) => sock,
        Err(e) => {
            if verbose() {
                eprintln!("corefarm: no corefarmd at {endpoint} ({e}); running locally");
            }
            summary::note_fallback("corefarmd not reachable");
            return Ok(Outcome::Local(None));
        }
    };

    let label = match &plan {
        Some(p) => p.source.clone(),
        None => args::label(program, rest),
    };
    write_frame(&mut sock, &StubMsg::Acquire { label, modes })?;
    let mode = match read_frame(&mut sock)? {
        DaemonMsg::RunLocal => return Ok(Outcome::Local(Some(sock))),
        DaemonMsg::RunRemote(mode) => mode,
        other => bail!("unexpected reply from corefarmd: {other:?}"),
    };
    match mode {
        Mode::Compile => {
            let plan = plan.context("corefarmd chose compile mode for a non-compile job")?;
            remote_compile(&mut sock, program, plan, miss)
        }
        Mode::Exec => remote_exec(&mut sock, program, rest),
    }
}

fn handle_fallback(reason: String) -> Result<Outcome> {
    if verbose() {
        eprintln!("corefarm: {reason}; running locally");
    }
    summary::note_fallback(&reason);
    Ok(Outcome::Local(None))
}

fn remote_compile(
    sock: &mut LocalStream,
    compiler: &str,
    plan: args::Plan,
    miss: Option<&CacheMiss>,
) -> Result<Outcome> {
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

    let target = Command::new(compiler)
        .args(&plan.target_args)
        .arg("-dumpmachine")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("run {compiler} -dumpmachine"))?;
    let target = String::from_utf8_lossy(&target.stdout).trim().to_owned();
    if target.is_empty() {
        bail!("{compiler} -dumpmachine printed nothing");
    }

    let job = CompileJob {
        compiler: compiler.to_owned(),
        args: plan.remote_args,
        lang: plan.lang,
        source: plan.source,
        cwd: std::env::current_dir()?.to_string_lossy().into_owned(),
        target,
        preprocessed,
    };
    write_frame(sock, &StubMsg::Compile(job))?;

    match read_frame(sock)? {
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

fn remote_exec(sock: &mut LocalStream, program: &str, args: &[String]) -> Result<Outcome> {
    let Some(abs) = resolve_program(program) else {
        return handle_fallback(format!("{program} not found in PATH"));
    };
    let (uid, gid, umask) = ids();
    let mut argv = vec![abs.to_string_lossy().into_owned()];
    argv.extend(args.iter().cloned());
    let job = ExecJob {
        argv,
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
    };
    write_frame(sock, &StubMsg::Exec(job))?;
    match read_frame(sock)? {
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
