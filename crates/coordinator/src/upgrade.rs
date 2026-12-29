//! Upgrades from the web UI: an admin gives the package for all systems, as a
//! link or as a file.
//!
//! Its packages go into the update directory (see `update.rs`), so helpers and
//! new machines get them, too. The coordinator itself can't replace its
//! program: that belongs to root. So the new one is kept next to the state
//! file, and the installed one starts it:
//!
//! ```text
//! upgrade/current.toml                      which version to start
//! upgrade/<version>/corefarm-coordinator
//! upgrade/<version>/docs/
//! ```
//!
//! `trial` in `current.toml` is set before each start and cleared once the
//! program listens. If it is still set at the next start, the new version
//! failed, and the installed one is used again. It is also used again when
//! another version was installed by hand.

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use corefarm_proto::update::{agent_version, binary_name, current_target};
use serde::{Deserialize, Serialize};

use crate::Coordinator;
use crate::api::allowed_without_login;
use crate::auth::Identity;
use crate::http::{Request, Response};
use crate::update;

/// Takes `{"url": ...}`.
pub const PATH: &str = "/api/upgrade";
/// Takes the package itself.
pub const FILE_PATH: &str = "/api/upgrade/file";
/// Largest package; today's have about 40 MB.
pub const MAX_PACKAGE: usize = 300 << 20;

const DIR: &str = "upgrade";
const CURRENT: &str = "current.toml";
const PROGRAM: &str = "corefarm-coordinator";
/// Path of the installed program, set for a version that it started.
const INSTALLED_ENV: &str = "COREFARM_INSTALLED_COORDINATOR";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct Current {
    version: String,
    /// The installed version when this was chosen.
    installed: String,
    trial: bool,
}

fn dir(state: &Path) -> PathBuf {
    state.with_file_name(DIR)
}

fn load(state: &Path) -> Option<Current> {
    toml::from_str(&fs::read_to_string(dir(state).join(CURRENT)).ok()?).ok()
}

fn store(state: &Path, c: &Current) -> Result<()> {
    let path = dir(state).join(CURRENT);
    let tmp = path.with_extension("tmp");
    // Debug strings are valid TOML basic strings for versions.
    let text = format!("version = {:?}\ninstalled = {:?}\ntrial = {}\n", c.version, c.installed, c.trial);
    fs::write(&tmp, text).and_then(|()| fs::rename(&tmp, &path)).with_context(|| format!("write {}", path.display()))
}

fn program(state: &Path, version: &str) -> PathBuf {
    dir(state).join(version).join(PROGRAM)
}

/// The installed program, also when this is a version that it started.
pub fn installed_program() -> Option<PathBuf> {
    std::env::var_os(INSTALLED_ENV).map(PathBuf::from).or_else(|| std::env::current_exe().ok())
}

/// Whether the installed program should start `c`.
fn wanted(c: &Current, installed: &str) -> Result<(), String> {
    if c.trial {
        return Err(format!("version {} did not start", c.version));
    }
    if c.installed != installed {
        return Err(format!("version {installed} was installed since then"));
    }
    Ok(())
}

/// Replaces this process with `version`. Returns only on failure.
#[cfg(unix)]
fn start(state: &Path, c: &Current) -> anyhow::Error {
    use std::os::unix::process::CommandExt;
    let result = installed_program().context("cannot locate this program").and_then(|installed| {
        store(state, &Current { trial: true, ..c.clone() })?;
        let exe = program(state, &c.version);
        let args = std::env::args_os().skip(1);
        let e = Command::new(&exe).args(args).env(INSTALLED_ENV, installed).exec();
        Err::<(), _>(e).with_context(|| format!("start {}", exe.display()))
    });
    result.err().unwrap_or_else(|| anyhow::anyhow!("not started"))
}

#[cfg(not(unix))]
fn start(_: &Path, _: &Current) -> anyhow::Error {
    anyhow::anyhow!("not possible on this system")
}

/// At the start of the installed program: goes on as the version chosen in the
/// web UI, if there is one.
pub fn resume(state: &Path) {
    if std::env::var_os(INSTALLED_ENV).is_some() {
        return;
    }
    let Some(current) = load(state) else { return };
    let why = match wanted(&current, &agent_version()) {
        Ok(()) => format!("{:#}", start(state, &current)),
        Err(why) => why,
    };
    eprintln!("[coordinator] upgrade: using the installed version {}: {why}", agent_version());
    let _ = fs::remove_file(dir(state).join(CURRENT));
}

/// This program works: keep it, and delete the other ones.
pub fn started(state: &Path) {
    let current = load(state).filter(|_| std::env::var_os(INSTALLED_ENV).is_some());
    if let Some(c) = &current {
        if let Err(e) = store(state, &Current { trial: false, ..c.clone() }) {
            eprintln!("[coordinator] upgrade: {e:#}");
        }
    }
    for entry in fs::read_dir(dir(state)).into_iter().flatten().flatten() {
        let keep = current.as_ref().is_some_and(|c| entry.file_name().to_str() == Some(c.version.as_str()));
        if !keep && entry.path().is_dir() {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

// -- the package --------------------------------------------------------------

struct Package {
    version: String,
    /// Archives for one system each: name and content.
    archives: Vec<(String, Vec<u8>)>,
    /// Files of the documentation, relative to its directory.
    docs: Vec<(PathBuf, Vec<u8>)>,
}

/// A path below the only folder of the package. `None`: not a plain path.
fn below_top(path: &Path) -> Option<PathBuf> {
    let mut parts = path.components();
    let plain = path.components().all(|c| matches!(c, Component::Normal(_)));
    parts.next().filter(|_| plain)?;
    Some(parts.as_path().to_owned())
}

fn read_package(data: &[u8]) -> Result<Package> {
    if !data.starts_with(&[0x1f, 0x8b]) {
        bail!(
            "this is not a .tar.gz file. Links to builds of GitHub Actions need a login: \
             download the package and choose the file here"
        );
    }
    let mut p = Package { version: String::new(), archives: Vec::new(), docs: Vec::new() };
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(data));
    for entry in tar.entries().context("read the package")? {
        let mut entry = entry.context("read the package")?;
        let path = entry.path().context("read the package")?.into_owned();
        let Some(path) = below_top(&path).filter(|_| entry.header().entry_type().is_file()) else { continue };
        let mut read = || -> Result<Vec<u8>> {
            let mut content = Vec::new();
            entry.read_to_end(&mut content).with_context(|| format!("read {}", path.display()))?;
            Ok(content)
        };
        if let Ok(file) = path.strip_prefix("docs") {
            p.docs.push((file.to_owned(), read()?));
        } else if let Ok(file) = path.strip_prefix("packages") {
            let Some(name) = file.to_str().filter(|n| !n.contains(['/', '\\'])) else { continue };
            let Some((version, _)) = update::parse_name(name) else { continue };
            let version = version.to_string();
            if !p.version.is_empty() && p.version != version {
                bail!("the package has different versions: {} and {version}", p.version);
            }
            p.version = version;
            p.archives.push((name.to_owned(), read()?));
        }
    }
    if p.archives.is_empty() {
        bail!("this is not a corefarm-VERSION-all-systems.tar.gz package");
    }
    Ok(p)
}

/// Gets the package behind a link.
fn fetch(url: &str, to: &Path) -> Result<Vec<u8>> {
    if !(url.starts_with("https://") || url.starts_with("http://")) || url.contains(char::is_whitespace) {
        bail!("expected a link that starts with https:// or http://");
    }
    let max = MAX_PACKAGE.to_string();
    let out = Command::new("curl")
        .args(["-fsSL", "--proto", "=https,http", "--proto-redir", "=https,http", "--connect-timeout", "20"])
        .args(["--max-time", "600", "--max-filesize", &max, "-o"])
        .arg(to)
        .args(["--url", url])
        .output()
        .context("run curl (install it, or choose the file instead)")?;
    let data = if out.status.success() {
        fs::read(to).with_context(|| format!("read {}", to.display()))
    } else {
        Err(anyhow::anyhow!("can't download it: {}", String::from_utf8_lossy(&out.stderr).trim()))
    };
    let _ = fs::remove_file(to);
    data
}

/// Puts the archives into the update directory, for helpers and new machines.
fn publish(p: &Package, updates: &Path) -> Result<()> {
    fs::create_dir_all(updates).with_context(|| format!("create {}", updates.display()))?;
    for (name, content) in &p.archives {
        let path = updates.join(name);
        let tmp = updates.join(format!(".{name}.tmp"));
        fs::write(&tmp, content)
            .and_then(|()| fs::rename(&tmp, &path))
            .with_context(|| format!("write {}", path.display()))?;
        update::add(updates, &path, None, None)?;
    }
    Ok(())
}

/// Puts the program for this machine and the documentation next to the state file.
fn stage(p: &Package, updates: &Path, state: &Path) -> Result<()> {
    let target = current_target().replace("-gnu", "-musl");
    let from = updates.join(&p.version).join(&target).join(binary_name(PROGRAM, &target));
    let exe = program(state, &p.version);
    let to = exe.parent().context("no directory")?;
    let _ = fs::remove_dir_all(to);
    fs::create_dir_all(to).with_context(|| format!("create {}", to.display()))?;
    for (file, content) in &p.docs {
        let path = to.join("docs").join(file);
        fs::create_dir_all(path.parent().context("no directory")?)?;
        fs::write(&path, content).with_context(|| format!("write {}", path.display()))?;
    }
    fs::copy(&from, &exe).with_context(|| format!("the package has no coordinator for {target}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700))?;
    }
    let out = Command::new(&exe).arg("--version").output().with_context(|| format!("run {}", exe.display()))?;
    let says = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if says != format!("{PROGRAM} {}", p.version) {
        // Builds from before this feature only know their short version.
        bail!("version {} can't be started from the web UI (it says {says:?}); use `corefarm upgrade`", p.version);
    }
    Ok(())
}

impl Coordinator {
    /// `PATH` and `FILE_PATH`, for admins.
    pub fn upgrade(&self, req: &Request, who: &Identity) -> Response {
        if !self.web_upgrade {
            return Response::error(403, "upgrades are turned off (web_upgrade in the config file)");
        }
        if !allowed_without_login(self, req) {
            return Response::error(403, "without a login (--users), upgrades are only possible over 127.0.0.1");
        }
        let Ok(_one) = self.upgrading.try_lock() else {
            return Response::error(409, "an upgrade is already running");
        };
        match self.try_upgrade(req, who) {
            Ok(answer) => Response::json(&answer),
            Err(e) => {
                eprintln!("[coordinator] upgrade: {e:#}");
                Response::error(400, format!("{e:#}"))
            }
        }
    }

    fn try_upgrade(&self, req: &Request, who: &Identity) -> Result<serde_json::Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Link {
            url: String,
        }
        let updates = self.updates.dir().context("the coordinator has no update directory")?;
        let package = if req.path == FILE_PATH {
            read_package(&req.body)?
        } else {
            let link: Link = serde_json::from_slice(&req.body)?;
            fs::create_dir_all(updates).with_context(|| format!("create {}", updates.display()))?;
            read_package(&fetch(link.url.trim(), &updates.join(".download"))?)?
        };
        publish(&package, updates)?;
        self.updates.rescan();
        let running = agent_version();
        let restart = cfg!(unix) && package.version != running;
        if restart {
            stage(&package, updates, &self.state_file)?;
        }
        eprintln!("[coordinator] upgrade: {running} -> {} (by {})", package.version, who.user);
        {
            let mut st = self.state.lock().unwrap();
            st.audit(&who.user, "upgrade", format!("{running} -> {}", package.version));
            self.save(&st);
        }
        if restart {
            let installed = if std::env::var_os(INSTALLED_ENV).is_some() {
                load(&self.state_file).map_or_else(|| running.clone(), |c| c.installed)
            } else {
                running.clone()
            };
            let (state, next) =
                (self.state_file.clone(), Current { version: package.version.clone(), installed, trial: false });
            std::thread::spawn(move || {
                // The answer goes out first.
                std::thread::sleep(std::time::Duration::from_secs(1));
                eprintln!("[coordinator] upgrade: {:#}", start(&state, &next));
                let _ = fs::remove_file(dir(&state).join(CURRENT));
            });
        }
        Ok(serde_json::json!({
            "version": package.version, "running": running, "restart": restart, "supported": cfg!(unix),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(files: &[(&str, &[u8])]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        for (name, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            // `set_path` refuses `..`, which a bad package may have.
            h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            h.set_cksum();
            tar.append(&h, *data).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn reads_packages() {
        let p = read_package(&package(&[
            ("top/setup.sh", b"x"),
            ("top/docs/a/index.html", b"doc"),
            ("top/docs/../../evil", b"x"),
            ("top/packages/corefarm-0.2.0-dev.5.gabc-x86_64-unknown-linux-musl.tar.gz", b"linux"),
            ("top/packages/corefarm-0.2.0-dev.5.gabc-x86_64-pc-windows-msvc.zip", b"windows"),
        ]))
        .unwrap();
        assert_eq!(p.version, "0.2.0-dev.5.gabc");
        assert_eq!(p.archives.len(), 2);
        assert_eq!(p.docs, [(PathBuf::from("a/index.html"), b"doc".to_vec())]);
    }

    #[test]
    fn refuses_other_files() {
        let error = |data: &[u8]| read_package(data).err().unwrap().to_string();
        assert!(error(b"<html>").contains("need a login"));
        assert!(error(&package(&[("top/readme", b"x")])).contains("all-systems"));
        let mixed = package(&[
            ("top/packages/corefarm-0.2.0-x86_64-unknown-linux-musl.tar.gz", b""),
            ("top/packages/corefarm-0.3.0-x86_64-pc-windows-msvc.zip", b""),
        ]);
        assert!(error(&mixed).contains("different versions"));
        for url in ["file:///etc/passwd", "-o/tmp/x", "https://a b"] {
            assert!(fetch(url, Path::new("unused")).is_err(), "{url}");
        }
    }

    #[test]
    fn goes_back_to_the_installed_version() {
        let c = Current { version: "0.3.0".into(), installed: "0.2.0".into(), trial: false };
        assert!(wanted(&c, "0.2.0").is_ok());
        assert!(wanted(&c, "0.4.0").is_err(), "upgraded by hand");
        assert!(wanted(&Current { trial: true, ..c.clone() }, "0.2.0").is_err(), "it failed");

        let d = std::env::temp_dir().join(format!("corefarm-upgrade-{}", std::process::id()));
        fs::create_dir_all(dir(&d.join("s.json"))).unwrap();
        store(&d.join("s.json"), &c).unwrap();
        assert_eq!(load(&d.join("s.json")), Some(c));
        fs::remove_dir_all(&d).unwrap();
    }
}
