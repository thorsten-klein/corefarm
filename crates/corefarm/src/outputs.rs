//! Applies the file system changes of a remote `Exec` job to this machine.
//! `corefarmd` has already checked that every path lies inside the project.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result};
use corefarm_proto::Output;

pub fn write_atomic(path: &Path, data: &[u8], mode: Option<u32>) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".corefarm-tmp.{}", std::process::id()));
    let tmp = Path::new(&tmp);
    fs::write(tmp, data).with_context(|| format!("write {}", tmp.display()))?;
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(tmp, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    fs::rename(tmp, path).with_context(|| format!("rename to {}", path.display()))
}

fn remove(path: &Path) -> Result<()> {
    let r = match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) => Err(e),
    };
    match r {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e).with_context(|| format!("remove {}", path.display())),
        _ => Ok(()),
    }
}

pub fn apply(outputs: Vec<Output>) -> Result<()> {
    for o in outputs {
        match o {
            Output::Deleted { path } => remove(Path::new(&path))?,
            Output::Dir { path, mode } => {
                let p = Path::new(&path);
                if !p.is_dir() {
                    remove(p)?;
                    fs::create_dir_all(p).with_context(|| format!("create {path}"))?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        fs::set_permissions(p, fs::Permissions::from_mode(mode))?;
                    }
                }
                #[cfg(not(unix))]
                let _ = mode;
            }
            Output::File { path, mode, data } => {
                let p = Path::new(&path);
                if fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()) {
                    remove(p)?;
                }
                write_atomic(p, &data.unpack()?, Some(mode))?;
            }
            Output::Symlink { path, target } => {
                let p = Path::new(&path);
                remove(p)?;
                #[cfg(unix)]
                std::os::unix::fs::symlink(&target, p).with_context(|| format!("symlink {path}"))?;
                #[cfg(not(unix))]
                anyhow::bail!("cannot create symlink {path} -> {target} on this platform");
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use corefarm_proto::Blob;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn applies_all_change_kinds() {
        let d = std::env::temp_dir().join(format!("corefarm-outputs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("stale")).unwrap();
        fs::write(d.join("old.o"), b"old").unwrap();
        fs::write(d.join("stale/x"), b"x").unwrap();
        let p = |s: &str| d.join(s).display().to_string();
        apply(vec![
            Output::Deleted { path: p("old.o") },
            Output::Deleted { path: p("stale") },
            Output::Dir { path: p("obj"), mode: 0o755 },
            Output::File { path: p("obj/a.o"), mode: 0o755, data: Blob::pack(&vec![7u8; 5000]) },
            Output::Symlink { path: p("link"), target: "obj/a.o".into() },
            Output::Deleted { path: p("never-existed") },
        ])
        .unwrap();
        assert!(!d.join("old.o").exists());
        assert!(!d.join("stale").exists());
        assert_eq!(fs::read(d.join("obj/a.o")).unwrap(), vec![7u8; 5000]);
        assert_eq!(fs::metadata(d.join("obj/a.o")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read_link(d.join("link")).unwrap(), Path::new("obj/a.o"));
        let _ = fs::remove_dir_all(&d);
    }
}
