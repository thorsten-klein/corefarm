//! GCC toolchains this helper offers for compile jobs.
//!
//! Found at startup from three sources, in this order:
//! 1. registered drivers (`--toolchain PATH`, `[helper] toolchains`);
//! 2. GCC drivers on `PATH` (`gcc`, `arm-none-eabi-gcc`, `gcc-12`, ...);
//! 3. SDK directories (`[helper] toolchain_dirs`): `DIR/bin`, `DIR/*/bin`
//!    and `DIR/*/*/bin`.
//!
//! Each driver is probed once (target, version, banner, fingerprint, see
//! `corefarm_proto::gcc`); the same toolchain under several names is listed
//! once, by its first path. A job names the toolchain it needs, and runs with
//! the matching driver's path, never with a program from the job.

use std::path::{Path, PathBuf};

use corefarm_proto::gcc::{self, GccNeed, GccToolchain};

/// A toolchain and the driver that runs it.
#[derive(Debug, Clone)]
pub struct Registered {
    pub path: PathBuf,
    pub info: GccToolchain,
}

#[derive(Debug, Default)]
pub struct Registry {
    list: Vec<Registered>,
}

impl Registry {
    /// Probes registered drivers (failures are logged), then discovers the
    /// rest. `scan_path`: also look at `$PATH`.
    pub fn discover(registered: &[String], dirs: &[String], scan_path: bool) -> Registry {
        let mut reg = Registry::default();
        for r in registered {
            let path = gcc::expand_home(r);
            if let Err(why) = reg.add(&path) {
                eprintln!("[corefarm-helper] toolchain {}: {why}", path.display());
            }
        }
        let mut candidates = Vec::new();
        if scan_path {
            if let Some(p) = std::env::var_os("PATH") {
                candidates.extend(std::env::split_paths(&p).flat_map(|d| drivers_in(&d)));
            }
        }
        for d in dirs {
            candidates.extend(sdk_bin_dirs(&gcc::expand_home(d)).iter().flat_map(|b| drivers_in(b)));
        }
        for c in candidates {
            // Discovered drivers that turn out not to be GCC are not an error.
            let _ = reg.add(&c);
        }
        reg
    }

    /// Probes `driver` and adds it, unless the same toolchain is known.
    fn add(&mut self, driver: &Path) -> Result<(), String> {
        if !driver.is_file() {
            return Err("not found".into());
        }
        if self.list.iter().any(|r| r.path == driver) {
            return Ok(());
        }
        let info = gcc::probe(driver)?;
        self.insert(driver.to_path_buf(), info);
        Ok(())
    }

    fn insert(&mut self, path: PathBuf, info: GccToolchain) {
        let same = |r: &&mut Registered| {
            r.info.target == info.target && r.info.banner == info.banner && r.info.fingerprint == info.fingerprint
        };
        match self.list.iter_mut().find(same) {
            Some(r) => {
                for d in info.drivers {
                    if !r.info.drivers.contains(&d) {
                        r.info.drivers.push(d);
                    }
                }
            }
            None => self.list.push(Registered { path, info }),
        }
    }

    pub fn advertised(&self) -> Vec<GccToolchain> {
        self.list.iter().map(|r| r.info.clone()).collect()
    }

    pub fn find(&self, need: &GccNeed) -> Option<&Registered> {
        self.list.iter().find(|r| need.matches(&r.info))
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// One line per toolchain, for the startup log and `--list-toolchains`.
    pub fn lines(&self) -> Vec<String> {
        self.list
            .iter()
            .map(|r| {
                format!(
                    "{} {} for {} ({}{}) at {}",
                    r.info.drivers.first().map_or("gcc", String::as_str),
                    r.info.version,
                    r.info.target,
                    r.info.banner,
                    if r.info.cxx { ", C/C++" } else { ", C only" },
                    r.path.display()
                )
            })
            .collect()
    }
}

/// `DIR/bin`, `DIR/*/bin` and `DIR/*/*/bin` that exist.
fn sdk_bin_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut level = vec![dir.to_path_buf()];
    for _ in 0..3 {
        let mut next = Vec::new();
        for d in &level {
            let bin = d.join("bin");
            if bin.is_dir() {
                out.push(bin);
            }
            next.extend(subdirs(d));
        }
        level = next;
    }
    out
}

fn subdirs(d: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(d) else { return Vec::new() };
    let mut v: Vec<PathBuf> =
        rd.flatten().map(|e| e.path()).filter(|p| p.is_dir() && p.file_name().is_some_and(|n| n != "bin")).collect();
    v.sort();
    v
}

/// GCC driver candidates in one directory, sorted by name.
fn drivers_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(std::ffi::OsStr::to_str).is_some_and(gcc::is_gcc_driver_name) && p.is_file())
        .collect();
    v.sort();
    v
}

/// Arguments to compile `job.args` with toolchain `tc`: every `-specs=NAME`
/// becomes the absolute path of that file inside `tc`. A specs file can make
/// GCC run any program, so only files of the toolchain itself are allowed.
pub fn resolve_specs(tc: &Registered, args: &[String]) -> Result<Vec<String>, String> {
    args.iter()
        .map(|a| match gcc::specs_value(a) {
            Some(name) => specs_in_toolchain(tc, name, args).map(|p| format!("-specs={}", p.display())),
            None => Ok(a.clone()),
        })
        .collect()
}

fn specs_in_toolchain(tc: &Registered, name: &str, args: &[String]) -> Result<PathBuf, String> {
    if !gcc::is_bare_name(name) {
        return Err(format!("specs file {name:?} must be a file name, not a path"));
    }
    let not_found = || format!("specs file {name} is not part of the toolchain at {}", tc.path.display());
    let found = gcc::find_specs(&tc.path, name, args).ok_or_else(not_found)?;
    let found = found.canonicalize().map_err(|_| not_found())?;
    let inside = toolchain_roots(&tc.path).iter().any(|root| found.starts_with(root));
    if inside { Ok(found) } else { Err(not_found()) }
}

/// The installation directory of a driver (`ROOT/bin/DRIVER`), as given and
/// with symlinks resolved.
fn toolchain_roots(driver: &Path) -> Vec<PathBuf> {
    let root = |p: &Path| p.parent().and_then(Path::parent).and_then(|r| r.canonicalize().ok());
    let mut out: Vec<PathBuf> = root(driver).into_iter().collect();
    if let Some(r) = driver.canonicalize().ok().as_deref().and_then(root) {
        out.push(r);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tc(banner: &str, fp: &str, driver: &str) -> GccToolchain {
        GccToolchain {
            target: "arm-none-eabi".into(),
            version: "12.2.0".into(),
            banner: banner.into(),
            fingerprint: fp.into(),
            cxx: true,
            drivers: vec![driver.into()],
        }
    }

    #[test]
    fn same_toolchain_is_listed_once() {
        let mut r = Registry::default();
        r.insert("/a/bin/arm-none-eabi-gcc".into(), tc("(SDK 1.0) 12.2.0", "f", "arm-none-eabi-gcc"));
        r.insert("/a/bin/arm-none-eabi-gcc-12".into(), tc("(SDK 1.0) 12.2.0", "f", "arm-none-eabi-gcc-12"));
        r.insert("/b/bin/arm-none-eabi-gcc".into(), tc("(SDK 1.1) 12.2.0", "g", "arm-none-eabi-gcc"));
        assert_eq!(r.advertised().len(), 2);
        assert_eq!(r.advertised()[0].drivers, ["arm-none-eabi-gcc", "arm-none-eabi-gcc-12"]);
        let need = GccNeed::new("arm-none-eabi-gcc", &tc("(SDK 1.1) 12.2.0", "g", "x"), false);
        assert_eq!(r.find(&need).unwrap().path, PathBuf::from("/b/bin/arm-none-eabi-gcc"));
        assert!(r.lines()[1].contains("arm-none-eabi-gcc 12.2.0 for arm-none-eabi ((SDK 1.1) 12.2.0, C/C++)"));
    }

    #[test]
    fn finds_sdk_bin_dirs() {
        let base = std::env::temp_dir().join(format!("cf-sdkscan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for d in ["sdk-1.0/bin", "vendor/sdk-2/bin", "a/b/c/bin", "plain"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
        }
        for f in ["sdk-1.0/bin/arm-none-eabi-gcc", "sdk-1.0/bin/arm-none-eabi-gcc-ar", "sdk-1.0/bin/README"] {
            std::fs::write(base.join(f), "").unwrap();
        }
        let dirs = sdk_bin_dirs(&base);
        assert_eq!(dirs, [base.join("sdk-1.0/bin"), base.join("vendor/sdk-2/bin")], "two levels deep at most");
        assert_eq!(drivers_in(&base.join("sdk-1.0/bin")), [base.join("sdk-1.0/bin/arm-none-eabi-gcc")]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn missing_registered_toolchain_is_reported() {
        let mut r = Registry::default();
        assert_eq!(r.add(Path::new("/nonexistent/bin/arm-none-eabi-gcc")), Err("not found".into()));
        assert!(r.is_empty());
    }

    #[test]
    fn specs_must_be_bare_names() {
        let r = Registered { path: "/nonexistent/bin/gcc".into(), info: tc("x", "f", "gcc") };
        let args = |a: &str| vec!["-O2".to_string(), a.to_string()];
        assert!(resolve_specs(&r, &args("-specs=/home/u/evil.specs")).unwrap_err().contains("not a path"));
        assert!(resolve_specs(&r, &args("--specs=../evil.specs")).unwrap_err().contains("not a path"));
        assert!(resolve_specs(&r, &args("-specs=nano.specs")).unwrap_err().contains("not part of the toolchain"));
        assert_eq!(resolve_specs(&r, &args("-g")).unwrap(), args("-g"));
    }
}
