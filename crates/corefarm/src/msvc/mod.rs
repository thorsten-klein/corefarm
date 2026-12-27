//! `cl.exe` and `clang-cl` support: `corefarm cl ...`, or the `corefarm`
//! binary copied or linked as `cl.exe` (for MSBuild's `CLToolPath`).
//!
//! Each source file of an invocation becomes one job, run in parallel like
//! `cl /MP` does:
//! 1. preprocess locally with the original driver and options (`/E`), so
//!    `/showIncludes` output and include errors appear here, as usual;
//! 2. compile the preprocessed source on a helper that has the same `cl.exe`
//!    or a `clang-cl` (`--target=<arch>-pc-windows-msvc<version>`), with
//!    `/Zi` rewritten to `/Z7` so no shared PDB or `mspdbsrv` is needed;
//! 3. write the COFF object where `/Fo` says.
//!
//! When no helper takes a job, it is compiled locally with the same options.
//! When a remote compile fails, the source is compiled again locally with
//! the original options, and that result counts: a compiler on the helper
//! must never turn a working build into a broken one, and the diagnostics
//! the user sees then come from their own compiler.

pub mod args;
pub mod rsp;

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, AtomicU64, AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};
use corefarm_proto::ipc::LocalStream;
use corefarm_proto::msvc::{ToolchainNeed, is_clang_cl, is_msvc_driver, parse_cl_banner, parse_clang_cl_version};
use corefarm_proto::{
    CompileJob, DaemonMsg, Digest, Lang, Mode, Modes, StubMsg, compiler_basename, digest, digest_hex, exit_code,
    read_frame, write_frame,
};

use self::args::{Analysis, Options, Plan, RealFs};
use crate::cache;

/// Windows limits a command line to 32767 characters; longer argument lists
/// go into a response file well before that.
const MAX_COMMAND_LINE: usize = 8000;

/// Bumped when the cache key of MSVC compiles changes.
const CACHE_FORMAT: &str = "corefarm-msvc-cache-1";

/// Whether `program` (as given to `corefarm`) is an MSVC-style driver.
pub fn is_driver(program: &str) -> bool {
    is_msvc_driver(compiler_basename(program))
}

/// Settings from the environment.
#[derive(Debug, Clone, Copy)]
struct Policy {
    options: Options,
    /// Whether `cl.exe` jobs may be compiled by `clang-cl` on helpers.
    clang_cl: bool,
    /// Parallel jobs for one invocation with several sources.
    jobs: usize,
}

impl Policy {
    fn from_env() -> Policy {
        let var = |name: &str| std::env::var(name).unwrap_or_default().to_ascii_lowercase();
        let cpus = std::thread::available_parallelism().map(std::num::NonZero::get).unwrap_or(1);
        Policy {
            options: Options {
                pch_expand: var("COREFARM_MSVC_PCH") == "expand",
                zi_to_z7: var("COREFARM_MSVC_ZI") == "z7",
            },
            clang_cl: !matches!(var("COREFARM_MSVC_CLANG_CL").as_str(), "0" | "no" | "false" | "off"),
            jobs: var("COREFARM_MSVC_JOBS").parse().ok().filter(|&n| n > 0).unwrap_or(cpus * 2),
        }
    }
}

/// When this binary runs as `cl.exe` / `clang-cl.exe` (a copy or link of
/// `corefarm`), acts as `corefarm <real compiler> args...`.
pub fn masquerade() -> Option<i32> {
    let argv0 = std::env::args_os().next()?;
    let name = compiler_basename(argv0.to_str()?).to_owned();
    if !is_msvc_driver(&name) {
        return None;
    }
    let Some(real) = real_compiler(&name) else {
        let var = if is_clang_cl(&name) { "COREFARM_CLANG_CL" } else { "COREFARM_CL" };
        eprintln!("corefarm: cannot find the real {name} in PATH (set {var} to its full path)");
        return Some(127);
    };
    let mut argv = vec![real.into_os_string()];
    argv.extend(std::env::args_os().skip(1));
    if std::env::var_os(crate::NESTED_ENV).is_some() {
        // Started by corefarm itself: never wrap twice.
        return Some(crate::run_local(&argv));
    }
    Some(compile_all(&argv))
}

/// The compiler this binary stands in for: `$COREFARM_CL` /
/// `$COREFARM_CLANG_CL`, else the first file of that name in `PATH` that
/// isn't this binary.
fn real_compiler(name: &str) -> Option<PathBuf> {
    let var = if is_clang_cl(name) { "COREFARM_CLANG_CL" } else { "COREFARM_CL" };
    if let Some(p) = std::env::var_os(var).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let me = std::env::current_exe().ok()?;
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(&file)).find(|p| p.is_file() && !same_file(p, &me))
}

/// Same file, or a copy of it (a hard link or copy of `corefarm`).
fn same_file(a: &Path, b: &Path) -> bool {
    if let (Ok(x), Ok(y)) = (a.canonicalize(), b.canonicalize()) {
        if x == y {
            return true;
        }
    }
    let len = |p: &Path| p.metadata().map(|m| m.len()).ok();
    len(a).is_some()
        && len(a) == len(b)
        && std::fs::read(a).ok().map(|d| digest(&d)) == std::fs::read(b).ok().map(|d| digest(&d))
}

/// `corefarm cl ...`: `argv[0]` is the compiler.
pub fn compile_all(argv: &[OsString]) -> i32 {
    // SAFETY: still single-threaded.
    unsafe { std::env::set_var(crate::NESTED_ENV, "1") };
    match prepare(argv) {
        Ok(Some((ctx, plans))) => run_all(&ctx, &plans),
        Ok(None) => crate::run_local(argv),
        Err(e) => {
            if crate::verbose() {
                eprintln!("corefarm: {e:#}; running locally");
            }
            crate::run_local(argv)
        }
    }
}

/// Everything the jobs of one invocation share.
struct Ctx {
    driver: String,
    id: Identity,
    cache: Option<cache::Cache>,
    remote: Option<crate::remote::Remote>,
    policy: Policy,
    cwd: PathBuf,
}

/// Analyzes the command line; `None` means run it unchanged.
fn prepare(argv: &[OsString]) -> Result<Option<(Ctx, Vec<Plan>)>> {
    let Some(argv) = argv.iter().map(|a| a.to_str().map(str::to_owned)).collect::<Option<Vec<_>>>() else {
        return Ok(None);
    };
    let (driver, rest) = argv.split_first().context("no compiler given")?;
    let args = rsp::expand(rest)?;
    let policy = Policy::from_env();
    let plans = match args::analyze(&args, policy.options, &RealFs) {
        Analysis::Jobs(plans) => plans,
        Analysis::Local(why) => {
            if crate::verbose() {
                eprintln!("corefarm: {why}; running locally");
            }
            return Ok(None);
        }
    };
    let settings = cache::Settings::from_env();
    let remote = settings.as_ref().and_then(crate::open_remote);
    let cache = settings.map(cache::Cache::new);
    if cache.is_none() && crate::autostart::connect().is_err() {
        // Nothing to gain: let the compiler handle all sources (and /MP) itself.
        return Ok(None);
    }
    let path = resolve_driver(driver).with_context(|| format!("{driver} not found"))?;
    let clang_cl = is_clang_cl(compiler_basename(driver));
    let id = Identity::get(&path, clang_cl, &plans[0].target_args)?;
    let ctx = Ctx { driver: driver.clone(), id, cache, remote, policy, cwd: std::env::current_dir()? };
    Ok(Some((ctx, plans)))
}

/// Absolute path of the compiler; on Windows `cl` means `cl.exe`.
fn resolve_driver(driver: &str) -> Option<PathBuf> {
    let has_ext = Path::new(driver).extension().is_some();
    crate::resolve_program(driver)
        .or_else(|| (cfg!(windows) && !has_ext).then(|| crate::resolve_program(&format!("{driver}.exe"))).flatten())
}

/// What the initiator's compiler is.
#[derive(Debug, Clone, PartialEq)]
struct Identity {
    clang_cl: bool,
    version: String,
    /// Target triple including the MSVC version, e.g.
    /// `x86_64-pc-windows-msvc19.38.33135`, so `clang-cl` on a helper
    /// emulates the same `cl.exe`.
    target: String,
    /// Binary and version, for the result cache.
    digest: Digest,
}

impl Identity {
    /// Probes the compiler, remembering the answer per binary (size and
    /// modification time) in `probe_dir`: running `cl.exe` once per
    /// source file would cost more than it saves.
    fn get(path: &Path, clang_cl: bool, target_args: &[String]) -> Result<Identity> {
        let meta = path.metadata().with_context(|| format!("stat {}", path.display()))?;
        let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).unwrap_or_default();
        let tag =
            format!("{}|{}|{}|{}|{clang_cl}", path.display(), meta.len(), mtime.as_nanos(), target_args.join(" "));
        let memo = probe_dir().join(format!("id-{}", &digest_hex(&digest(tag.as_bytes()))[..32]));
        if let Some(id) = std::fs::read_to_string(&memo).ok().and_then(|s| Identity::parse(&s, clang_cl)) {
            return Ok(id);
        }
        let id = if clang_cl { probe_clang_cl(path, target_args)? } else { probe_cl(path)? };
        let _ = crate::outputs::write_atomic(&memo, id.serialize().as_bytes(), None);
        Ok(id)
    }

    fn serialize(&self) -> String {
        format!("{}\n{}\n{}\n", self.version, self.target, digest_hex(&self.digest))
    }

    fn parse(s: &str, clang_cl: bool) -> Option<Identity> {
        let mut lines = s.lines();
        let (version, target, hex) = (lines.next()?, lines.next()?, lines.next()?);
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
            .collect::<Option<_>>()?;
        Some(Identity { clang_cl, version: version.into(), target: target.into(), digest: bytes.try_into().ok()? })
    }
}

/// Per-user scratch space (compiler identities, temporary files). Not the
/// shared temp directory: another user could plant identities there.
fn probe_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("corefarm").join("msvc");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn binary_digest(path: &Path, version_text: &str) -> Result<Digest> {
    let bin = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let mut h = blake3::Hasher::new();
    h.update(&digest(&bin));
    h.update(version_text.as_bytes());
    Ok(*h.finalize().as_bytes())
}

/// `cl.exe` without arguments prints its banner to stderr.
fn probe_cl(path: &Path) -> Result<Identity> {
    let out = Command::new(path).stdin(Stdio::null()).output().with_context(|| format!("run {}", path.display()))?;
    let banner = String::from_utf8_lossy(&out.stderr);
    let (version, triple) = parse_cl_banner(&banner).with_context(|| format!("unrecognized banner: {banner:?}"))?;
    let digest = binary_digest(path, &banner)?;
    Ok(Identity { clang_cl: false, target: format!("{triple}{version}"), version, digest })
}

/// `clang-cl -###` shows the effective triple, including the MSVC version
/// it detected for this machine.
fn probe_clang_cl(path: &Path, target_args: &[String]) -> Result<Identity> {
    let src = probe_dir().join("probe.c");
    if !src.exists() {
        crate::outputs::write_atomic(&src, b"", None)?;
    }
    let out = Command::new(path)
        .args(target_args)
        .args(["-###", "/c"])
        .arg(format!("/Tc{}", src.display()))
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("run {} -###", path.display()))?;
    let text = String::from_utf8_lossy(&out.stderr);
    let (version, default_target) =
        parse_clang_cl_version(&text).with_context(|| format!("unrecognized clang-cl output: {text:?}"))?;
    let target = triple_from_cc1(&text).unwrap_or(default_target);
    let digest = binary_digest(path, &format!("{version} {target}"))?;
    Ok(Identity { clang_cl: true, version, target, digest })
}

/// The `-triple` value from `clang -###` output.
fn triple_from_cc1(text: &str) -> Option<String> {
    let rest = &text[text.find("\"-triple\" \"")? + "\"-triple\" \"".len()..];
    Some(rest[..rest.find('"')?].to_owned())
}

/// Output of one job, shown when it finishes.
#[derive(Default)]
struct JobOut {
    code: i32,
    /// Preprocessor output: `/showIncludes` notes, include errors.
    pre_stderr: Vec<u8>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Runs all jobs, `policy.jobs` at a time; each one asks corefarmd for its
/// own slot. Output is shown per job as it finishes, like `cl /MP`.
fn run_all(ctx: &Ctx, plans: &[Plan]) -> i32 {
    let next = AtomicUsize::new(0);
    let worst = AtomicI32::new(0);
    let print = Mutex::new(());
    let workers = ctx.policy.jobs.clamp(1, plans.len());
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                while let Some(plan) = plans.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let out = run_job(ctx, plan);
                    let _lock = print.lock().unwrap();
                    let mut err = std::io::stderr().lock();
                    let _ = err.write_all(&out.pre_stderr);
                    let _ = err.write_all(&out.stderr);
                    let _ = std::io::stdout().lock().write_all(&out.stdout);
                    if out.code != 0 {
                        worst.fetch_max(out.code, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    worst.load(Ordering::Relaxed)
}

fn run_job(ctx: &Ctx, plan: &Plan) -> JobOut {
    let mut out = JobOut::default();
    match compile(ctx, plan, &mut out) {
        Ok(code) => out.code = code,
        Err(e) => {
            if crate::verbose() {
                eprintln!("corefarm: {}: {e:#}; compiling locally", plan.source.path);
            }
            full_local(ctx, plan, &mut out);
        }
    }
    out
}

/// How far a job got.
enum Attempt {
    /// The object is written; `out` holds the compiler's output.
    Compiled,
    /// Preprocessing failed: a real build error, already in `out`.
    Failed(i32),
    /// Compile here, holding corefarmd's slot (if any) meanwhile.
    Local(Option<LocalStream>),
}

fn compile(ctx: &Ctx, plan: &Plan, out: &mut JobOut) -> Result<i32> {
    let mut pre = None;
    let mut key = None;
    if let Some(cache) = &ctx.cache {
        let p = preprocess(ctx, plan, out)?;
        let Some(p) = p else { return Ok(out.code) };
        let k = cache_key(ctx, plan, &p);
        if let Some((hit, _shared)) = crate::lookup(cache, ctx.remote.as_ref(), &k) {
            crate::outputs::write_atomic(Path::new(&plan.output), &hit.object.unpack()?, None)?;
            out.stdout = hit.stdout;
            out.stderr = hit.stderr;
            if crate::verbose() {
                eprintln!("corefarm: cache hit for {}", plan.source.path);
            }
            crate::report_cache_hit(&plan.source.path);
            return Ok(0);
        }
        pre = Some(p);
        key = Some(k);
    }
    match remote(ctx, plan, &mut pre, out)? {
        Attempt::Compiled => {}
        Attempt::Failed(code) => return Ok(code),
        Attempt::Local(slot) => {
            let compiled = match &pre {
                Some(p) => compile_preprocessed_here(ctx, plan, p, out)?,
                None => false,
            };
            if !compiled {
                let code = full_local(ctx, plan, out);
                drop(slot);
                return Ok(code);
            }
        }
    }
    if let (Some(cache), Some(key)) = (&ctx.cache, key) {
        let object = std::fs::read(&plan.output).with_context(|| format!("read {}", plan.output))?;
        let entry = cache::Entry {
            object: corefarm_proto::Blob::pack(&object),
            stdout: out.stdout.clone(),
            stderr: out.stderr.clone(),
        };
        let stored = cache::encode(&entry).and_then(|data| cache.put_raw(&key, &data).map(|()| data));
        match stored {
            Ok(data) => crate::upload(cache, ctx.remote.as_ref(), &key, &data),
            Err(e) if crate::verbose() => eprintln!("corefarm: result cache: {e:#}"),
            Err(_) => {}
        }
    }
    Ok(0)
}

/// Preprocesses to memory. `None` when preprocessing failed (`out.code` set).
fn preprocess(ctx: &Ctx, plan: &Plan, out: &mut JobOut) -> Result<Option<Vec<u8>>> {
    let o = run_driver(&ctx.driver, &plan.preprocess_args)?;
    out.pre_stderr = o.stderr;
    if !o.status.success() {
        out.code = exit_code(o.status);
        return Ok(None);
    }
    Ok(Some(o.stdout))
}

/// What a job accepts on a helper.
fn need(ctx: &Ctx, plan: &Plan) -> ToolchainNeed {
    ToolchainNeed {
        target: ctx.id.target.clone(),
        cl_version: (!ctx.id.clang_cl).then(|| ctx.id.version.clone()),
        // `/GL` objects hold compiler-specific IR: only the same cl.exe will do.
        clang_cl: !plan.whole_program && (ctx.id.clang_cl || ctx.policy.clang_cl),
    }
}

fn remote(ctx: &Ctx, plan: &Plan, pre: &mut Option<Vec<u8>>, out: &mut JobOut) -> Result<Attempt> {
    let Ok(mut sock) = crate::autostart::connect() else { return Ok(Attempt::Local(None)) };
    let label = args::label(&ctx.driver, plan);
    let modes = Modes { compile: true, exec: false };
    let acquire = StubMsg::AcquireMsvc { label, modes, need: need(ctx, plan) };
    write_frame(&mut sock, &crate::autostart::first_message(acquire))?;
    match read_frame(&mut sock)? {
        DaemonMsg::RunLocal => return Ok(Attempt::Local(Some(sock))),
        DaemonMsg::RunRemote(Mode::Compile) => {}
        other => bail!("unexpected reply from corefarmd: {other:?}"),
    }
    let preprocessed = match pre.take() {
        Some(p) => p,
        None => match preprocess(ctx, plan, out)? {
            Some(p) => p,
            None => return Ok(Attempt::Failed(out.code)),
        },
    };
    let job = CompileJob {
        compiler: compiler_basename(&ctx.driver).to_owned(),
        args: plan.remote_args.clone(),
        lang: plan.source.lang,
        source: plan.source.path.clone(),
        cwd: ctx.cwd.to_string_lossy().into_owned(),
        target: ctx.id.target.clone(),
        preprocessed,
        toolchain: None,
    };
    write_frame(&mut sock, &StubMsg::Compile(job.clone()))?;
    let res = match read_frame(&mut sock)? {
        DaemonMsg::Done(res) => res,
        DaemonMsg::Fallback(why) => {
            if crate::verbose() {
                eprintln!("corefarm: {why}; compiling {} locally", plan.source.path);
            }
            *pre = Some(job.preprocessed);
            return Ok(Attempt::Local(None));
        }
        other => bail!("unexpected reply from corefarmd: {other:?}"),
    };
    *pre = Some(job.preprocessed);
    if res.exit_code != 0 {
        if crate::verbose() {
            eprintln!("corefarm: remote compile of {} failed; compiling locally", plan.source.path);
        }
        // Not `Local(None)` with the preprocessed source: the full local
        // compile gives the authoritative result.
        *pre = None;
        return Ok(Attempt::Local(None));
    }
    let object = res.object.context("helper reported success but sent no object file")?;
    crate::outputs::write_atomic(Path::new(&plan.output), &object, None)?;
    out.stdout = res.stdout;
    out.stderr = res.stderr;
    Ok(Attempt::Compiled)
}

/// Compiles already preprocessed source with the local compiler, exactly
/// like a helper would, so the result can be cached. Returns false when that
/// failed; the caller then compiles from the original source.
fn compile_preprocessed_here(ctx: &Ctx, plan: &Plan, pre: &[u8], out: &mut JobOut) -> Result<bool> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = probe_dir().join(format!("job-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir)?;
    let _cleanup = RemoveDir(&dir);
    let input = dir.join(if plan.source.lang == Lang::C { "input.i" } else { "input.ii" });
    std::fs::write(&input, pre)?;
    let mut args = plan.remote_args.clone();
    let lang = if plan.source.lang == Lang::C { "/Tc" } else { "/Tp" };
    args.extend(["/nologo".into(), "/c".into(), format!("{lang}{}", input.display()), format!("/Fo{}", plan.output)]);
    let o = run_driver(&ctx.driver, &args)?;
    if !o.status.success() {
        return Ok(false);
    }
    out.stdout = corefarm_proto::msvc::rename_input_line(&o.stdout, &input.to_string_lossy(), &plan.source.path);
    out.stderr = o.stderr;
    Ok(true)
}

struct RemoveDir<'a>(&'a Path);

impl Drop for RemoveDir<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0);
    }
}

/// Compiles the source here from scratch. Its output replaces anything an
/// earlier attempt produced.
fn full_local(ctx: &Ctx, plan: &Plan, out: &mut JobOut) -> i32 {
    *out = JobOut::default();
    out.code = match run_driver(&ctx.driver, &plan.local_args) {
        Ok(o) => {
            out.stdout = o.stdout;
            out.stderr = o.stderr;
            exit_code(o.status)
        }
        Err(e) => {
            out.stderr = format!("corefarm: cannot run {}: {e:#}\n", ctx.driver).into_bytes();
            127
        }
    };
    out.code
}

/// Runs the compiler with `args`, through a response file when the command
/// line would get too long for Windows.
fn run_driver(driver: &str, args: &[String]) -> Result<Output> {
    let mut cmd = Command::new(driver);
    cmd.stdin(Stdio::null());
    let len: usize = args.iter().map(|a| a.len() + 3).sum();
    let _rsp = if len > MAX_COMMAND_LINE {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path =
            probe_dir().join(format!("args-{}-{}.rsp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        rsp::write(&path, args)?;
        cmd.arg(format!("@{}", path.display()));
        Some(rsp::TempRsp(path))
    } else {
        cmd.args(args);
        None
    };
    cmd.output().with_context(|| format!("run {driver}"))
}

/// Cache key of an MSVC compile: like `cache::key`, over the compiler
/// identity and target, the compile options, the language, the preprocessed
/// source and (with debug info, which records it) the working directory.
/// Whether `clang-cl` may stand in for `cl.exe` is part of it, so switching
/// that off never returns objects `clang-cl` made.
fn cache_key(ctx: &Ctx, plan: &Plan, preprocessed: &[u8]) -> Digest {
    let mut h = blake3::Hasher::new();
    let mut field = |name: &str, value: &[u8]| {
        h.update(name.as_bytes());
        h.update(&(value.len() as u64).to_le_bytes());
        h.update(value);
    };
    field("format", CACHE_FORMAT.as_bytes());
    field("compiler", &ctx.id.digest);
    field("target", ctx.id.target.as_bytes());
    field("clang-cl", &[u8::from(need(ctx, plan).clang_cl)]);
    field("lang", format!("{:?}", plan.source.lang).as_bytes());
    for a in &plan.remote_args {
        field("arg", a.as_bytes());
    }
    if plan.debug {
        field("cwd", ctx.cwd.to_string_lossy().as_bytes());
    }
    field("preprocessed", &digest(preprocessed));
    *h.finalize().as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(clang_cl_allowed: bool) -> Ctx {
        Ctx {
            driver: "cl".into(),
            id: Identity {
                clang_cl: false,
                version: "19.38.33135".into(),
                target: "x86_64-pc-windows-msvc19.38.33135".into(),
                digest: [1; 32],
            },
            cache: None,
            remote: None,
            policy: Policy { options: Options::default(), clang_cl: clang_cl_allowed, jobs: 1 },
            cwd: PathBuf::from("C:\\w"),
        }
    }

    fn plan(args: &[&str]) -> Plan {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        match args::analyze(&args, Options::default(), &RealFs) {
            Analysis::Jobs(mut j) => j.remove(0),
            Analysis::Local(why) => panic!("{why}"),
        }
    }

    #[test]
    fn cache_key_covers_compile_options_not_paths() {
        let c = ctx(true);
        let a = plan(&["/c", "/O2", "/Iinc", "/DX", "a.cpp", "/Fobuild\\a.obj"]);
        let b = plan(&["/c", "/O2", "/Iother", "src\\a.cpp", "/Foelsewhere\\"]);
        assert_eq!(cache_key(&c, &a, b"int x;"), cache_key(&c, &b, b"int x;"));
        assert_ne!(cache_key(&c, &a, b"int x;"), cache_key(&c, &a, b"int y;"));
        let o1 = plan(&["/c", "/O1", "a.cpp"]);
        assert_ne!(cache_key(&c, &a, b"i"), cache_key(&c, &o1, b"i"));
        // C vs C++ of the same text.
        assert_ne!(cache_key(&c, &plan(&["/c", "a.c"]), b"i"), cache_key(&c, &plan(&["/c", "a.cpp"]), b"i"));
        // Substitution policy.
        assert_ne!(cache_key(&c, &a, b"i"), cache_key(&ctx(false), &a, b"i"));
    }

    #[test]
    fn cache_key_includes_cwd_only_with_debug_info() {
        let (x, mut y) = (ctx(true), ctx(true));
        y.cwd = PathBuf::from("D:\\other");
        let plain = plan(&["/c", "a.cpp"]);
        assert_eq!(cache_key(&x, &plain, b"i"), cache_key(&y, &plain, b"i"));
        let debug = plan(&["/c", "/Zi", "a.cpp"]);
        assert_ne!(cache_key(&x, &debug, b"i"), cache_key(&y, &debug, b"i"));
        // /Zi and /Z7 build the same object now.
        assert_eq!(cache_key(&x, &debug, b"i"), cache_key(&x, &plan(&["/c", "/Z7", "a.cpp"]), b"i"));
    }

    #[test]
    fn toolchain_need() {
        let c = ctx(true);
        let n = need(&c, &plan(&["/c", "a.cpp"]));
        assert_eq!(n.cl_version.as_deref(), Some("19.38.33135"));
        assert!(n.clang_cl);
        assert!(!need(&c, &plan(&["/c", "/GL", "a.cpp"])).clang_cl, "/GL needs the same cl.exe");
        assert!(!need(&ctx(false), &plan(&["/c", "a.cpp"])).clang_cl);
    }

    #[test]
    fn identity_memo_roundtrip() {
        let id = ctx(true).id;
        assert_eq!(Identity::parse(&id.serialize(), false), Some(id));
        assert_eq!(Identity::parse("garbage", false), None);
    }

    #[test]
    fn cc1_triple() {
        let text = r#" "/usr/bin/clang-cl" "-cc1" "-triple" "x86_64-pc-windows-msvc19.20.0" "-S""#;
        assert_eq!(triple_from_cc1(text).as_deref(), Some("x86_64-pc-windows-msvc19.20.0"));
        assert_eq!(triple_from_cc1("nothing"), None);
    }

    /// clang-cl stands in for the MSVC driver on Linux: preprocess, then
    /// compile the preprocessed source like a helper does. Skipped without
    /// clang-cl.
    #[test]
    fn clang_cl_identity_and_local_compile() {
        let Some(driver) = ["clang-cl", "clang-cl-19", "clang-cl-18", "clang-cl-17", "clang-cl-14"]
            .into_iter()
            .find(|d| crate::resolve_program(d).is_some())
        else {
            eprintln!("clang-cl not found, skipping");
            return;
        };
        let path = crate::resolve_program(driver).unwrap();
        let id = probe_clang_cl(&path, &[]).unwrap();
        assert!(id.target.contains("windows-msvc"), "{}", id.target);
        assert!(id.clang_cl);

        let d = std::env::temp_dir().join(format!("corefarm-msvc-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("h.h"), "#define V 41\n").unwrap();
        let src = d.join("a.c");
        std::fs::write(&src, "#include \"h.h\"\nint f(void) { return V + 1; }\n").unwrap();
        let obj = d.join("a.obj");
        let p = plan(&["/c", "/Zi", "/showIncludes", &format!("/Fo{}", obj.display()), "--", src.to_str().unwrap()]);
        let c =
            Ctx { driver: driver.into(), id, cache: None, remote: None, policy: Policy::from_env(), cwd: d.clone() };
        let mut out = JobOut::default();
        let pre = preprocess(&c, &p, &mut out).unwrap().expect("preprocessing works");
        assert!(String::from_utf8_lossy(&out.pre_stderr).contains("h.h"), "include notes from preprocessing");
        assert!(compile_preprocessed_here(&c, &p, &pre, &mut out).unwrap());
        assert_eq!(&std::fs::read(&obj).unwrap()[..2], &[0x64, 0x86], "COFF AMD64 object");
        let _ = std::fs::remove_dir_all(&d);
    }
}
