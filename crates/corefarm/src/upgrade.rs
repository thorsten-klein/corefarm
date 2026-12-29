//! `corefarm upgrade FILE`: replaces the programs of this installation with the
//! ones of a downloaded package.
//!
//! The setup script in the package does the work (`setup.sh --upgrade`,
//! `setup.ps1 -Upgrade`), so a new version knows itself how to be installed.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

const USAGE: &str = "\
usage: corefarm upgrade FILE

Replaces the programs of this installation with the ones in FILE and restarts its services.
Settings, certificates and state are kept.

FILE is a downloaded package: corefarm-VERSION-all-systems.tar.gz, or the one for this system.
Run it as your own user; it asks for administrator rights if it needs them.";

const SCRIPT: &str = if cfg!(windows) { "setup.ps1" } else { "setup.sh" };

pub fn main(args: &[OsString]) -> i32 {
    let file = match args {
        [a] if a == "-h" || a == "--help" => {
            println!("{USAGE}");
            return 0;
        }
        [file] if !file.to_string_lossy().starts_with('-') => Path::new(file),
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    match run(file) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("corefarm upgrade: {e:#}");
            1
        }
    }
}

fn run(file: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("find the installation")?;
    let dir = exe.parent().context("find the installation")?;
    if dir == Path::new("/usr/bin") {
        bail!("this corefarm is from a .deb or .rpm package, which are not made anymore; remove it and use setup.sh");
    }
    let file = std::path::absolute(file)?;
    if !file.is_file() {
        bail!("{} is not a file", file.display());
    }
    let temp = TempDir::new()?;
    unpack(&file, &temp.0)?;
    let script = find_script(&temp.0).with_context(|| format!("{} is no corefarm package", file.display()))?;
    let text = fs::read_to_string(&script).with_context(|| format!("read {}", script.display()))?;
    if !text.to_lowercase().contains("$upgrade") {
        bail!("this package is too old for `corefarm upgrade`; unpack it and run its setup script");
    }
    let status = setup(&script, dir).status().with_context(|| format!("run {SCRIPT}"))?;
    if !status.success() {
        bail!("the setup script failed ({status})");
    }
    crate::init::stop_old_daemon();
    Ok(())
}

fn setup(script: &Path, dir: &Path) -> Command {
    let mut cmd;
    if cfg!(windows) {
        cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]).arg(script);
        cmd.args(["-Upgrade", "-InstallDir"]).arg(dir);
    } else {
        cmd = Command::new("sh");
        cmd.arg(script).args(["--upgrade", "--prefix"]).arg(dir);
    }
    cmd
}

fn unpack(file: &Path, to: &Path) -> Result<()> {
    // Windows has its own tar, which reads zip files, too. Another one in PATH may not.
    let system = std::env::var_os("SystemRoot").map(|r| PathBuf::from(r).join("System32").join("tar.exe"));
    let tar = system.filter(|t| cfg!(windows) && t.is_file()).unwrap_or_else(|| "tar".into());
    let status = Command::new(tar).arg("-xf").arg(file).arg("-C").arg(to).status().context("run tar")?;
    if !status.success() {
        bail!("can't unpack {}", file.display());
    }
    Ok(())
}

/// The setup script in the only directory of an unpacked package.
fn find_script(dir: &Path) -> Option<PathBuf> {
    let mut entries = fs::read_dir(dir).ok()?.flatten();
    let script = entries.next()?.path().join(SCRIPT);
    (entries.next().is_none() && script.is_file()).then_some(script)
}

/// Deleted at the end. Only this user can write to it: the script in it may run
/// as administrator.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<TempDir> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!("corefarm-upgrade-{}-{now}", std::process::id()));
        #[cfg(unix)]
        let created = std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700).create(&path);
        // Windows: the temporary directory is private to the user.
        #[cfg(not(unix))]
        let created = fs::create_dir(&path);
        created.with_context(|| format!("create {}", path.display()))?;
        Ok(TempDir(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_script_in_the_only_directory() {
        let temp = TempDir::new().unwrap();
        assert_eq!(find_script(&temp.0), None);
        let package = temp.0.join("corefarm-1.0.0-all-systems");
        fs::create_dir(&package).unwrap();
        assert_eq!(find_script(&temp.0), None);
        fs::write(package.join(SCRIPT), "").unwrap();
        assert_eq!(find_script(&temp.0), Some(package.join(SCRIPT)));
        fs::write(temp.0.join("other"), "").unwrap();
        assert_eq!(find_script(&temp.0), None);
    }

    #[test]
    fn refuses_other_files() {
        assert!(run(Path::new("/nonexistent.tar.gz")).unwrap_err().to_string().contains("is not a file"));
    }
}
