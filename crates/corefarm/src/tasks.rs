//! `corefarm tasks`: runs the commands of a task file, in dependency order
//! and in parallel, each routed through corefarmd.
//!
//! ```toml
//! env = { LC_ALL = "C" }          # for every task (optional)
//!
//! [[task]]
//! id = "gen"
//! command = ["python3", "gen.py", "-o", "gen/"]
//! remote = false                  # needs this machine; default: may run on a helper
//!
//! [[task]]
//! id = "shader-a"
//! command = ["glslc", "a.frag", "-o", "gen/a.spv"]
//! cwd = "shaders"                 # relative to the task file
//! after = ["gen"]
//! ```
//!
//! A task that may run remotely is started through the `corefarm` wrapper
//! with its program allowed for exec mode, exactly like a tool intercepted
//! by `corefarm run --exec`: corefarmd gives it a local slot or a helper
//! with a sandbox, and anything that can't run remotely runs here.
//!
//! PATENT BOUNDARY (US 11,687,362 B2 / EP 4327213 A1): If result caching is
//! ever added for generic tasks, cache keys and cached outputs must come only
//! from explicitly declared inputs/outputs in the task file — never from
//! observing OS calls, FUSE reads, or overlayfs writes during execution.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

pub const USAGE: &str = "\
usage: corefarm tasks FILE [-j N] [--keep-going]

Runs the commands described in the TOML task FILE through corefarmd: tasks
whose dependencies (after = [...]) are done run in parallel, on helpers when
allowed (remote = true, the default), locally otherwise.

  -j, --jobs N        tasks running at the same time (default: number of CPUs)
  -k, --keep-going    after a failure, still run the tasks that don't depend on it

Exit status: 0 when every task succeeded, 1 when a task failed or didn't run,
2 for an invalid task file.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileDef {
    #[serde(default)]
    env: BTreeMap<String, String>,
    cwd: Option<PathBuf>,
    remote: Option<bool>,
    #[serde(default)]
    task: Vec<TaskDef>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskDef {
    id: String,
    command: Vec<String>,
    cwd: Option<PathBuf>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    after: Vec<String>,
    remote: Option<bool>,
}

/// A task ready to run.
#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub id: String,
    pub command: Vec<String>,
    pub cwd: PathBuf,
    /// Set on top of the inherited environment.
    pub env: Vec<(String, String)>,
    /// Indexes of the tasks that must succeed first.
    pub after: Vec<usize>,
    /// May run on a helper.
    pub remote: bool,
}

/// Parses a task file. Relative directories are relative to `base`, the
/// directory of the task file.
pub fn parse(text: &str, base: &Path) -> Result<Vec<Task>> {
    let def: FileDef = toml::from_str(text)?;
    if def.task.is_empty() {
        bail!("no [[task]] entries");
    }
    let mut index = HashMap::new();
    for (i, t) in def.task.iter().enumerate() {
        if t.id.is_empty() {
            bail!("task {} has an empty id", i + 1);
        }
        if t.command.is_empty() {
            bail!("task {:?} has an empty command", t.id);
        }
        if index.insert(t.id.as_str(), i).is_some() {
            bail!("duplicate task id {:?}", t.id);
        }
    }
    let file_cwd = def.cwd.as_ref().map_or_else(|| base.to_path_buf(), |c| base.join(c));
    let tasks = def
        .task
        .iter()
        .map(|t| {
            let mut after = Vec::new();
            for a in &t.after {
                let i =
                    *index.get(a.as_str()).with_context(|| format!("task {:?}: unknown task {a:?} in after", t.id))?;
                if !after.contains(&i) {
                    after.push(i);
                }
            }
            let mut env = def.env.clone();
            env.extend(t.env.clone());
            Ok(Task {
                id: t.id.clone(),
                command: t.command.clone(),
                cwd: t.cwd.as_ref().map_or_else(|| file_cwd.clone(), |c| file_cwd.join(c)),
                env: env.into_iter().collect(),
                after,
                remote: t.remote.or(def.remote).unwrap_or(true),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some(cycle) = find_cycle(&tasks) {
        let ids: Vec<&str> = cycle.iter().map(|&i| tasks[i].id.as_str()).collect();
        bail!("dependency cycle: {}", ids.join(" -> "));
    }
    Ok(tasks)
}

#[derive(Clone, Copy, PartialEq)]
enum Mark {
    New,
    Active,
    Done,
}

/// A cycle in the `after` graph, as task indexes with the first repeated at the end.
fn find_cycle(tasks: &[Task]) -> Option<Vec<usize>> {
    let mut marks = vec![Mark::New; tasks.len()];
    let mut path = Vec::new();
    (0..tasks.len()).find_map(|i| visit(tasks, i, &mut marks, &mut path))
}

fn visit(tasks: &[Task], i: usize, marks: &mut [Mark], path: &mut Vec<usize>) -> Option<Vec<usize>> {
    match marks[i] {
        Mark::Done => return None,
        Mark::Active => {
            let start = path.iter().position(|&p| p == i).expect("active tasks are on the path");
            let mut cycle = path[start..].to_vec();
            cycle.push(i);
            return Some(cycle);
        }
        Mark::New => {}
    }
    marks[i] = Mark::Active;
    path.push(i);
    if let Some(c) = tasks[i].after.iter().find_map(|&d| visit(tasks, d, marks, path)) {
        return Some(c);
    }
    path.pop();
    marks[i] = Mark::Done;
    None
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    Waiting,
    Ready,
    Running,
    Succeeded,
    Failed,
    /// Not run: a dependency failed, or the run stopped after a failure.
    Skipped,
}

/// Which task may start next. Among ready tasks, the one listed first in
/// the file wins, which keeps runs predictable.
pub struct Schedule {
    state: Vec<State>,
    /// Unfinished dependencies per task.
    missing: Vec<usize>,
    dependents: Vec<Vec<usize>>,
    ready: BTreeSet<usize>,
}

impl Schedule {
    pub fn new(tasks: &[Task]) -> Schedule {
        let mut dependents = vec![Vec::new(); tasks.len()];
        for (i, t) in tasks.iter().enumerate() {
            for &d in &t.after {
                dependents[d].push(i);
            }
        }
        let missing: Vec<usize> = tasks.iter().map(|t| t.after.len()).collect();
        let ready: BTreeSet<usize> = (0..tasks.len()).filter(|&i| missing[i] == 0).collect();
        let state = (0..tasks.len()).map(|i| if ready.contains(&i) { State::Ready } else { State::Waiting }).collect();
        Schedule { state, missing, dependents, ready }
    }

    /// Takes the next ready task, marking it running.
    pub fn next(&mut self) -> Option<usize> {
        let i = self.ready.pop_first()?;
        self.state[i] = State::Running;
        Some(i)
    }

    pub fn finish(&mut self, i: usize, ok: bool) {
        if !ok {
            self.state[i] = State::Failed;
            self.skip_dependents(i);
            return;
        }
        self.state[i] = State::Succeeded;
        for &d in &self.dependents[i] {
            self.missing[d] -= 1;
            if self.missing[d] == 0 && self.state[d] == State::Waiting {
                self.state[d] = State::Ready;
                self.ready.insert(d);
            }
        }
    }

    fn skip_dependents(&mut self, failed: usize) {
        let mut stack = vec![failed];
        while let Some(i) = stack.pop() {
            for &d in &self.dependents[i] {
                if matches!(self.state[d], State::Waiting | State::Ready) {
                    self.state[d] = State::Skipped;
                    self.ready.remove(&d);
                    stack.push(d);
                }
            }
        }
    }

    /// Starts nothing more: everything not yet running is skipped.
    pub fn stop(&mut self) {
        for s in &mut self.state {
            if matches!(s, State::Waiting | State::Ready) {
                *s = State::Skipped;
            }
        }
        self.ready.clear();
    }

    pub fn state(&self, i: usize) -> State {
        self.state[i]
    }
}

struct Options {
    file: PathBuf,
    jobs: usize,
    keep_going: bool,
}

fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let args: Vec<String> =
        args.iter().map(|a| a.to_str().map(String::from)).collect::<Option<_>>().context("non-UTF-8 argument")?;
    let mut file = None;
    let mut jobs = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let mut keep_going = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return Ok(None),
            "-k" | "--keep-going" => keep_going = true,
            "-j" | "--jobs" => jobs = it.next().context("-j needs a value")?.parse().context("-j")?,
            j if j.starts_with("-j") => jobs = j[2..].parse().context("-j")?,
            o if o.starts_with('-') => bail!("unknown option {o}\n{USAGE}"),
            f if file.is_none() => file = Some(PathBuf::from(f)),
            extra => bail!("unexpected argument {extra}\n{USAGE}"),
        }
    }
    if jobs == 0 {
        bail!("-j must be at least 1");
    }
    Ok(Some(Options { file: file.context("no task file given")?, jobs, keep_going }))
}

pub fn main(args: &[OsString]) -> i32 {
    let opts = match parse_args(args) {
        Ok(Some(o)) => o,
        Ok(None) => {
            println!("{USAGE}");
            return 0;
        }
        Err(e) => {
            eprintln!("corefarm tasks: {e:#}");
            return 2;
        }
    };
    let tasks = match load(&opts.file) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("corefarm tasks: {}: {e:#}", opts.file.display());
            return 2;
        }
    };
    if std::env::var_os(corefarm_proto::status::BUILD_ENV).is_none() {
        let argv: Vec<String> = ["corefarm tasks".to_owned()]
            .into_iter()
            .chain(args.iter().map(|a| a.to_string_lossy().into_owned()))
            .collect();
        // SAFETY: no threads yet. The task commands inherit it.
        unsafe { std::env::set_var(corefarm_proto::status::BUILD_ENV, crate::autostart::build_tag(&argv)) };
    }
    run_all(&tasks, &opts)
}

fn load(file: &Path) -> Result<Vec<Task>> {
    let text = std::fs::read_to_string(file).context("read")?;
    let file = std::path::absolute(file)?;
    parse(&text, file.parent().unwrap_or(Path::new("/")))
}

/// How a task ended.
struct Outcome {
    /// Exit code, or why the task couldn't start.
    result: Result<i32, String>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    elapsed: Duration,
}

impl Outcome {
    fn ok(&self) -> bool {
        self.result == Ok(0)
    }
}

fn run_all(tasks: &[Task], opts: &Options) -> i32 {
    let start = Instant::now();
    let stub = std::env::current_exe().ok();
    let mut sched = Schedule::new(tasks);
    let (tx, rx) = mpsc::channel::<(usize, Outcome)>();
    let (mut running, mut finished) = (0, 0);
    loop {
        while running < opts.jobs {
            let Some(i) = sched.next() else { break };
            let (task, stub, tx) = (tasks[i].clone(), stub.clone(), tx.clone());
            std::thread::spawn(move || {
                let _ = tx.send((i, run_task(&task, stub.as_deref())));
            });
            running += 1;
        }
        if running == 0 {
            break;
        }
        let (i, out) = rx.recv().expect("task threads hold a sender");
        running -= 1;
        finished += 1;
        report(&tasks[i], &out, finished, tasks.len());
        sched.finish(i, out.ok());
        if !out.ok() && !opts.keep_going {
            sched.stop();
        }
    }
    summary(tasks, &sched, start.elapsed())
}

fn summary(tasks: &[Task], sched: &Schedule, elapsed: Duration) -> i32 {
    let count = |s: State| (0..tasks.len()).filter(|&i| sched.state(i) == s).count();
    let skipped: Vec<&str> =
        (0..tasks.len()).filter(|&i| sched.state(i) == State::Skipped).map(|i| tasks[i].id.as_str()).collect();
    if !skipped.is_empty() {
        println!("not run: {}", skipped.join(", "));
    }
    let (ok, failed) = (count(State::Succeeded), count(State::Failed));
    println!(
        "corefarm tasks: {ok} succeeded, {failed} failed, {} not run ({:.1}s)",
        skipped.len(),
        elapsed.as_secs_f64()
    );
    i32::from(ok != tasks.len())
}

/// A status line, then the task's output, written in one go so parallel
/// tasks don't interleave.
fn report(task: &Task, out: &Outcome, n: usize, total: usize) {
    let secs = out.elapsed.as_secs_f64();
    let line = match &out.result {
        Ok(0) => format!("[{n}/{total}] ok      {} ({secs:.1}s)", task.id),
        Ok(code) => format!("[{n}/{total}] FAILED  {} (exit {code}, {secs:.1}s)", task.id),
        Err(why) => format!("[{n}/{total}] FAILED  {} ({why})", task.id),
    };
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.write_all(&out.stdout);
    let _ = stdout.flush();
    let _ = std::io::stderr().write_all(&out.stderr);
}

/// The program as a path the wrapper and `Command` agree on: relative paths
/// are taken relative to the task's directory, plain names searched in PATH.
fn resolve(program: &str, cwd: &Path) -> Option<PathBuf> {
    if program.contains('/') || program.contains('\\') {
        let p = Path::new(program);
        return Some(if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) });
    }
    crate::resolve_program(program)
}

/// The command line that runs a task: through the `corefarm` wrapper when
/// it may run remotely, directly otherwise.
fn command(task: &Task, stub: Option<&Path>) -> Result<Command, String> {
    let program = &task.command[0];
    let path = resolve(program, &task.cwd).ok_or_else(|| format!("{program} not found in PATH"))?;
    let mut cmd = match stub.filter(|_| task.remote) {
        Some(stub) => {
            let mut c = Command::new(stub);
            c.arg(&path);
            // Allow exec mode for this program, like `corefarm run --exec`.
            let name = corefarm_proto::compiler_basename(program).to_owned();
            let inherited = task
                .env
                .iter()
                .find(|(k, _)| k == "COREFARM_EXEC")
                .map(|(_, v)| v.clone())
                .or_else(|| std::env::var("COREFARM_EXEC").ok())
                .unwrap_or_default();
            c.env("COREFARM_EXEC", format!("{inherited}:{name}"));
            c.env("COREFARM_LABEL", &task.id);
            c
        }
        None => Command::new(&path),
    };
    cmd.args(&task.command[1..]).current_dir(&task.cwd).stdin(Stdio::null());
    cmd.envs(task.env.iter().filter(|(k, _)| k != "COREFARM_EXEC").map(|(k, v)| (k, v)));
    Ok(cmd)
}

fn run_task(task: &Task, stub: Option<&Path>) -> Outcome {
    let start = Instant::now();
    let failed =
        |why: String| Outcome { result: Err(why), stdout: Vec::new(), stderr: Vec::new(), elapsed: start.elapsed() };
    let mut cmd = match command(task, stub) {
        Ok(c) => c,
        Err(why) => return failed(why),
    };
    match cmd.output() {
        Ok(out) => Outcome {
            result: Ok(corefarm_proto::exit_code(out.status)),
            stdout: out.stdout,
            stderr: out.stderr,
            elapsed: start.elapsed(),
        },
        Err(e) => failed(format!("cannot run {}: {e}", task.command[0])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tasks(text: &str) -> Result<Vec<Task>> {
        parse(text, Path::new("/base"))
    }

    #[test]
    fn parses_tasks() {
        let t = tasks(
            r#"
            env = { A = "1", B = "file" }
            [[task]]
            id = "gen"
            command = ["gen", "--all"]
            remote = false
            [[task]]
            id = "shader"
            command = ["glslc", "a.frag"]
            cwd = "shaders"
            env = { B = "task" }
            after = ["gen", "gen"]
            "#,
        )
        .unwrap();
        assert_eq!(t.len(), 2);
        assert!(!t[0].remote);
        assert!(t[1].remote, "remote by default");
        assert_eq!(t[0].cwd, Path::new("/base"));
        assert_eq!(t[1].cwd, Path::new("/base/shaders"));
        assert_eq!(t[1].after, [0], "duplicates collapse");
        assert_eq!(t[1].env, [("A".into(), "1".into()), ("B".into(), "task".into())]);
        assert_eq!(t[0].env[1], ("B".into(), "file".into()));
    }

    #[test]
    fn file_level_defaults() {
        let t = tasks("cwd = \"/abs\"\nremote = false\n[[task]]\nid = \"a\"\ncommand = [\"x\"]\n").unwrap();
        assert_eq!(t[0].cwd, Path::new("/abs"));
        assert!(!t[0].remote);
    }

    #[test]
    fn rejects_bad_files() {
        let one = |extra: &str| format!("[[task]]\nid = \"a\"\ncommand = [\"x\"]\n{extra}");
        assert!(tasks("").is_err(), "no tasks");
        assert!(tasks(&one("after = [\"nope\"]")).unwrap_err().to_string().contains("unknown task"));
        assert!(tasks(&one("bogus = 1")).is_err(), "typos are errors");
        assert!(tasks("[[task]]\nid = \"a\"\ncommand = []\n").is_err());
        assert!(tasks("[[task]]\nid = \"\"\ncommand = [\"x\"]\n").is_err());
        let dup = format!("{}{}", one(""), one(""));
        assert!(tasks(&dup).unwrap_err().to_string().contains("duplicate"));
    }

    fn chain(edges: &[(&str, &[&str])]) -> String {
        edges
            .iter()
            .map(|(id, after)| {
                let after: Vec<String> = after.iter().map(|a| format!("{a:?}")).collect();
                format!("[[task]]\nid = {id:?}\ncommand = [\"true\"]\nafter = [{}]\n", after.join(", "))
            })
            .collect()
    }

    #[test]
    fn detects_cycles() {
        let err = tasks(&chain(&[("a", &["c"]), ("b", &["a"]), ("c", &["b"])])).unwrap_err().to_string();
        assert!(err.starts_with("dependency cycle: "), "{err}");
        assert!(err.contains("a -> c -> b -> a"), "{err}");
        assert!(tasks(&chain(&[("a", &["a"])])).unwrap_err().to_string().contains("a -> a"));
        // A diamond is not a cycle.
        assert!(tasks(&chain(&[("a", &[]), ("b", &["a"]), ("c", &["a"]), ("d", &["b", "c"])])).is_ok());
    }

    fn drain(s: &mut Schedule) -> Vec<usize> {
        let mut order = Vec::new();
        while let Some(i) = s.next() {
            order.push(i);
            s.finish(i, true);
        }
        order
    }

    #[test]
    fn schedules_in_dependency_then_file_order() {
        let t = tasks(&chain(&[("d", &["b", "c"]), ("b", &["a"]), ("c", &[]), ("a", &[])])).unwrap();
        let mut s = Schedule::new(&t);
        assert_eq!(drain(&mut s), [2, 3, 1, 0]);
        assert!((0..4).all(|i| s.state(i) == State::Succeeded));

        // Running tasks block their dependents until they finish.
        let mut s = Schedule::new(&t);
        assert_eq!((s.next(), s.next(), s.next()), (Some(2), Some(3), None));
        s.finish(3, true);
        assert_eq!(s.next(), Some(1));
        s.finish(1, true);
        assert_eq!(s.next(), None, "d still waits for c");
        s.finish(2, true);
        assert_eq!(s.next(), Some(0));
    }

    #[test]
    fn failures_skip_dependents_only() {
        let t = tasks(&chain(&[("a", &[]), ("b", &["a"]), ("c", &["b"]), ("x", &[])])).unwrap();
        let mut s = Schedule::new(&t);
        assert_eq!(s.next(), Some(0));
        s.finish(0, false);
        assert_eq!((s.state(1), s.state(2)), (State::Skipped, State::Skipped));
        assert_eq!(drain(&mut s), [3], "independent work goes on (--keep-going)");

        let mut s = Schedule::new(&t);
        assert_eq!(s.next(), Some(0));
        s.stop();
        assert_eq!(s.state(3), State::Skipped);
        assert_eq!(s.next(), None);
        s.finish(0, true);
        assert_eq!(s.next(), None, "nothing starts after a stop");
    }

    #[test]
    fn arguments() {
        let a = |v: &[&str]| parse_args(&v.iter().map(OsString::from).collect::<Vec<_>>());
        let o = a(&["f.toml", "-j3", "-k"]).unwrap().unwrap();
        assert_eq!((o.jobs, o.keep_going), (3, true));
        assert_eq!(a(&["--jobs", "5", "f"]).unwrap().unwrap().jobs, 5);
        assert!(a(&["-h"]).unwrap().is_none());
        assert!(a(&[]).is_err());
        assert!(a(&["f", "-j0"]).is_err());
        assert!(a(&["f", "g"]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn runs_local_tasks() {
        let task = Task {
            id: "t".into(),
            command: vec!["sh".into(), "-c".into(), "echo $X; exit 3".into()],
            cwd: std::env::temp_dir(),
            env: vec![("X".into(), "hi".into())],
            after: Vec::new(),
            remote: false,
        };
        let out = run_task(&task, None);
        assert_eq!(out.result, Ok(3));
        assert_eq!(out.stdout, b"hi\n");
        let missing = Task { command: vec!["no-such-program-xyz".into()], ..task };
        assert!(run_task(&missing, None).result.unwrap_err().contains("not found"));
    }
}
