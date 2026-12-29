//! Jobs that needed an unexported path: a message that says how to fix it,
//! and memory, so later jobs that would fail the same way run locally right
//! away instead of making a round trip to a helper first.
//!
//! - A denied path in the compiler's own installation (or the compiler
//!   itself) is remembered per compiler: every job with it would fail.
//! - Any other denied path is remembered by its directory: later jobs whose
//!   arguments name an unexported path in it (`-I<dir>`) run locally.
//!
//! An entry stops applying as soon as the path is exported for the job
//! (`COREFARM_EXPORT`, `corefarm run --export`); a daemon restart forgets all.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::exports::{Access, Exports};
use crate::workspace::ROOT_MARKER;

/// Entries kept at most.
const MAX: usize = 1000;

#[derive(Default)]
pub struct Denials {
    /// (compiler as called, denied path, message)
    compilers: Mutex<Vec<(String, PathBuf, String)>>,
    /// (directory, denied path, message)
    dirs: Mutex<Vec<(PathBuf, PathBuf, String)>>,
}

impl Denials {
    /// Remembers why a job with `argv` failed. `toolchain` is what was
    /// exported for its compiler (empty when it isn't one).
    pub fn remember(&self, argv: &[String], denied: &Path, toolchain_dir: Option<&Path>, message: &str) {
        let program = argv.first().map(String::as_str).unwrap_or_default();
        let in_toolchain = denied == Path::new(program) || toolchain_dir.is_some_and(|t| denied.starts_with(t));
        if in_toolchain {
            push(&self.compilers, (program.to_owned(), denied.to_path_buf(), message.to_owned()));
        } else if let Some(dir) = denied.parent() {
            push(&self.dirs, (dir.to_path_buf(), denied.to_path_buf(), message.to_owned()));
        }
    }

    /// The message of a remembered denial that applies to this job, if any.
    pub fn check(&self, argv: &[String], exports: &Exports) -> Option<String> {
        let still_denied = |p: &Path| exports.classify(p) != Access::Allowed;
        let program = argv.first()?;
        let compilers = self.compilers.lock().unwrap();
        if let Some((_, _, m)) = compilers.iter().find(|(c, p, _)| c == program && still_denied(p)) {
            return Some(m.clone());
        }
        drop(compilers);
        let paths: Vec<&Path> = argv.iter().skip(1).filter_map(|a| arg_path(a)).filter(|p| still_denied(p)).collect();
        let dirs = self.dirs.lock().unwrap();
        dirs.iter()
            .find(|(d, p, _)| still_denied(p) && paths.iter().any(|a| a.starts_with(d) || d.starts_with(a)))
            .map(|(_, _, m)| m.clone())
    }
}

fn push<T>(list: &Mutex<Vec<T>>, entry: T) {
    let mut l = list.lock().unwrap();
    if l.len() < MAX {
        l.push(entry);
    }
}

/// The absolute path in an argument (`-I/x/inc`, `--sysroot=/x`), if it
/// names one at least two levels deep.
fn arg_path(a: &str) -> Option<&Path> {
    let p = Path::new(&a[a.find('/')?..]);
    (p.components().count() >= 3).then_some(p)
}

/// What to export for `denied`: `~/<dir>` for paths in the home directory,
/// else the first two levels (`/data/sdk`), or the path's parent when it is
/// shallower.
pub fn suggest_export(denied: &Path, home: Option<&Path>) -> String {
    if let Some(rest) = home.and_then(|h| denied.strip_prefix(h).ok()) {
        if let Some(first) = rest.components().next() {
            return format!("~/{}", first.as_os_str().to_string_lossy());
        }
    }
    let top: PathBuf = denied.components().take(3).collect();
    if top == denied { denied.parent().unwrap_or(denied).display().to_string() } else { top.display().to_string() }
}

/// The config file a user should edit.
fn config_file_hint() -> String {
    match corefarm_proto::config::Config::path() {
        Some(p) => p.display().to_string(),
        None => "~/.config/corefarm/config.toml".into(),
    }
}

/// The nearest common ancestor of `project` and `denied` that could be a
/// workspace root (not `/`, not the home directory or above).
fn common_root(project: &Path, denied: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let common = project.ancestors().find(|a| denied.starts_with(a))?;
    let ok = common.parent().is_some() && home.is_none_or(|h| !h.starts_with(common));
    ok.then(|| common.to_path_buf())
}

/// The message for a job that used `denied`.
pub fn message(denied: &Path, project: &Path, home: Option<&Path>) -> String {
    let dir = suggest_export(denied, home);
    let mut m = format!(
        "job used {}, which is not exported; add `exports = [\"{dir}\"]` to [daemon] in {} and restart \
         corefarmd, or build with `corefarm run --export {dir}`",
        denied.display(),
        config_file_hint()
    );
    if let Some(ws) = common_root(project, denied, home) {
        m.push_str(&format!(
            ". If {} is your workspace, mark it with an empty {ROOT_MARKER} file (project now: {})",
            ws.display(),
            project.display()
        ));
    }
    m
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn suggestions() {
        let home = Some(Path::new("/home/u"));
        assert_eq!(suggest_export(Path::new("/home/u/sdk-1.0/arm/bin/gcc"), home), "~/sdk-1.0");
        assert_eq!(suggest_export(Path::new("/data/sdk/x/inc/a.h"), home), "/data/sdk");
        assert_eq!(suggest_export(Path::new("/data/a.h"), home), "/data");
        let m = message(Path::new("/home/u/sdk-1.0/bin/gcc"), Path::new("/home/u/ws/app"), home);
        assert!(m.contains("job used /home/u/sdk-1.0/bin/gcc, which is not exported"), "{m}");
        assert!(m.contains("`exports = [\"~/sdk-1.0\"]` to [daemon] in "), "{m}");
        assert!(!m.contains(ROOT_MARKER), "{m}");
        let m = message(Path::new("/home/u/ws/os/k.h"), Path::new("/home/u/ws/app"), home);
        assert!(m.contains("If /home/u/ws is your workspace, mark it with an empty .corefarm-root"), "{m}");
    }

    #[test]
    fn remembers_per_compiler_and_dir() {
        let d = Denials::default();
        let none = Exports::new(Vec::<PathBuf>::new());
        let gcc = "/home/u/sdk/bin/arm-gcc";
        d.remember(&v(&[gcc, "-c", "a.c"]), Path::new(gcc), Some(Path::new("/home/u/sdk")), "tc");
        assert_eq!(d.check(&v(&[gcc, "-c", "b.c"]), &none).as_deref(), Some("tc"));
        assert_eq!(d.check(&v(&["/usr/bin/gcc", "-c", "b.c"]), &none), None);
        // Exported for this job: no longer applies.
        let sdk = Exports::new([PathBuf::from("/home/u/sdk")]);
        assert_eq!(d.check(&v(&[gcc, "-c", "b.c"]), &sdk), None);

        d.remember(&v(&["/usr/bin/gcc", "-I/opt2/x/inc", "-c", "a.c"]), Path::new("/opt2/x/inc/a.h"), None, "inc");
        assert_eq!(d.check(&v(&["/usr/bin/gcc", "-I/opt2/x/inc", "-c", "z.c"]), &none).as_deref(), Some("inc"));
        assert_eq!(d.check(&v(&["/usr/bin/gcc", "-I/opt2/y", "-c", "z.c"]), &none), None);
    }

    #[test]
    fn a_denied_file_in_the_home_directory_does_not_block_projects() {
        let d = Denials::default();
        let project = Exports::new([PathBuf::from("/home/u/proj")]);
        d.remember(&v(&["/usr/bin/gcc", "-c", "a.c"]), Path::new("/home/u/.toolrc"), None, "rc");
        assert_eq!(d.check(&v(&["/usr/bin/gcc", "-I/home/u/proj/inc", "-c", "b.c"]), &project), None);
        assert_eq!(d.check(&v(&["/usr/bin/gcc", "-I/home/u/other", "-c", "b.c"]), &project).as_deref(), Some("rc"));
    }
}
