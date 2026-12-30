//! Which programs may run on helpers, and which are left alone.
//!
//! `remote_tests` has whole commands: such a program and its first arguments.
//!
//! An entry of `remote_tools`, `exclude`, `COREFARM_EXEC` or `--intercept` is a
//! file name (`clang-tidy`) or, with a `/`, a path (`/usr/bin/clang-tidy`). `*`
//! stands for any text. Paths are compared as the program is called: symlinks
//! aren't followed.
//!
//! The interception shim only compares file names. The paths are checked here.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use corefarm_proto::config::Config;
use corefarm_proto::{compiler_basename, is_compiler_name};

use crate::run::ALL_COMPILERS;

/// A program as it is called.
struct Program<'a> {
    name: &'a str,
    /// Absolute, without `.` and `..`. `None` if it isn't found.
    path: Option<String>,
}

impl<'a> Program<'a> {
    fn new(program: &'a str) -> Self {
        let path = crate::resolve_program(program).map(|p| normalize(&p).display().to_string());
        Program { name: compiler_basename(program), path }
    }

    fn is(&self, entry: &str) -> bool {
        if entry == ALL_COMPILERS {
            is_compiler_name(self.name)
        } else if entry.contains('/') {
            self.path.as_ref().is_some_and(|p| glob(entry, p))
        } else {
            glob(entry, self.name)
        }
    }

    /// Whether `entry` is a path to another program with the same name.
    fn is_namesake(&self, entry: &str) -> bool {
        entry.contains('/') && compiler_basename(entry) == self.name && !self.is(entry)
    }
}

/// Resolves `.` and `..` without looking at the file system.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// Whether `text` matches `pattern`, where `*` is any text, also with `/`.
fn glob(pattern: &str, text: &str) -> bool {
    let Some((start, rest)) = pattern.split_once('*') else { return pattern == text };
    let Some(mut text) = text.strip_prefix(start) else { return false };
    let mut parts: Vec<&str> = rest.split('*').collect();
    let end = parts.pop().unwrap_or_default();
    for part in parts {
        match text.find(part) {
            Some(i) => text = &text[i + part.len()..],
            None => return false,
        }
    }
    text.ends_with(end)
}

fn split(list: &str) -> impl Iterator<Item = String> {
    list.split([':', ',']).filter(|s| !s.is_empty()).map(String::from)
}

/// Programs the user allowed to run on helpers besides compilers:
/// `COREFARM_EXEC` (set by `corefarm run --exec` and `corefarm tasks`) plus
/// `[daemon] remote_tools`.
fn remote_tools(config: Config) -> Vec<String> {
    let mut list: Vec<String> = split(&std::env::var("COREFARM_EXEC").unwrap_or_default()).collect();
    list.extend(config.daemon.remote_tools);
    list
}

pub fn is_remote_tool(program: &str) -> bool {
    let p = Program::new(program);
    remote_tools(Config::load()).iter().any(|e| p.is(e))
}

/// Whether the command is one of `[daemon] remote_tests`.
pub fn is_remote_test(program: &str, args: &[String]) -> bool {
    matches_test(&Program::new(program), args, &Config::load().daemon.remote_tests)
}

fn matches_test(p: &Program, args: &[String], tests: &[Vec<String>]) -> bool {
    tests.iter().filter_map(|t| t.split_first()).any(|(program, first)| args.starts_with(first) && p.is(program))
}

/// The programs of `remote_tests`, for the interception shim.
pub fn test_programs(tests: &[Vec<String>]) -> impl Iterator<Item = &String> {
    tests.iter().filter_map(|t| t.first())
}

/// What the user listed.
#[derive(Default)]
struct Lists {
    exclude: Vec<String>,
    tools: Vec<String>,
    tests: Vec<Vec<String>>,
}

impl Lists {
    /// Whether a command is none of corefarm's business: its program is
    /// excluded, only has the name of a listed one, or is there for its tests
    /// and this isn't one.
    fn leave_alone(&self, program: &str, args: &[String]) -> bool {
        let p = Program::new(program);
        if self.exclude.iter().any(|e| p.is(e)) {
            return true;
        }
        if self.tools.iter().any(|e| p.is(e)) || matches_test(&p, args, &self.tests) {
            return false;
        }
        self.tools.iter().any(|e| p.is_namesake(e)) || test_programs(&self.tests).any(|e| p.is(e) || p.is_namesake(e))
    }
}

/// Becomes the program if corefarm leaves it alone. The programs it starts are
/// intercepted as usual. So a script can stay here while the tool it calls goes
/// to a helper.
pub fn leave_alone(argv: &[OsString]) {
    let Some(program) = argv.first().and_then(|a| a.to_str()) else { return };
    let args: Vec<String> = argv[1..].iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let mut config = Config::load();
    let exclude = std::mem::take(&mut config.daemon.exclude);
    let tests = std::mem::take(&mut config.daemon.remote_tests);
    let mut tools = remote_tools(config);
    let intercepted = std::env::var("COREFARM_INTERCEPT").unwrap_or_else(|_| ALL_COMPILERS.into());
    // `corefarm run` adds the programs of the tests to it.
    tools.extend(split(&intercepted).filter(|e| !test_programs(&tests).any(|t| t == e)));
    if (Lists { exclude, tools, tests }).leave_alone(program, &args) {
        if crate::verbose() {
            eprintln!("corefarm: {program} is not for corefarm; running it as it is");
        }
        become_program(program, argv);
    }
}

/// Returns only if the program can't be started.
#[cfg(unix)]
fn become_program(program: &str, argv: &[OsString]) {
    use std::ffi::CString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let Some(path) = crate::resolve_program(program) else { return };
    let env = std::env::vars_os().map(|(mut k, v)| {
        k.push("=");
        k.push(v);
        k
    });
    let strings = |it: &mut dyn Iterator<Item = OsString>| {
        it.map(|s| CString::new(s.into_vec())).collect::<Result<Vec<_>, _>>().unwrap_or_default()
    };
    let (env, args) = (strings(&mut { env }), strings(&mut argv.iter().cloned()));
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else { return };
    if args.is_empty() {
        return;
    }
    let pointers = |v: &[CString]| v.iter().map(|s| s.as_ptr()).chain([std::ptr::null()]).collect::<Vec<_>>();
    let (env, args) = (pointers(&env), pointers(&args));
    // For a script without `#!`, like `execvp`.
    let mut sh = vec![c"sh".as_ptr(), path.as_ptr()];
    sh.extend(&args[1..]);
    let nested = std::env::var_os(crate::NESTED_ENV);
    // SAFETY: still single-threaded. Both lists end with a null pointer, and their
    // strings live until the end of this function.
    unsafe {
        // The shim is loaded here as well and must not intercept this call. The
        // program doesn't get the variable.
        std::env::set_var(crate::NESTED_ENV, "1");
        // Rust programs ignore SIGPIPE, others expect the default.
        let old = libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        libc::execve(path.as_ptr(), args.as_ptr(), env.as_ptr());
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOEXEC) {
            libc::execve(c"/bin/sh".as_ptr(), sh.as_ptr(), env.as_ptr());
        }
        libc::signal(libc::SIGPIPE, old);
        match nested {
            Some(v) => std::env::set_var(crate::NESTED_ENV, v),
            None => std::env::remove_var(crate::NESTED_ENV),
        }
    }
}

#[cfg(not(unix))]
fn become_program(_: &str, argv: &[OsString]) {
    std::process::exit(crate::run_local(argv));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        for (pattern, text) in [
            ("clang-tidy", "clang-tidy"),
            ("*/bin/clang-tidy", "/a/scripts/bin/clang-tidy"),
            ("/a/*/c*", "/a/b/x/cc"),
            ("*", ""),
            ("a*b*b", "abb"),
        ] {
            assert!(glob(pattern, text), "{pattern} {text}");
        }
        for (pattern, text) in
            [("clang", "clang-tidy"), ("*/bin/x", "/bin/xy"), ("a*b*b", "ab"), ("ab*b", "ab"), ("", "a")]
        {
            assert!(!glob(pattern, text), "{pattern} {text}");
        }
    }

    #[test]
    fn paths_without_dots() {
        assert_eq!(normalize(Path::new("/a/./b/../c")), Path::new("/a/c"));
    }

    #[cfg(unix)]
    #[test]
    fn names_and_paths() {
        let v = |a: &[&str]| a.iter().map(ToString::to_string).collect::<Vec<_>>();
        let alone = |program: &str, exclude: &[&str], listed: &[&str]| {
            Lists { exclude: v(exclude), tools: v(listed), tests: Vec::new() }.leave_alone(program, &[])
        };
        assert!(!alone("/bin/sh", &[], &["sh"]));
        assert!(!alone("/bin/sh", &[], &["/bin/sh"]));
        assert!(!alone("/bin/../bin/sh", &[], &["/bin/sh"]));
        assert!(alone("/bin/sh", &[], &["/opt/bin/sh"]), "another sh is listed");
        assert!(!alone("/bin/sh", &[], &["/opt/bin/sh", "sh"]));
        assert!(!alone("/bin/sh", &[], &["/opt/bin/ls"]), "nothing says so");
        // `exclude` wins.
        assert!(alone("/bin/sh", &["/bin/*"], &["/bin/sh"]));
        assert!(alone("/bin/sh", &["sh"], &["sh"]));
        assert!(!alone("/bin/sh", &["/opt/*"], &["sh"]));
        assert!(alone("gcc", &["gcc"], &["@compilers"]));
        assert!(!alone("gcc", &[], &["/opt/bin/gcc", "@compilers"]));
    }

    #[cfg(unix)]
    #[test]
    fn tests_by_their_arguments() {
        let v = |a: &[&str]| a.iter().map(ToString::to_string).collect::<Vec<_>>();
        let tests = vec![v(&["sh", "-m", "pytest"]), v(&["*/my tools/run"])];
        let is_test = |program: &str, args: &[&str]| matches_test(&Program::new(program), &v(args), &tests);
        assert!(is_test("/bin/sh", &["-m", "pytest", "-v"]));
        assert!(is_test("sh", &["-m", "pytest"]));
        for args in [&["-m"][..], &["-m", "pip"], &["-v", "-m", "pytest"], &["-m pytest"], &[]] {
            assert!(!is_test("/bin/sh", args), "{args:?}");
        }
        let lists =
            |exclude: &[&str], tools: &[&str]| Lists { exclude: v(exclude), tools: v(tools), tests: tests.clone() };
        assert!(!lists(&[], &[]).leave_alone("sh", &v(&["-m", "pytest"])));
        assert!(lists(&[], &[]).leave_alone("sh", &v(&["build.sh"])), "not a test");
        assert!(!lists(&[], &["sh"]).leave_alone("sh", &v(&["build.sh"])), "also a tool");
        assert!(lists(&["sh"], &[]).leave_alone("sh", &v(&["-m", "pytest"])));
        assert!(!lists(&[], &[]).leave_alone("ls", &[]));
    }
}
