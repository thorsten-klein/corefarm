//! The initiator's GCC toolchain in compile mode: its identity (so the
//! daemon picks helpers with the same compiler) and the `-specs=` files a
//! remote compile may use.
//!
//! Probing a compiler costs a few process starts and hashing its binaries,
//! so the result is kept per binary (path, size, modification time) in
//! `~/.cache/corefarm/toolchains` (Windows: `%LOCALAPPDATA%`).

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use corefarm_proto::gcc::{self, GccToolchain};

/// The identity of `program` if it is a GCC (not clang), probed once per binary.
pub fn identify(program: &str) -> Option<(PathBuf, GccToolchain)> {
    if corefarm_proto::compiler_basename(program).to_ascii_lowercase().contains("clang") {
        return None;
    }
    let path = find_program(program)?;
    let cache = cache_file(&path);
    if let Some(c) = cache.as_deref().and_then(read_cached) {
        return c.map(|t| (path, t));
    }
    let probed = gcc::probe(&path).ok();
    if let Some(c) = &cache {
        write_cached(c, probed.as_ref());
    }
    probed.map(|t| (path, t))
}

/// `program` as `execvp` would find it; on Windows also with `.exe`.
pub fn find_program(program: &str) -> Option<PathBuf> {
    let with_exe = |p: PathBuf| -> Option<PathBuf> {
        if p.is_file() {
            return Some(p);
        }
        let exe = p.with_extension("exe");
        (cfg!(windows) && exe.is_file()).then_some(exe)
    };
    if program.contains(['/', '\\']) {
        let p = Path::new(program);
        let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().ok()?.join(p) };
        return with_exe(abs);
    }
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|d| with_exe(d.join(program)))
}

fn cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))?;
    Some(base.join("corefarm").join("toolchains"))
}

/// Cache file for one compiler binary as it is now.
fn cache_file(path: &Path) -> Option<PathBuf> {
    let meta = path.metadata().ok()?;
    let mtime = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
    let key = format!("v1\0{}\0{}\0{mtime}", path.display(), meta.len());
    Some(cache_dir()?.join(blake3::hash(key.as_bytes()).to_hex().as_str()))
}

/// `Some(None)`: cached as "not a GCC".
fn read_cached(file: &Path) -> Option<Option<GccToolchain>> {
    decode(&std::fs::read_to_string(file).ok()?)
}

fn write_cached(file: &Path, t: Option<&GccToolchain>) {
    let Some(dir) = file.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    // Written under a unique name and renamed, so parallel jobs never read half a file.
    let tmp = dir.join(format!(".tmp-{}", std::process::id()));
    if std::fs::write(&tmp, encode(t)).is_ok() && std::fs::rename(&tmp, file).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn encode(t: Option<&GccToolchain>) -> String {
    match t {
        Some(t) => format!(
            "gcc\n{}\n{}\n{}\n{}\n{}\n{}\n",
            t.target,
            t.version,
            t.banner,
            t.fingerprint,
            t.cxx,
            t.drivers.join(" ")
        ),
        None => "none\n".into(),
    }
}

fn decode(text: &str) -> Option<Option<GccToolchain>> {
    let mut l = text.lines();
    match l.next()? {
        "none" => Some(None),
        "gcc" => {
            let mut next = || l.next().map(str::to_owned);
            let t = GccToolchain {
                target: next()?,
                version: next()?,
                banner: next()?,
                fingerprint: next()?,
                cxx: next()? == "true",
                drivers: next()?.split_whitespace().map(str::to_owned).collect(),
            };
            Some(Some(t))
        }
        _ => None,
    }
}

/// Makes every `-specs=` option of a remote compile name a file of the
/// toolchain by its bare name, which the helper's identical toolchain
/// resolves to its own copy. A specs file can run any program, so files
/// from elsewhere (the project, `/tmp`) keep the compile local; the error
/// says why.
pub fn specs_for_remote(driver: &Path, args: &mut [String]) -> Result<(), String> {
    let context: Vec<String> = args.to_vec();
    for a in args.iter_mut() {
        let Some(value) = gcc::specs_value(a) else { continue };
        let name = Path::new(value).file_name().and_then(std::ffi::OsStr::to_str).unwrap_or(value).to_owned();
        let not_ours = || format!("specs file {value} is not part of the toolchain");
        let found = gcc::find_specs(driver, &name, &context).ok_or_else(not_ours)?;
        if !gcc::is_bare_name(value) && !same_file(Path::new(value), &found) {
            return Err(not_ours());
        }
        *a = format!("-specs={name}");
    }
    Ok(())
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_roundtrip() {
        let t = GccToolchain {
            target: "arm-none-eabi".into(),
            version: "12.2.0".into(),
            banner: "(SDK 1.0) 12.2.0".into(),
            fingerprint: "abc".into(),
            cxx: true,
            drivers: vec!["arm-none-eabi-gcc".into()],
        };
        assert_eq!(decode(&encode(Some(&t))), Some(Some(t)));
        assert_eq!(decode(&encode(None)), Some(None));
        assert_eq!(decode("gcc\nshort\n"), None);
        assert_eq!(decode(""), None);
    }

    #[test]
    fn clang_is_not_probed() {
        assert!(identify("clang").is_none());
        assert!(identify("/usr/bin/clang++-17").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn specs_outside_the_toolchain_stay_local() {
        // /bin/sh prints nothing useful for -print-file-name, so nothing is
        // part of "its toolchain".
        let mut args = vec!["-O2".to_string(), "--specs=nano.specs".to_string()];
        let err = specs_for_remote(Path::new("/bin/false"), &mut args).unwrap_err();
        assert_eq!(err, "specs file nano.specs is not part of the toolchain");
        let mut plain = vec!["-O2".to_string()];
        assert!(specs_for_remote(Path::new("/bin/false"), &mut plain).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn host_gcc_specs_resolve() {
        // Every GCC has no file called like this: stays local.
        if find_program("gcc").is_none() {
            return;
        }
        let gcc = find_program("gcc").unwrap();
        let mut args = vec!["-specs=/tmp/corefarm-no-such.specs".to_string()];
        assert!(specs_for_remote(&gcc, &mut args).is_err());
    }
}
