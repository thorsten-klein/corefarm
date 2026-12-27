//! `corefarm doctor -- COMMAND`: which jobs of a command would go where.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use corefarm_proto::{compiler_basename, is_compiler_name};
use serde::{Deserialize, Serialize};

use super::checks::{self, Env};
use super::{Level, Opts, Report};
use crate::args;

/// Set by `corefarm doctor` for the build it traces: the file wrappers record
/// their command lines in.
const TRACE_ENV: &str = "COREFARM_DOCTOR_TRACE";
const SECTION: &str = "Command";
/// Unexported files listed per job.
const MAX_LISTED: usize = 5;

/// One intercepted program run.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Invocation {
    pub cwd: String,
    pub argv: Vec<String>,
}

/// For the wrapper: in a traced build, records the command line and runs it
/// locally. Returns the exit code, or `None` outside a traced build.
pub fn hook(argv: &[std::ffi::OsString]) -> Option<i32> {
    let file = std::env::var_os(TRACE_ENV).filter(|f| !f.is_empty())?;
    let inv = Invocation {
        cwd: std::env::current_dir().unwrap_or_default().display().to_string(),
        argv: argv.iter().map(|a| a.to_string_lossy().into_owned()).collect(),
    };
    if let Ok(line) = serde_json::to_string(&inv) {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&file) {
            let _ = f.write_all(format!("{line}\n").as_bytes());
        }
    }
    // SAFETY: single-threaded. Whatever the program runs isn't intercepted.
    unsafe { std::env::set_var(crate::NESTED_ENV, "1") };
    let status = Command::new(&argv[0]).args(&argv[1..]).status();
    Some(status.map_or(127, corefarm_proto::exit_code))
}

pub fn command(r: &mut Report, env: &Env, opts: &Opts) {
    let name = compiler_basename(&opts.command[0]);
    let invocations = if is_compiler_name(name) {
        let cwd = std::env::current_dir().unwrap_or_default().display().to_string();
        vec![Invocation { cwd, argv: opts.command.clone() }]
    } else {
        trace_build(r, opts)
    };
    let mut compiles = 0;
    for inv in &invocations {
        compiles += usize::from(analyze(r, env, inv));
    }
    if !invocations.is_empty() && compiles == 0 {
        r.add(SECTION, Level::Fail, "none of the intercepted commands is a compile step corefarm can distribute")
            .detail("only `-c` compiles (and allowed tools) go to helpers; linking and probes stay local");
    }
}

/// The mode a job would run in on a helper, if any helper takes it.
fn mode_for(env: &Env, exec: bool, has_plan: bool) -> Option<&'static str> {
    if exec && env.exec_capable() {
        Some("exec")
    } else if has_plan && env.usable().next().is_some() {
        Some("compile")
    } else {
        None
    }
}

/// Whether `inv` is a compile step that could go remote.
fn analyze(r: &mut Report, env: &Env, inv: &Invocation) -> bool {
    let Some((program, rest)) = inv.argv.split_first() else { return false };
    let label = args::label(program, rest);
    if !is_compiler_name(compiler_basename(program)) {
        r.add(SECTION, Level::Info, format!("{label}: not a compiler; may run remotely only in exec mode"));
        return false;
    }
    let plan = args::analyze(program, rest);
    let exec = cfg!(target_os = "linux") && args::exec_eligible(rest);
    if plan.is_none() && !exec {
        r.add(SECTION, Level::Info, format!("{label}: not a compile step (linking or a probe): runs locally"));
        return false;
    }
    let mode = mode_for(env, exec, plan.is_some());
    let c = match mode {
        Some(m) => r.add(SECTION, Level::Ok, format!("{label}: recognized, would run on a helper in {m} mode")),
        None => r.add(SECTION, Level::Fail, format!("{label}: recognized, but would run locally: no helper takes it")),
    };
    c.detail(format!("directory: {}", inv.cwd));
    if mode == Some("compile") {
        let target = target_of(program, &inv.cwd).unwrap_or_else(|| "?".into());
        c.detail(format!("the helper needs `{}` for target {target} in its PATH", compiler_basename(program)));
    }
    if let Some(plan) = &plan {
        check_files(r, env, inv, plan, mode == Some("exec"));
    }
    true
}

fn target_of(program: &str, cwd: &str) -> Option<String> {
    let out = Command::new(program).arg("-dumpmachine").current_dir(cwd).stderr(Stdio::null()).output().ok()?;
    let t = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!t.is_empty()).then_some(t)
}

/// Files a sandboxed run of the job would read that aren't exported.
fn check_files(r: &mut Report, env: &Env, inv: &Invocation, plan: &args::Plan, exec: bool) {
    let mut paths = match inputs(&inv.argv[0], plan, &inv.cwd) {
        Ok(p) => p,
        Err(why) => {
            r.add(SECTION, Level::Warn, "could not preprocess the source to list its files").detail(why);
            return;
        }
    };
    if let Some(p) = crate::resolve_program(&inv.argv[0]) {
        paths.insert(p.display().to_string());
        if let Ok(real) = std::fs::canonicalize(&p) {
            paths.insert(real.display().to_string());
        }
    }
    if env.status.is_none() {
        r.add(SECTION, Level::Info, "corefarmd isn't running, so exported directories can't be checked");
        return;
    }
    let st = match crate::autostart::connect().and_then(|s| checks::query(s, &inv.cwd, paths.into_iter().collect())) {
        Ok(st) => st,
        Err(why) => {
            r.add(SECTION, Level::Warn, "could not check exported directories").detail(why);
            return;
        }
    };
    report_unexported(r, env, &st.unexported, &st.project, exec);
}

fn report_unexported(r: &mut Report, env: &Env, unexported: &[String], project: &str, exec: bool) {
    if unexported.is_empty() {
        r.add(SECTION, Level::Ok, format!("all files it reads are exported (project root: {project})"));
        return;
    }
    let n = unexported.len();
    let (level, title) = if exec {
        (Level::Fail, format!("{n} files it reads are not exported: the remote result would be discarded"))
    } else {
        (Level::Info, format!("{n} files it reads are not exported (only matters for exec mode)"))
    };
    let c = r.add(SECTION, level, title);
    c.detail(format!("project root (exported): {project}"));
    for p in unexported.iter().take(MAX_LISTED) {
        c.detail(p.clone());
    }
    if n > MAX_LISTED {
        c.detail(format!("... and {} more", n - MAX_LISTED));
    }
    let mut dirs: Vec<String> = env.config.daemon.exports.iter().map(|p| p.display().to_string()).collect();
    dirs.extend(export_suggestions(unexported));
    let list = dirs.iter().map(|d| format!("{d:?}")).collect::<Vec<_>>().join(", ");
    c.fix(format!("add to {}, then restart corefarmd:", crate::init::config_target().display()))
        .fix("  [daemon]")
        .fix(format!("  exports = [{list}]"));
}

/// Directories to export so that `paths` become readable: the repository a
/// file belongs to (nearest `.git`), a toolchain's prefix for programs in a
/// `bin` directory, else the file's directory. Nested ones are dropped.
pub fn export_suggestions(paths: &[String]) -> Vec<String> {
    let mut dirs: BTreeSet<PathBuf> = paths.iter().filter_map(|p| export_dir(Path::new(p))).collect();
    let all: Vec<PathBuf> = dirs.iter().cloned().collect();
    dirs.retain(|d| !all.iter().any(|o| o != d && d.starts_with(o)));
    dirs.into_iter().map(|d| d.display().to_string()).collect()
}

fn export_dir(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    if let Some(repo) = parent.ancestors().find(|d| d.parent().is_some() && d.join(".git").exists()) {
        return Some(repo.to_path_buf());
    }
    if parent.file_name().is_some_and(|n| n == "bin") {
        return parent.parent().map(Path::to_path_buf);
    }
    Some(parent.to_path_buf())
}

/// The files the preprocessor reads for `plan`, from its line markers.
fn inputs(compiler: &str, plan: &args::Plan, cwd: &str) -> Result<BTreeSet<String>, String> {
    let out = Command::new(compiler)
        .args(strip_dep_flags(&plan.preprocess_args))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("run {compiler}: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err.lines().next().unwrap_or("preprocessing failed").to_owned());
    }
    let mut files = line_marker_files(&String::from_utf8_lossy(&out.stdout), Path::new(cwd));
    files.insert(Path::new(cwd).join(&plan.source).display().to_string());
    Ok(files)
}

/// Without dependency file options: the analysis must not write files.
fn strip_dep_flags(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-MF" | "-MT" | "-MQ" => {
                it.next();
            }
            "-M" | "-MM" | "-MD" | "-MMD" | "-MP" | "-MG" => {}
            s if s.starts_with("-Wp,-M") || s.starts_with("-MF") => {}
            _ => out.push(a.clone()),
        }
    }
    out
}

/// Absolute paths named in `# 12 "file"` / `#line 12 "file"` markers.
fn line_marker_files(text: &str, cwd: &Path) -> BTreeSet<String> {
    let mut files = BTreeSet::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("# ").or_else(|| line.strip_prefix("#line ")) else { continue };
        let Some(start) = rest.find('"') else { continue };
        let Some(name) = unquote(&rest[start + 1..]) else { continue };
        if name.is_empty() || name.starts_with('<') {
            continue;
        }
        let p = Path::new(&name);
        let abs = if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) };
        files.insert(abs.display().to_string());
    }
    files
}

/// The string up to the closing quote, with `\\` and `\"` unescaped.
fn unquote(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => out.push(chars.next()?),
            c => out.push(c),
        }
    }
    None
}

#[cfg(corefarm_shim)]
fn trace_build(r: &mut Report, opts: &Opts) -> Vec<Invocation> {
    match run_traced(opts) {
        Ok((invocations, stopped, status)) => {
            report_trace(r, opts, &invocations, stopped, status);
            invocations
        }
        Err(e) => {
            r.add(SECTION, Level::Fail, format!("could not trace `{}`", opts.command.join(" ")))
                .detail(format!("{e:#}"));
            Vec::new()
        }
    }
}

#[cfg(not(corefarm_shim))]
fn trace_build(r: &mut Report, opts: &Opts) -> Vec<Invocation> {
    r.add(SECTION, Level::Info, format!("`{}` is not a compiler command", opts.command.join(" ")))
        .detail("tracing a build needs interception, which this platform doesn't have")
        .fix("pass one compile command instead: corefarm doctor -- gcc -c src/a.c -o a.o");
    Vec::new()
}

#[cfg(corefarm_shim)]
fn report_trace(r: &mut Report, opts: &Opts, invocations: &[Invocation], stopped: bool, status: Option<i32>) {
    let cmd = opts.command.join(" ");
    if invocations.is_empty() {
        r.add(SECTION, Level::Fail, format!("`{cmd}` ran no compiler that corefarm intercepts"))
            .detail("the build was up to date (nothing to compile), or it runs compilers corefarm doesn't know,")
            .detail("or the build tool is a static binary or runs in a container (no LD_PRELOAD)")
            .fix("clean the build first (e.g. make clean), or touch a source file")
            .fix("for other compiler names: corefarm run --intercept NAME,... -- <build>")
            .fix("or set the compiler: CC=\"corefarm gcc\" CXX=\"corefarm g++\"");
        return;
    }
    let how = if stopped { "stopped the build after" } else { "the build ran" };
    let c = r.add(SECTION, Level::Info, format!("traced `{cmd}`: {how} {} intercepted commands", invocations.len()));
    c.detail("in trace mode they all ran locally; the files they wrote are real build outputs");
    if let Some(code) = status.filter(|c| *c != 0 && !stopped) {
        c.detail(format!("the build exited with code {code}; run it without corefarm to see why"));
    }
}

/// Runs the build with interception, every wrapper recording its command
/// line, until it ends or `opts.jobs` compile steps were seen.
#[cfg(corefarm_shim)]
fn run_traced(opts: &Opts) -> anyhow::Result<(Vec<Invocation>, bool, Option<i32>)> {
    use std::os::unix::process::CommandExt;

    use anyhow::Context;
    let file = std::env::temp_dir().join(format!("corefarm-doctor-{}.jsonl", std::process::id()));
    std::fs::write(&file, b"").with_context(|| format!("create {}", file.display()))?;
    let mut child = Command::new(&opts.command[0])
        .args(&opts.command[1..])
        .envs(crate::run::trace_env()?)
        .env(TRACE_ENV, &file)
        .env_remove(crate::NESTED_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .with_context(|| format!("run {}", opts.command[0]))?;
    let mut stopped = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(corefarm_proto::exit_code(status));
        }
        if !stopped && read_trace(&file).iter().filter(|i| is_compile(i)).count() >= opts.jobs {
            // SAFETY: signals the build's own process group.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) };
            stopped = true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let invocations = read_trace(&file);
    let _ = std::fs::remove_file(&file);
    Ok((invocations, stopped, status))
}

#[cfg(corefarm_shim)]
fn read_trace(file: &Path) -> Vec<Invocation> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

#[cfg(corefarm_shim)]
fn is_compile(inv: &Invocation) -> bool {
    inv.argv.len() > 1 && args::exec_eligible(&inv.argv[1..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)] // Unix paths
    #[test]
    fn line_markers() {
        let text = "# 1 \"src/a.c\"\n# 1 \"<built-in>\"\n#line 3 \"/usr/include/stdio.h\" 2 3\n\
                    # 7 \"/w/we\\\"ird.h\"\nint x;\n";
        let files = line_marker_files(text, Path::new("/proj"));
        let v: Vec<&str> = files.iter().map(String::as_str).collect();
        assert_eq!(v, ["/proj/src/a.c", "/usr/include/stdio.h", "/w/we\"ird.h"]);
    }

    #[test]
    fn dep_flags_are_removed() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let args = v(&["-MD", "-MF", "a.d", "-MQ", "a.o", "-Wp,-MD,x.d", "-DX", "-E", "a.c"]);
        assert_eq!(strip_dep_flags(&args), v(&["-DX", "-E", "a.c"]));
    }

    #[test]
    fn suggestions_collapse_nested_dirs() {
        let base = std::env::temp_dir().join(format!("cf-sugg-{}", std::process::id()));
        let repo = base.join("sdk");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("include/sub")).unwrap();
        std::fs::create_dir_all(base.join("tc/bin")).unwrap();
        let p = |s: &str| base.join(s).display().to_string();
        let got = export_suggestions(&[p("sdk/include/a.h"), p("sdk/include/sub/b.h"), p("tc/bin/gcc"), p("x/y.h")]);
        assert_eq!(got, [p("sdk"), p("tc"), p("x")]);
        let _ = std::fs::remove_dir_all(&base);
    }
}
