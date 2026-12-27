//! `corefarm <compiler> [args...]`
//!
//! Drop-in compiler wrapper (`CC="corefarm gcc"`). Asks `corefarmd` for a slot:
//! - local slot: runs the real compiler, holding the socket so the slot stays taken;
//! - remote slot: preprocesses locally, sends the result to `corefarmd`, writes the
//!   returned object file.
//!
//! Anything that can't be distributed, or any failure on the way, falls back to
//! running the real compiler locally, so the build never breaks because of corefarm.

mod args;

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio, exit};

use anyhow::{Context, Result, bail};
use corefarm_proto::ipc::{self, LocalStream};
use corefarm_proto::{CompileJob, DaemonMsg, StubMsg, exit_code, read_frame, write_frame};

enum Outcome {
    /// Finished remotely with this exit code.
    Done(i32),
    /// Run the compiler locally. Holds the corefarmd connection (if any) until done.
    Local(Option<LocalStream>),
}

fn main() {
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    if argv.is_empty() {
        eprintln!("usage: corefarm <compiler> [args...]");
        exit(2);
    }
    let code = match try_remote(&argv) {
        Ok(Outcome::Done(code)) => code,
        Ok(Outcome::Local(slot)) => {
            let code = run_local(&argv);
            drop(slot);
            code
        }
        Err(e) => {
            eprintln!("corefarm: {e:#}; compiling locally");
            run_local(&argv)
        }
    };
    exit(code);
}

fn verbose() -> bool {
    std::env::var_os("COREFARM_VERBOSE").is_some()
}

fn try_remote(argv: &[OsString]) -> Result<Outcome> {
    let Some(argv) = argv.iter().map(|a| a.to_str().map(str::to_owned)).collect::<Option<Vec<_>>>() else {
        return Ok(Outcome::Local(None));
    };
    let (compiler, rest) = argv.split_first().expect("argv checked non-empty");
    let Some(plan) = args::analyze(compiler, rest) else {
        return Ok(Outcome::Local(None));
    };
    let Ok(mut sock) = ipc::connect(&ipc::default_endpoint()) else {
        return Ok(Outcome::Local(None));
    };

    write_frame(&mut sock, &StubMsg::Acquire { source: plan.source.clone() })?;
    match read_frame(&mut sock)? {
        DaemonMsg::RunLocal => return Ok(Outcome::Local(Some(sock))),
        DaemonMsg::RunRemote => {}
        other => bail!("unexpected reply from corefarmd: {other:?}"),
    }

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
        compiler: compiler.clone(),
        args: plan.remote_args,
        lang: plan.lang,
        source: plan.source,
        cwd: std::env::current_dir()?.to_string_lossy().into_owned(),
        target,
        preprocessed: pre.stdout,
    };
    write_frame(&mut sock, &StubMsg::Compile(job))?;

    match read_frame(&mut sock)? {
        DaemonMsg::Done(res) => {
            std::io::stdout().write_all(&res.stdout)?;
            std::io::stderr().write_all(&res.stderr)?;
            if res.exit_code == 0 {
                let obj = res.object.context("helper reported success but sent no object file")?;
                write_atomic(Path::new(&plan.output), &obj)?;
            }
            Ok(Outcome::Done(res.exit_code))
        }
        DaemonMsg::Fallback(reason) => {
            if verbose() {
                eprintln!("corefarm: {reason}; compiling locally");
            }
            Ok(Outcome::Local(None))
        }
        other => bail!("unexpected reply from corefarmd: {other:?}"),
    }
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".corefarm-tmp.{}", std::process::id()));
    fs::write(&tmp, data).with_context(|| format!("write {}", Path::new(&tmp).display()))?;
    fs::rename(&tmp, path).with_context(|| format!("rename to {}", path.display()))
}

fn run_local(argv: &[OsString]) -> i32 {
    match Command::new(&argv[0]).args(&argv[1..]).status() {
        Ok(status) => exit_code(status),
        Err(e) => {
            eprintln!("corefarm: cannot run {}: {e}", argv[0].to_string_lossy());
            127
        }
    }
}
