//! Transport of the local control endpoint (see `local.rs`).
//!
//! - Unix: a socket file with mode 0600, so only the helper's own user (and
//!   root) can connect. It is created under a temporary name and renamed
//!   into place, so it is never reachable with looser permissions.
//! - Windows: a TCP listener on loopback plus a file with its address and a
//!   random token. Anyone on the machine can connect to loopback, so every
//!   request must carry the token, and only users who can read the file (the
//!   helper's work directory) can control the helper.

use std::path::{Path, PathBuf};

use anyhow::Result;
#[cfg(unix)]
use anyhow::{Context, bail};
use corefarm_proto::Conn;

/// The endpoint's file name inside the helper's work directory.
pub fn default_path(workdir: &Path) -> PathBuf {
    workdir.join(if cfg!(windows) { "control.addr" } else { "control.sock" })
}

/// Where the helper installed as a system service puts its endpoint, so
/// `corefarm-helper status` finds it without options.
pub fn system_path() -> PathBuf {
    if cfg!(windows) {
        let base = std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| "C:\\ProgramData".into());
        base.join("corefarm").join("helper").join("control.addr")
    } else {
        PathBuf::from("/run/corefarm-helper/control.sock")
    }
}

/// A random hex token with 256 bits from the standard library's randomly
/// keyed hasher, which the OS seeds; avoids a dependency for one secret.
/// Only Windows uses tokens; the tests run everywhere.
#[cfg_attr(unix, allow(dead_code))]
pub fn random_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    (0..4u64)
        .map(|i| {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u64(i);
            h.write_u128(nanos);
            h.write_u32(std::process::id());
            format!("{:016x}", h.finish())
        })
        .collect()
}

/// Compares tokens in time independent of where they differ.
pub fn same_token(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(unix)]
mod imp {
    use super::{Conn, Context, Path, Result, bail};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    pub struct Listener(UnixListener);

    /// Binds the socket at `path`; returns the token requests must carry
    /// (empty: file permissions protect the socket).
    pub fn bind(path: &Path) -> Result<(Listener, String)> {
        if path.exists() {
            if UnixStream::connect(path).is_ok() {
                bail!("another helper is using {}", path.display());
            }
            // Left over from a helper that didn't shut down cleanly.
            fs::remove_file(path).with_context(|| format!("remove stale {}", path.display()))?;
        }
        let tmp = path.with_file_name(format!(".control-{}.sock", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let listener = UnixListener::bind(&tmp).with_context(|| format!("bind {}", tmp.display()))?;
        let placed = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).and_then(|()| fs::rename(&tmp, path));
        if let Err(e) = placed {
            let _ = fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("create {}", path.display()));
        }
        Ok((Listener(listener), String::new()))
    }

    pub fn accept(l: &Listener) -> std::io::Result<Box<dyn Conn>> {
        let (s, _) = l.0.accept()?;
        s.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
        Ok(Box::new(s))
    }

    pub fn connect(path: &Path) -> Result<(Box<dyn Conn>, String)> {
        let s = UnixStream::connect(path).with_context(|| format!("connect to {}", path.display()))?;
        s.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
        Ok((Box::new(s), String::new()))
    }
}

#[cfg(not(unix))]
mod imp {
    use super::{Conn, Path, Result, random_token};
    use anyhow::Context;
    use std::fs;
    use std::net::{TcpListener, TcpStream};
    use std::time::Duration;

    pub struct Listener(TcpListener);

    /// Listens on loopback and writes `ADDR\nTOKEN\n` to `path`.
    pub fn bind(path: &Path) -> Result<(Listener, String)> {
        let listener = TcpListener::bind("127.0.0.1:0").context("bind control endpoint")?;
        let token = random_token();
        let tmp = path.with_extension("addr.tmp");
        fs::write(&tmp, format!("{}\n{token}\n", listener.local_addr()?))
            .and_then(|()| fs::rename(&tmp, path))
            .with_context(|| format!("write {}", path.display()))?;
        Ok((Listener(listener), token))
    }

    pub fn accept(l: &Listener) -> std::io::Result<Box<dyn Conn>> {
        let (s, _) = l.0.accept()?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        Ok(Box::new(s))
    }

    pub fn connect(path: &Path) -> Result<(Box<dyn Conn>, String)> {
        let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let mut lines = text.lines();
        let (Some(addr), Some(token)) = (lines.next(), lines.next()) else {
            anyhow::bail!("{} is incomplete", path.display());
        };
        let addr = addr.parse().with_context(|| format!("bad address in {}", path.display()))?;
        let s = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .with_context(|| format!("connect to {addr} (from {})", path.display()))?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        Ok((Box::new(s), token.to_owned()))
    }
}

pub use imp::{accept, bind, connect};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens() {
        let (a, b) = (random_token(), random_token());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert!(same_token(&a, &a.clone()));
        assert!(!same_token(&a, &b));
        assert!(!same_token(&a, &a[..63]));
        assert!(!same_token("", "x"));
    }
}
