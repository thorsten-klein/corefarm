//! `corefarm run`: runs a build with process interception (Linux).
//!
//! Extracts the embedded `LD_PRELOAD` shim, then runs the build command with
//! the shim preloaded. Every exec of a listed program anywhere in the build's
//! process tree is redirected through `corefarm`, so no `CC=` or build file
//! changes are needed, and programs other than compilers can be distributed.

use std::process::Command;

pub const USAGE: &str = "\
usage: corefarm <program> [args...]
       corefarm run [--intercept PROG,...] [--exec PROG,...] -- <command> [args...]
       corefarm tasks FILE [-j N] [--keep-going]
       corefarm cache [stats|clear]
       corefarm cache serve --listen ADDR --dir DIR [OPTIONS]

Wrapper mode runs one program through corefarmd (CC=\"corefarm gcc\"). With cl or clang-cl,
each source of a /c invocation becomes its own job; installed as cl.exe, corefarm acts as
\"corefarm cl\".

run (Linux) starts <command> with process interception:
  --intercept PROG,...  programs to route through corefarm (default: cc,c++,gcc,g++,clang,clang++
                        and versioned variants found in PATH)
  --exec PROG,...       non-compiler programs that may run remotely in the sandbox; they are
                        intercepted too. Only list deterministic tools that read files and write
                        files, nothing else (code generators, compilers for other languages).
                        Adds to [daemon] remote_tools from the config file.

tasks runs the commands described in a TOML task file, in dependency order and in parallel,
each through corefarmd (see corefarm tasks --help).

cache shows or clears the local result cache; cache serve runs a shared cache server
(see corefarm cache serve --help).

Environment:
  COREFARM_SOCKET    corefarmd endpoint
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

const DEFAULT_COMPILERS: &[&str] = &["cc", "c++", "gcc", "g++", "clang", "clang++"];

pub fn main(args: &[std::ffi::OsString]) -> i32 {
    match run(args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("corefarm run: {e:#}");
            2
        }
    }
}

/// Compiler names to intercept: the defaults plus versioned ones in PATH (gcc-12, clang-17, ...).
fn default_intercepts() -> Vec<String> {
    let mut names: Vec<String> = DEFAULT_COMPILERS.iter().map(ToString::to_string).collect();
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let Ok(entries) = std::fs::read_dir(dir) else { continue };
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if corefarm_proto::is_compiler_name(&name) && !names.contains(&name) {
                    names.push(name);
                }
            }
        }
    }
    names
}

fn split_list(v: &str) -> Vec<String> {
    v.split([',', ':']).filter(|s| !s.is_empty()).map(String::from).collect()
}

fn run(args: &[std::ffi::OsString]) -> anyhow::Result<i32> {
    use anyhow::{Context, bail};
    let args: Vec<String> =
        args.iter().map(|a| a.to_str().map(String::from)).collect::<Option<_>>().context("non-UTF-8 argument")?;
    let mut intercept: Option<Vec<String>> = None;
    let mut exec: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--intercept" => {
                intercept = Some(split_list(args.get(i + 1).context("--intercept needs a value")?));
                i += 2;
            }
            "--exec" => {
                exec.extend(split_list(args.get(i + 1).context("--exec needs a value")?));
                i += 2;
            }
            "--" => {
                i += 1;
                break;
            }
            a if a.starts_with('-') => bail!("unknown option {a}\n{USAGE}"),
            _ => break,
        }
    }
    let command = &args[i..];
    if command.is_empty() {
        bail!("no command given\n{USAGE}");
    }

    // The allow list from the config file: these tools may go to helpers,
    // so they have to be intercepted. Everything else runs locally.
    for t in corefarm_proto::config::Config::load().daemon.remote_tools {
        if !exec.contains(&t) {
            exec.push(t);
        }
    }
    let mut names = intercept.unwrap_or_else(default_intercepts);
    for e in &exec {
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
    let summary = crate::summary::SummaryFile::create();
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..])
        .env("LD_PRELOAD", preload)
        .env("COREFARM_STUB", stub)
        .env("COREFARM_INTERCEPT", names.join(":"))
        .env("COREFARM_EXEC", exec.join(":"))
        .env_remove(crate::NESTED_ENV);
    match &summary {
        Some(f) => cmd.env(crate::summary::FILE_ENV, f.path()),
        None => cmd.env_remove(crate::summary::FILE_ENV),
    };
    let started = std::time::Instant::now();
    let status = cmd.status().with_context(|| format!("run {}", command[0]))?;
    if let Some(f) = summary {
        eprintln!("{}", f.summary().render(started.elapsed()));
    }
    Ok(corefarm_proto::exit_code(status))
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

    #[test]
    fn list_parsing() {
        assert_eq!(split_list("a,b:c,,"), vec!["a", "b", "c"]);
        assert!(default_intercepts().contains(&"gcc".to_string()));
    }
}
