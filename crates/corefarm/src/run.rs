//! `corefarm run`: runs a build with process interception (Linux).
//!
//! Extracts the embedded `LD_PRELOAD` shim, then runs the build command with
//! the shim preloaded. Every exec of a listed program anywhere in the build's
//! process tree is redirected through `corefarm`, so no `CC=` or build file
//! changes are needed, and programs other than compilers can be distributed.

use std::process::Command;

pub const USAGE: &str = "\
usage: corefarm init [--coordinator HOST:PORT | --helper HOST:PORT] [--join BUNDLE] [OPTIONS]
       corefarm doctor [--json] [-- <compile or build command>]
       corefarm upgrade [FILE]
       corefarm <program> [args...]
       corefarm run [--intercept PROG,...] [--exec PROG,...] [--export DIR] -- <command> [args...]
       corefarm tasks FILE [-j N] [--keep-going]
       corefarm cache [stats|clear]
       corefarm cache serve --listen ADDR --dir DIR [OPTIONS]

init writes the config file and sets up corefarmd (see corefarm init --help); doctor checks the
setup and tells what to fix (see corefarm doctor --help). Start with: corefarm init, corefarm doctor,
corefarm run -- make -j32.
upgrade installs the newest version of your coordinator, or a downloaded package.

Wrapper mode runs one program through corefarmd (CC=\"corefarm gcc\"). With cl or clang-cl,
each source of a /c invocation becomes its own job; installed as cl.exe, corefarm acts as
\"corefarm cl\".

run (Linux) starts <command> with process interception:
  --intercept PROG,...  programs to route through corefarm (default: @compilers, i.e. every
                        cc, c++, gcc, g++, clang, clang++ with any target prefix or version
                        suffix, such as arm-none-eabi-gcc or gcc-12, wherever it is installed)
  --exec PROG,...       non-compiler programs that may run remotely in the sandbox; they are
                        intercepted too. Only list deterministic tools that read files and write
                        files, nothing else (code generators, compilers for other languages).
                        A name, or a path if only that one is meant.
                        Adds to [daemon] remote_tools from the config file.
  --export DIR          let remote jobs of this build read DIR too (adds to COREFARM_EXPORT);
                        repeatable

When corefarmd has helpers, run sets MAKEFLAGS=-jN and CMAKE_BUILD_PARALLEL_LEVEL=N (unless
already set) to its local plus helper slots.

tasks runs the commands described in a TOML task file, in dependency order and in parallel,
each through corefarmd (see corefarm tasks --help).

cache shows or clears the local result cache; cache serve runs a shared cache server
(see corefarm cache serve --help).

Environment:
  COREFARM_SOCKET    corefarmd endpoint
  COREFARM_EXPORT    extra directories remote jobs may read, colon-separated
  COREFARM_PROJECT_ROOT  project root to use instead of the detected one
  COREFARM_AUTOSTART 0: don't start corefarmd in the background when it isn't running
  COREFARM_CACHE     1: reuse results of identical compiles (key: compiler, options, preprocessed source)
  COREFARM_CACHE_DIR, COREFARM_CACHE_SIZE (MB)
  COREFARM_CACHE_REMOTE  shared cache server, http(s)://host:port
  COREFARM_CACHE_TOKEN   bearer token for it; COREFARM_CACHE_REMOTE_READ_ONLY=1: never upload
  COREFARM_CACHE_REMOTE_CA  CA certificate of an https server
  COREFARM_VERBOSE   explain local fallbacks
  COREFARM_NO_EXEC   never use sandboxed remote execution
  COREFARM_MSVC_CLANG_CL=0  compile cl.exe jobs only on helpers with the same cl.exe
  COREFARM_MSVC_PCH=expand  distribute /Yu sources without the precompiled header
  COREFARM_MSVC_ZI=z7       distribute /ZI sources, compiled with /Z7
  COREFARM_MSVC_JOBS        parallel jobs per cl invocation (default: 2 x CPUs)
  COREFARM_CL, COREFARM_CLANG_CL  the real compiler when installed as cl.exe / clang-cl.exe

  COREFARM_SUMMARY   0: no build summary at the end of corefarm run";

/// Intercept list entry for every compiler name `is_compiler_name` accepts,
/// matched by the shim wherever the program lives.
pub const ALL_COMPILERS: &str = "@compilers";

pub fn main(args: &[std::ffi::OsString]) -> i32 {
    match run(args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("corefarm run: {e:#}");
            2
        }
    }
}

fn split_list(v: &str) -> Vec<String> {
    v.split([',', ':']).filter(|s| !s.is_empty()).map(String::from).collect()
}

/// A program of `--exec`. A path becomes absolute, as the build changes directories.
fn program_entry(e: &str) -> String {
    if !e.contains('/') || e.starts_with('*') {
        return e.to_owned();
    }
    let p = corefarm_proto::config::expand(e);
    std::path::absolute(&p).map_or(p, |abs| abs.display().to_string())
}

/// Options of `corefarm run`.
#[derive(Debug, Default, PartialEq)]
struct Options {
    intercept: Option<Vec<String>>,
    exec: Vec<String>,
    exports: Vec<String>,
    command: Vec<String>,
}

fn parse(args: &[String]) -> anyhow::Result<Options> {
    use anyhow::{Context, bail};
    let mut o = Options::default();
    let mut i = 0;
    while i < args.len() {
        let value = || args.get(i + 1).with_context(|| format!("{} needs a value", args[i]));
        match args[i].as_str() {
            "--intercept" => o.intercept = Some(split_list(value()?)),
            "--exec" => o.exec.extend(split_list(value()?).iter().map(|e| program_entry(e))),
            "--export" => o.exports.push(value()?.clone()),
            "--" => {
                i += 1;
                break;
            }
            a if a.starts_with('-') => bail!("unknown option {a}\n{USAGE}"),
            _ => break,
        }
        i += 2;
    }
    o.command = args[i..].to_vec();
    if o.command.is_empty() {
        bail!("no command given\n{USAGE}");
    }
    Ok(o)
}

/// `COREFARM_EXPORT` for the build: the existing value plus `--export` dirs,
/// made absolute (relative to where `corefarm run` was started).
fn export_env(extra: &[String]) -> Option<String> {
    let mut list: Vec<String> = std::env::var("COREFARM_EXPORT").ok().into_iter().filter(|v| !v.is_empty()).collect();
    for e in extra {
        let p = std::path::PathBuf::from(corefarm_proto::config::expand(e));
        let abs = std::path::absolute(&p).unwrap_or(p);
        list.push(abs.display().to_string());
    }
    (!list.is_empty()).then(|| list.join(":"))
}

/// The slots corefarmd can use, or `None` without a daemon.
fn capacity() -> Option<crate::summary::Capacity> {
    use corefarm_proto::{DaemonMsg, StubMsg, ipc, read_frame, write_frame};
    let mut sock = ipc::connect(&ipc::default_endpoint()).ok()?;
    write_frame(&mut sock, &StubMsg::Capacity).ok()?;
    match read_frame(&mut sock).ok()? {
        DaemonMsg::Capacity { local, remote } => Some(crate::summary::Capacity { local, remote }),
        _ => None,
    }
}

/// `MAKEFLAGS` and `CMAKE_BUILD_PARALLEL_LEVEL` for local plus helper slots,
/// unless the user set them. Nothing without helpers: the tools' defaults fit.
fn parallel_env(cap: Option<crate::summary::Capacity>) -> Vec<(&'static str, String)> {
    let Some(cap) = cap.filter(|c| c.remote > 0) else { return Vec::new() };
    let n = cap.local + cap.remote;
    let unset = |k: &str| std::env::var_os(k).is_none_or(|v| v.is_empty());
    let mut out = Vec::new();
    if unset("MAKEFLAGS") {
        out.push(("MAKEFLAGS", format!("-j{n}")));
    }
    if unset("CMAKE_BUILD_PARALLEL_LEVEL") {
        out.push(("CMAKE_BUILD_PARALLEL_LEVEL", n.to_string()));
    }
    out
}

fn run(args: &[std::ffi::OsString]) -> anyhow::Result<i32> {
    use anyhow::Context;
    let args: Vec<String> =
        args.iter().map(|a| a.to_str().map(String::from)).collect::<Option<_>>().context("non-UTF-8 argument")?;
    let Options { intercept, mut exec, exports, command } = parse(&args)?;

    // The allow list from the config file: these tools may go to helpers,
    // so they have to be intercepted. Everything else runs locally.
    let config = corefarm_proto::config::Config::load().daemon;
    for t in config.remote_tools {
        if !exec.contains(&t) {
            exec.push(t);
        }
    }
    let mut names = intercept.unwrap_or_else(|| vec![ALL_COMPILERS.to_owned()]);
    for e in exec.iter().chain(crate::programs::test_programs(&config.remote_tests)) {
        if !names.contains(e) {
            names.push(e.clone());
        }
    }

    let shim = shim::install()?;
    let stub = std::env::current_exe().context("locate corefarm executable")?;
    let preload = match std::env::var("LD_PRELOAD") {
        Ok(existing) if !existing.is_empty() => format!("{}:{existing}", shim.display()),
        _ => shim.display().to_string(),
    };
    crate::autostart::announce();
    let summary = crate::summary::SummaryFile::create();
    let cap = capacity();
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..])
        .env("LD_PRELOAD", preload)
        .env("COREFARM_STUB", stub)
        .env("COREFARM_INTERCEPT", names.join(":"))
        .env("COREFARM_EXEC", exec.join(":"))
        .env(corefarm_proto::status::BUILD_ENV, crate::autostart::build_tag(&command))
        .env_remove(crate::NESTED_ENV);
    if let Some(v) = export_env(&exports) {
        cmd.env("COREFARM_EXPORT", v);
    }
    for (k, v) in parallel_env(cap) {
        if std::env::var_os("COREFARM_VERBOSE").is_some() {
            eprintln!("[corefarm] {k}={v}");
        }
        cmd.env(k, v);
    }
    match &summary {
        Some(f) => cmd.env(crate::summary::FILE_ENV, f.path()),
        None => cmd.env_remove(crate::summary::FILE_ENV),
    };
    let started = std::time::Instant::now();
    let status = cmd.status().with_context(|| format!("run {}", command[0]))?;
    if let Some(f) = summary {
        let ctx = crate::summary::Context { capacity: cap, intercepted: names };
        eprintln!("{}", f.summary().render_with(started.elapsed(), &ctx));
    }
    Ok(corefarm_proto::exit_code(status))
}

/// The environment `corefarm run` gives a build, for `corefarm doctor`'s
/// trace mode: preload shim, stub and the programs to intercept.
#[cfg(corefarm_shim)]
pub fn trace_env() -> anyhow::Result<Vec<(String, String)>> {
    use anyhow::Context;
    let config = corefarm_proto::config::Config::load().daemon;
    let exec = config.remote_tools;
    let mut names = vec![ALL_COMPILERS.to_owned()];
    let tests = crate::programs::test_programs(&config.remote_tests);
    names.extend(exec.iter().chain(tests).filter(|e| !names.contains(e)).cloned().collect::<Vec<_>>());
    let stub = std::env::current_exe().context("locate corefarm executable")?;
    Ok(vec![
        ("LD_PRELOAD".into(), shim::install()?.display().to_string()),
        ("COREFARM_STUB".into(), stub.display().to_string()),
        ("COREFARM_INTERCEPT".into(), names.join(":")),
        ("COREFARM_EXEC".into(), exec.join(":")),
    ])
}

#[cfg(corefarm_shim)]
mod shim {
    use std::path::PathBuf;

    use anyhow::{Context, Result};

    const SHIM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libcorefarm_shim.so"));

    /// Writes the shim to a per-user cache directory (once per version) and
    /// returns its path.
    pub fn install() -> Result<PathBuf> {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
            .unwrap_or_else(std::env::temp_dir)
            .join("corefarm");
        std::fs::create_dir_all(&base).with_context(|| format!("create {}", base.display()))?;
        let hash = corefarm_proto::digest_hex(&corefarm_proto::digest(SHIM));
        let path = base.join(format!("libcorefarm_shim-{}.so", &hash[..16]));
        if std::fs::read(&path).ok().as_deref() != Some(SHIM) {
            crate::outputs::write_atomic(&path, SHIM, Some(0o755))?;
        }
        Ok(path)
    }
}

#[cfg(not(corefarm_shim))]
mod shim {
    pub fn install() -> anyhow::Result<std::path::PathBuf> {
        anyhow::bail!("process interception is not available in this build (Linux only)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn list_parsing() {
        assert_eq!(split_list("a,b:c,,"), vec!["a", "b", "c"]);
    }

    #[test]
    fn option_parsing() {
        let o = parse(&v(&["--export", "/sdk", "--intercept", "gcc,cc", "--", "make", "-j4"])).unwrap();
        assert_eq!(o.exports, ["/sdk"]);
        assert_eq!(o.intercept, Some(v(&["gcc", "cc"])));
        assert_eq!(o.command, ["make", "-j4"]);
        assert_eq!(parse(&v(&["ninja"])).unwrap().command, ["ninja"]);
        assert!(parse(&v(&["--export"])).is_err());
        assert!(parse(&v(&["--bogus", "x"])).is_err());
        assert!(parse(&v(&["--"])).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn exec_paths_are_absolute() {
        assert_eq!(
            parse(&v(&["--exec", "gen,/opt/gen,*/bin/gen", "x"])).unwrap().exec,
            ["gen", "/opt/gen", "*/bin/gen"]
        );
        let here = std::env::current_dir().unwrap().join("bin/gen").display().to_string();
        assert_eq!(parse(&v(&["--exec", "bin/gen", "x"])).unwrap().exec, [here]);
    }

    #[test]
    fn parallelism_only_with_helpers() {
        use crate::summary::Capacity;
        assert!(parallel_env(None).is_empty());
        assert!(parallel_env(Some(Capacity { local: 8, remote: 0 })).is_empty());
        let env = parallel_env(Some(Capacity { local: 8, remote: 6 }));
        // Whatever the test environment sets is kept.
        if std::env::var_os("MAKEFLAGS").is_none() {
            assert!(env.contains(&("MAKEFLAGS", "-j14".to_string())));
        }
        if std::env::var_os("CMAKE_BUILD_PARALLEL_LEVEL").is_none() {
            assert!(env.contains(&("CMAKE_BUILD_PARALLEL_LEVEL", "14".to_string())));
        }
    }
}
