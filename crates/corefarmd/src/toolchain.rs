//! Exporting the compiler an exec job runs, so a cross toolchain unpacked in
//! the home directory works without configuration.
//!
//! For a compiler (by file name, see `is_compiler_name`), the job may read:
//! - the program as called, and every symlink on the way to the real file;
//! - its installation prefix: the nearest ancestor of the real file's
//!   directory holding `bin/` and one of `lib/`, `lib64/`, `libexec/`,
//!   `include/` (`<sdk>/bin/arm-none-eabi-gcc` -> `<sdk>`);
//! - what it reports with `-print-sysroot` and in the `install:` and
//!   `programs:` lines of `-print-search-dirs`.
//!
//! Only directories the user or root owns are exported, and never `/`, the
//! home directory, its ancestors or top-level system directories such as
//! `/etc` or `/home`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use corefarm_proto::{compiler_basename, is_compiler_name};

/// Top-level directories never exported as a whole.
const NEVER: &[&str] =
    &["/etc", "/var", "/tmp", "/dev", "/proc", "/sys", "/run", "/root", "/home", "/mnt", "/media", "/srv", "/boot"];

/// How long a compiler may take to answer `-print-*` queries.
const QUERY_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Toolchains {
    pub enabled: bool,
    pub home: Option<PathBuf>,
    cache: Mutex<HashMap<String, Vec<PathBuf>>>,
}

impl Toolchains {
    pub fn new(enabled: bool, home: Option<PathBuf>) -> Self {
        Toolchains { enabled, home, cache: Mutex::new(HashMap::new()) }
    }

    /// What a job running `program` (absolute path) may read besides the
    /// configured exports. Looked up once per program.
    pub fn exports_for(&self, program: &str) -> Vec<PathBuf> {
        if !self.enabled || !is_compiler_name(compiler_basename(program)) {
            return Vec::new();
        }
        if let Some(found) = self.cache.lock().unwrap().get(program) {
            return found.clone();
        }
        let found = discover(Path::new(program), self.home.as_deref());
        if !found.is_empty() {
            let shown: Vec<String> = found.iter().map(|p| p.display().to_string()).collect();
            eprintln!("[corefarmd] toolchain {program}: exporting {}", shown.join(", "));
        }
        self.cache.lock().unwrap().insert(program.to_owned(), found.clone());
        found
    }
}

/// Whether `p` may be exported automatically.
pub fn safe(p: &Path, home: Option<&Path>) -> bool {
    if p.parent().is_none() || NEVER.iter().any(|n| p == Path::new(n)) {
        return false;
    }
    if home.is_some_and(|h| h.starts_with(p)) {
        return false;
    }
    owned_by_user_or_root(p)
}

#[cfg(unix)]
fn owned_by_user_or_root(p: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: getuid has no preconditions.
    let me = unsafe { libc::getuid() };
    std::fs::metadata(p).is_ok_and(|m| m.uid() == me || m.uid() == 0)
}

#[cfg(not(unix))]
fn owned_by_user_or_root(p: &Path) -> bool {
    p.exists()
}

fn discover(program: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut out = symlink_chain(program);
    let Ok(real) = std::fs::canonicalize(program) else { return Vec::new() };
    out.push(real.clone());
    out.extend(install_prefix(&real));
    out.extend(reported_dirs(&real));
    let mut kept: Vec<PathBuf> = Vec::new();
    for p in out {
        if safe(&p, home) && !kept.iter().any(|k| p.starts_with(k)) {
            kept.retain(|k| !k.starts_with(&p));
            kept.push(p);
        }
    }
    kept
}

/// `program` and every symlink it leads through (not the final file).
fn symlink_chain(program: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut cur = program.to_path_buf();
    for _ in 0..16 {
        let Ok(target) = std::fs::read_link(&cur) else { break };
        out.push(cur.clone());
        cur = match cur.parent() {
            Some(dir) if target.is_relative() => dir.join(target),
            _ => target,
        };
    }
    out
}

/// The nearest ancestor (up to four levels) of the compiler's directory
/// that looks like an installation prefix.
pub fn install_prefix(real: &Path) -> Option<PathBuf> {
    let dir = real.parent()?;
    let looks_installed =
        |d: &Path| d.join("bin").is_dir() && ["lib", "lib64", "libexec", "include"].iter().any(|s| d.join(s).is_dir());
    if let Some(p) = dir.ancestors().skip(1).take(4).find(|d| d.parent().is_some() && looks_installed(d)) {
        return Some(p.to_path_buf());
    }
    // `<prefix>/bin/<compiler>` without the usual siblings.
    (dir.file_name()? == "bin").then(|| dir.parent().map(Path::to_path_buf)).flatten()
}

/// Directories the compiler itself names: sysroot, install and program dirs.
fn reported_dirs(real: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(s) = query(real, "-print-sysroot") {
        out.extend(existing_dir(s.trim()));
    }
    if let Some(s) = query(real, "-print-search-dirs") {
        out.extend(search_dirs(&s).iter().filter_map(|d| existing_dir(d)));
    }
    out
}

/// `install:` and `programs:` entries of `-print-search-dirs` output.
pub fn search_dirs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let list = line.strip_prefix("install:").or_else(|| line.strip_prefix("programs:"));
        if let Some(list) = list {
            let list = list.trim().trim_start_matches('=');
            out.extend(list.split(':').filter(|d| !d.is_empty()).map(str::to_owned));
        }
    }
    out
}

fn existing_dir(p: &str) -> Option<PathBuf> {
    let p = std::fs::canonicalize(p).ok()?;
    p.is_dir().then_some(p)
}

/// Stdout of `compiler flag`, if it succeeds within [`QUERY_TIMEOUT`].
fn query(compiler: &Path, flag: &str) -> Option<String> {
    let mut child = Command::new(compiler)
        .arg(flag)
        .env("LC_ALL", "C")
        .env_remove("LD_PRELOAD")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if start.elapsed() < QUERY_TIMEOUT => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut s = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take()?, &mut s).ok()?;
    Some(s)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn parses_search_dirs() {
        let text = "install: /sdk/lib/gcc/arm-none-eabi/12/\nprograms: =/sdk/libexec/gcc/arm/12/:/sdk/bin/\n\
                    libraries: =/sdk/lib/\n";
        assert_eq!(search_dirs(text), ["/sdk/lib/gcc/arm-none-eabi/12/", "/sdk/libexec/gcc/arm/12/", "/sdk/bin/"]);
    }

    #[test]
    fn never_exports_home_or_system_tops() {
        let home = Path::new("/home/u");
        assert!(!safe(Path::new("/"), Some(home)));
        assert!(!safe(Path::new("/home"), Some(home)));
        assert!(!safe(Path::new("/home/u"), Some(home)));
        assert!(!safe(Path::new("/etc"), Some(home)));
        assert!(safe(Path::new("/usr"), Some(home)), "root-owned");
    }

    #[test]
    fn finds_sdk_prefix_and_links() {
        let base = std::env::temp_dir().join(format!("corefarm-tc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let sdk = base.join("sdk-1.0/arm-none-eabi");
        fs::create_dir_all(sdk.join("bin")).unwrap();
        fs::create_dir_all(sdk.join("include")).unwrap();
        let gcc = sdk.join("bin/arm-none-eabi-gcc");
        fs::write(&gcc, "#!/bin/sh\nexit 1\n").unwrap();
        let link_dir = base.join("links");
        fs::create_dir_all(&link_dir).unwrap();
        let link = link_dir.join("arm-none-eabi-gcc");
        std::os::unix::fs::symlink(&gcc, &link).unwrap();

        assert_eq!(install_prefix(&gcc), Some(sdk.clone()));
        let found = discover(&link, Some(Path::new("/nonexistent-home")));
        let sdk = fs::canonicalize(&sdk).unwrap();
        assert!(found.contains(&link), "{found:?}");
        assert!(found.contains(&sdk), "{found:?}");
        assert!(!found.iter().any(|p| p.ends_with("bin/arm-none-eabi-gcc") && p.starts_with(&sdk)), "covered");

        // Bare `<dir>/bin/<compiler>`.
        let bare = base.join("bare/bin");
        fs::create_dir_all(&bare).unwrap();
        assert_eq!(install_prefix(&bare.join("cc")), Some(base.join("bare")));
        assert_eq!(install_prefix(&base.join("cc")), None);
        let _ = fs::remove_dir_all(&base);
    }
}
