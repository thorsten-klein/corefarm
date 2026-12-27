//! `corefarm doctor [--json] [-- COMMAND...]`: checks the setup and says how
//! to fix what is wrong.
//!
//! Without a command it checks the config file, `corefarmd`, the helpers or
//! coordinator, TLS files, the result cache and interception. With a single
//! compiler command it analyzes that compile; with a build command (Linux) it
//! runs the build with interception in trace mode, where every intercepted
//! program runs locally and is recorded, stops it after a few compile jobs
//! and analyzes those. For each: was the compiler recognized, which mode
//! would it run in, would it go to a helper, and which files would a
//! sandboxed job read that aren't exported (with the config line to add).
//!
//! Exit code 1 when something blocks distribution, 0 otherwise.

mod checks;
mod trace;
mod x509;

use std::ffi::OsString;
use std::fmt::Write as _;

use serde::Serialize;

pub use trace::hook as trace_hook;

const USAGE: &str = "\
usage: corefarm doctor [--json] [--no-start] [--jobs N] [-- COMMAND [ARGS...]]

Checks the corefarm setup: config file, corefarmd (started if needed, unless --no-start),
helpers or coordinator, sandbox, TLS files, result cache, interception. Prints what is wrong
and the exact fix. Exit code 1 if something keeps jobs from going to helpers.

With a command after --:
  a compiler command (gcc -c a.c -o a.o) is analyzed without running it remotely;
  a build command (make -j8) runs with interception in trace mode (Linux): every intercepted
  program runs locally and is recorded; the build is stopped after N compile jobs (--jobs,
  default 3) and those are analyzed: compiler recognized, mode, would it go remote, files a
  sandboxed job could not read and the config lines to add.

  --json      machine-readable report
  --no-start  don't start corefarmd when it isn't running
  --jobs N    compile jobs to record from a build command (default 3)";

/// How a check came out.
#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Info,
    Warn,
    /// Keeps jobs from going to helpers.
    Fail,
}

impl Level {
    fn mark(self) -> &'static str {
        match self {
            Level::Ok => "✓",
            Level::Info => "·",
            Level::Warn => "!",
            Level::Fail => "✗",
        }
    }
}

/// One finding.
#[derive(Serialize, Debug, Clone)]
pub struct Check {
    pub section: &'static str,
    pub level: Level,
    pub title: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub detail: Vec<String>,
    /// What to do: commands to run or config lines to add.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fix: Vec<String>,
}

#[derive(Serialize, Debug, Default)]
pub struct Report {
    pub ok: bool,
    pub checks: Vec<Check>,
}

impl Report {
    pub fn add(&mut self, section: &'static str, level: Level, title: impl Into<String>) -> &mut Check {
        self.checks.push(Check { section, level, title: title.into(), detail: Vec::new(), fix: Vec::new() });
        self.checks.last_mut().expect("just pushed")
    }

    fn render(&self) -> String {
        let mut out = String::new();
        let mut section = "";
        for c in &self.checks {
            if c.section != section {
                section = c.section;
                let _ = writeln!(out, "\n{section}");
            }
            let _ = writeln!(out, "  {} {}", c.level.mark(), c.title);
            for d in &c.detail {
                let _ = writeln!(out, "      {d}");
            }
            if !c.fix.is_empty() {
                let _ = writeln!(out, "      fix:");
                for f in &c.fix {
                    let _ = writeln!(out, "        {f}");
                }
            }
        }
        let fails = self.checks.iter().filter(|c| c.level == Level::Fail).count();
        let warns = self.checks.iter().filter(|c| c.level == Level::Warn).count();
        let _ = match fails {
            0 => writeln!(out, "\nNo problems that keep jobs from going to helpers ({warns} warnings)."),
            n => writeln!(out, "\n{n} problems keep jobs from going to helpers ({warns} warnings); fixes are above."),
        };
        out
    }
}

impl Check {
    pub fn detail(&mut self, line: impl Into<String>) -> &mut Check {
        self.detail.push(line.into());
        self
    }

    pub fn fix(&mut self, line: impl Into<String>) -> &mut Check {
        self.fix.push(line.into());
        self
    }
}

pub struct Opts {
    pub json: bool,
    pub no_start: bool,
    pub jobs: usize,
    pub command: Vec<String>,
}

fn parse_args(args: &[OsString]) -> Result<Option<Opts>, String> {
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let mut opts = Opts { json: false, no_start: false, jobs: 3, command: Vec::new() };
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => opts.json = true,
            "--no-start" => opts.no_start = true,
            "--jobs" => {
                let v = it.next().ok_or("--jobs needs a value")?;
                opts.jobs = v.parse().ok().filter(|n| *n > 0).ok_or(format!("--jobs: bad number {v:?}"))?;
            }
            "-h" | "--help" => return Ok(None),
            "--" => {
                opts.command = it.collect();
                break;
            }
            other => return Err(format!("unknown option {other:?}\n{USAGE}")),
        }
    }
    Ok(Some(opts))
}

pub fn main(args: &[OsString]) -> i32 {
    let opts = match parse_args(args) {
        Ok(Some(o)) => o,
        Ok(None) => {
            println!("{USAGE}");
            return 0;
        }
        Err(e) => {
            eprintln!("corefarm doctor: {e}");
            return 2;
        }
    };
    let report = run(&opts);
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
    } else {
        print!("{}", report.render());
    }
    i32::from(!report.ok)
}

/// `corefarmd`'s status, for `corefarm init`.
pub fn status(sock: corefarm_proto::ipc::LocalStream) -> Result<corefarm_proto::status::DaemonStatus, String> {
    let cwd = std::env::current_dir().unwrap_or_default().display().to_string();
    checks::query(sock, &cwd, Vec::new())
}

/// All checks, and the command analysis when a command is given.
pub fn run(opts: &Opts) -> Report {
    let mut r = Report::default();
    let env = checks::environment(&mut r, opts.no_start);
    if !opts.command.is_empty() {
        trace::command(&mut r, &env, opts);
    }
    r.ok = !r.checks.iter().any(|c| c.level == Level::Fail);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options() {
        let a = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        let o = parse_args(&a(&["--json", "--jobs", "5", "--", "make", "-j8"])).unwrap().unwrap();
        assert!(o.json && !o.no_start);
        assert_eq!(o.jobs, 5);
        assert_eq!(o.command, ["make", "-j8"]);
        assert!(parse_args(&a(&["--jobs", "0"])).is_err());
        assert!(parse_args(&a(&["--bogus"])).is_err());
        assert!(parse_args(&a(&["-h"])).unwrap().is_none());
    }

    #[test]
    fn rendering() {
        let mut r = Report::default();
        r.add("corefarmd", Level::Fail, "not running").detail("why").fix("corefarmd &");
        r.add("cache", Level::Warn, "off");
        let text = r.render();
        assert!(text.contains("corefarmd\n  ✗ not running\n      why\n      fix:\n        corefarmd &\n"), "{text}");
        assert!(text.contains("1 problems keep jobs from going to helpers (1 warnings)"), "{text}");
    }
}
