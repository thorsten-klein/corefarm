//! GCC toolchains in compile mode: what a helper offers and what a job needs.
//!
//! In compile mode the helper compiles the initiator's preprocessed source
//! with its own compiler. That is only correct when both sides run the same
//! compiler: the same release (`-dumpfullversion` plus the vendor banner of
//! `--version`, which usually names the SDK) for the same target
//! (`-dumpmachine`). Optionally, `toolchain_match = "exact"` also compares a
//! fingerprint of the compiler binaries, which only matches identical
//! installations on the same OS.
//!
//! Helpers advertise the toolchains they found ([`GccToolchain`]); initiators
//! describe theirs ([`GccNeed`]); `corefarmd` sends a job only to helpers with
//! a matching toolchain, and the helper runs that toolchain by its path.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::normalize_triple;

/// A GCC installation, as a helper advertises it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GccToolchain {
    /// `-dumpmachine`, e.g. `arm-none-eabi`.
    pub target: String,
    /// `-dumpfullversion`, e.g. `12.2.1`.
    pub version: String,
    /// First line of `--version` without the program name, e.g.
    /// `(Example SDK 1.0) 12.2.1 20221205`. Vendors put their release here.
    pub banner: String,
    /// BLAKE3 of the driver and `cc1` binaries (hex). Only equal for the same
    /// build of the toolchain for the same host OS.
    pub fingerprint: String,
    /// `cc1plus` is installed, so the toolchain compiles C++.
    pub cxx: bool,
    /// Driver file names found for this toolchain (for logs).
    pub drivers: Vec<String>,
}

/// The toolchain a compile job needs.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GccNeed {
    /// Driver as invoked on the initiator (file name), for messages.
    pub driver: String,
    pub target: String,
    pub version: String,
    pub banner: String,
    /// Set when fingerprints must match too (`toolchain_match = "exact"`).
    pub fingerprint: Option<String>,
    /// The job compiles C++.
    pub cxx: bool,
}

impl GccNeed {
    pub fn new(driver: &str, t: &GccToolchain, cxx: bool) -> GccNeed {
        GccNeed {
            driver: driver.to_owned(),
            target: t.target.clone(),
            version: t.version.clone(),
            banner: t.banner.clone(),
            fingerprint: Some(t.fingerprint.clone()),
            cxx,
        }
    }

    pub fn matches(&self, t: &GccToolchain) -> bool {
        normalize_triple(&self.target) == normalize_triple(&t.target)
            && self.version == t.version
            && self.banner == t.banner
            && (t.cxx || !self.cxx)
            && self.fingerprint.as_ref().is_none_or(|f| *f == t.fingerprint)
    }

    /// Index of the first matching toolchain.
    pub fn pick(&self, available: &[GccToolchain]) -> Option<usize> {
        available.iter().position(|t| self.matches(t))
    }

    /// `arm-none-eabi-gcc 12.2.1 for arm-none-eabi`, for messages.
    pub fn describe(&self) -> String {
        format!("{} {} for {}", self.driver, self.version, self.target)
    }
}

/// How strictly initiator and helper toolchains must agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MatchMode {
    /// Same target, version and `--version` banner.
    #[default]
    Version,
    /// Also the same binaries (fingerprint): identical installs, same OS.
    Exact,
}

impl MatchMode {
    pub fn parse(s: &str) -> Result<MatchMode, String> {
        match s {
            "version" => Ok(MatchMode::Version),
            "exact" => Ok(MatchMode::Exact),
            other => Err(format!("toolchain_match must be \"version\" or \"exact\", got {other:?}")),
        }
    }

    /// The need as the scheduler should compare it.
    pub fn apply(self, mut need: GccNeed) -> GccNeed {
        if self == MatchMode::Version {
            need.fingerprint = None;
        }
        need
    }
}

/// File name without `.exe` and without a trailing version (`gcc-12`):
/// whether it is a GCC C driver (`gcc`, `arm-none-eabi-gcc`, `gcc-12`), as
/// opposed to `gcc-ar`, `clang` or `g++`.
pub fn is_gcc_driver_name(name: &str) -> bool {
    let name = crate::compiler_basename(name).to_ascii_lowercase();
    let base = match name.rsplit_once('-') {
        Some((b, v)) if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.') => b,
        _ => &name,
    };
    // `c89-gcc` / `c99-gcc` are wrapper scripts that add `-std=` flags.
    base == "gcc" || base.strip_suffix("-gcc").is_some_and(|p| !p.is_empty() && p != "c89" && p != "c99")
}

/// First line of `--version` without the program name, which differs
/// between installs (`gcc` vs `x86_64-linux-gnu-gcc-12`, `.exe`).
pub fn parse_banner(version_output: &str) -> String {
    let first = version_output.lines().next().unwrap_or("").trim();
    match first.split_once(char::is_whitespace) {
        Some((_, rest)) => rest.trim().to_owned(),
        None => String::new(),
    }
}

/// Runs `driver args...` and returns its trimmed stdout on success.
fn run(driver: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new(driver).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Hashes a file into `h`; missing files hash as nothing.
fn hash_file(h: &mut blake3::Hasher, path: &Path) {
    let Ok(mut f) = std::fs::File::open(path) else { return };
    let mut buf = vec![0u8; 1 << 16];
    while let Ok(n) = f.read(&mut buf) {
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
}

/// Path of a program the driver runs (`cc1`), if it reports an existing one.
fn prog_path(driver: &Path, prog: &str) -> Option<PathBuf> {
    let p = PathBuf::from(run(driver, &[&format!("-print-prog-name={prog}")])?);
    (p.is_absolute() && p.is_file()).then_some(p)
}

/// Probes a GCC driver. `Err` says why it is not a usable GCC (clang, not
/// runnable, no target).
pub fn probe(driver: &Path) -> Result<GccToolchain, String> {
    let version_out = run(driver, &["--version"]).ok_or_else(|| format!("{} --version failed", driver.display()))?;
    if version_out.contains("clang") {
        return Err(format!("{} is clang, not GCC", driver.display()));
    }
    let target = run(driver, &["-dumpmachine"]).filter(|t| !t.is_empty());
    let target = target.ok_or_else(|| format!("{} -dumpmachine failed", driver.display()))?;
    let version = run(driver, &["-dumpfullversion"])
        .filter(|v| !v.is_empty())
        .or_else(|| run(driver, &["-dumpversion"]))
        .ok_or_else(|| format!("{} -dumpversion failed", driver.display()))?;
    let mut h = blake3::Hasher::new();
    hash_file(&mut h, driver);
    if let Some(cc1) = prog_path(driver, "cc1") {
        hash_file(&mut h, &cc1);
    }
    let name = driver.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(GccToolchain {
        target,
        version,
        banner: parse_banner(&version_out),
        fingerprint: h.finalize().to_hex().to_string(),
        cxx: prog_path(driver, "cc1plus").is_some(),
        drivers: vec![crate::compiler_basename(&name).to_owned()],
    })
}

/// `-specs=FILE` / `--specs=FILE`: the file, if `arg` is such an option.
pub fn specs_value(arg: &str) -> Option<&str> {
    arg.strip_prefix("-specs=").or_else(|| arg.strip_prefix("--specs="))
}

/// Whether a specs value is a bare file name, which GCC looks up in the
/// toolchain's own directories.
pub fn is_bare_name(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('-') && !value.contains(['/', '\\']) && value != "." && value != ".."
}

/// Where the driver finds a specs file of this name (`-print-file-name`),
/// honouring the job's `-m` flags (multilib directories). `None` when the
/// toolchain doesn't have it: GCC would then read it from the working
/// directory instead.
pub fn find_specs(driver: &Path, name: &str, args: &[String]) -> Option<PathBuf> {
    let mut cmd: Vec<&str> = args.iter().map(String::as_str).filter(|a| a.starts_with("-m")).collect();
    let query = format!("-print-file-name={name}");
    cmd.push(&query);
    let p = PathBuf::from(run(driver, &cmd)?);
    (p.is_absolute() && p.is_file()).then_some(p)
}

/// Expands a leading `~` or `~/` with the home directory.
pub fn expand_home(path: &str) -> PathBuf {
    let home = || std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
    if path == "~" {
        return home().unwrap_or_else(|| PathBuf::from(path));
    }
    match path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        Some(rest) => home().map_or_else(|| PathBuf::from(path), |h| h.join(rest)),
        None => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tc(target: &str, version: &str, banner: &str) -> GccToolchain {
        GccToolchain {
            target: target.into(),
            version: version.into(),
            banner: banner.into(),
            fingerprint: "f1".into(),
            cxx: true,
            drivers: vec!["arm-none-eabi-gcc".into()],
        }
    }

    #[test]
    fn driver_names() {
        for ok in ["gcc", "arm-none-eabi-gcc", "gcc-12", "x86_64-linux-gnu-gcc-12", "ARM-NONE-EABI-GCC.EXE"] {
            assert!(is_gcc_driver_name(ok), "{ok}");
        }
        for bad in ["g++", "clang", "gcc-ar", "arm-none-eabi-gcc-nm", "-gcc", "cc", "xgcc", "gcc-", "c99-gcc"] {
            assert!(!is_gcc_driver_name(bad), "{bad}");
        }
    }

    #[test]
    fn banners() {
        assert_eq!(parse_banner("arm-none-eabi-gcc.exe (SDK 1.0) 12.2.0\nCopyright"), "(SDK 1.0) 12.2.0");
        assert_eq!(
            parse_banner("gcc (Ubuntu 12.3.0-1ubuntu1~22.04) 12.3.0\n"),
            "(Ubuntu 12.3.0-1ubuntu1~22.04) 12.3.0"
        );
        assert_eq!(parse_banner(""), "");
    }

    #[test]
    fn matching() {
        let have = tc("arm-none-eabi", "12.2.0", "(SDK 1.0) 12.2.0");
        let need = GccNeed::new("arm-none-eabi-gcc", &have, true);
        assert!(need.matches(&have));
        assert!(!need.matches(&tc("arm-none-eabi", "12.2.0", "(SDK 1.1) 12.2.0")), "other SDK release");
        assert!(!need.matches(&tc("arm-none-eabi", "12.3.0", "(SDK 1.0) 12.2.0")), "other version");
        assert!(!need.matches(&tc("riscv32-unknown-elf", "12.2.0", "(SDK 1.0) 12.2.0")), "other target");
        let other_build = GccToolchain { fingerprint: "f2".into(), ..have.clone() };
        assert!(!need.matches(&other_build), "exact: fingerprint differs");
        let relaxed = MatchMode::Version.apply(need.clone());
        assert!(relaxed.matches(&other_build));
        assert_eq!(MatchMode::Exact.apply(need.clone()), need);
        let no_cxx = GccToolchain { cxx: false, ..have.clone() };
        assert!(!relaxed.matches(&no_cxx));
        assert!(GccNeed { cxx: false, ..relaxed.clone() }.matches(&no_cxx));
        assert_eq!(relaxed.pick(&[no_cxx, other_build]), Some(1));
        assert_eq!(need.describe(), "arm-none-eabi-gcc 12.2.0 for arm-none-eabi");
    }

    #[test]
    fn match_modes() {
        assert_eq!(MatchMode::parse("version"), Ok(MatchMode::Version));
        assert_eq!(MatchMode::parse("exact"), Ok(MatchMode::Exact));
        assert!(MatchMode::parse("loose").is_err());
    }

    #[test]
    fn specs_values() {
        assert_eq!(specs_value("-specs=nano.specs"), Some("nano.specs"));
        assert_eq!(specs_value("--specs=/x/nosys.specs"), Some("/x/nosys.specs"));
        assert_eq!(specs_value("-spec"), None);
        assert!(is_bare_name("nano.specs"));
        for bad in ["", "..", "../x.specs", "/abs/x.specs", r"C:\x.specs", "-x", "sub/x.specs"] {
            assert!(!is_bare_name(bad), "{bad}");
        }
    }

    #[test]
    fn home_expansion() {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        if let Some(h) = home {
            assert_eq!(expand_home("~/sdk"), PathBuf::from(&h).join("sdk"));
            assert_eq!(expand_home("~"), PathBuf::from(&h));
        }
        assert_eq!(expand_home("/opt/sdk"), PathBuf::from("/opt/sdk"));
        assert_eq!(expand_home("a~/b"), PathBuf::from("a~/b"));
    }
}
