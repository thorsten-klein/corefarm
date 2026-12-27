//! Client of the shared result cache (`corefarm cache serve`).
//!
//! The wrapper asks the server only after a local miss, and uploads after a
//! successful compile unless configured read-only. Every problem — server
//! down, slow, wrong token, garbage reply — counts as a miss: the build must
//! never depend on the shared cache. After a connection problem the server
//! is skipped for a while, so an unreachable host doesn't cost every compile
//! a connect timeout.

use std::io::{BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use corefarm_proto::tls::TlsFiles;
use corefarm_proto::{Conn, Digest, digest_hex};

use crate::cache::RemoteSettings;
use crate::http;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the server is skipped after a connection problem.
const BACKOFF: Duration = Duration::from_secs(30);
/// Largest entry the client downloads.
pub const MAX_ENTRY: u64 = 1 << 30;

/// A parsed `http(s)://host[:port][/prefix]` URL.
#[derive(Debug, PartialEq)]
pub struct Url {
    pub https: bool,
    pub host: String,
    pub port: u16,
    /// Path prefix without trailing slash, for servers behind a reverse proxy.
    pub prefix: String,
}

pub fn parse_url(url: &str) -> Result<Url> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        bail!("{url}: expected http:// or https://");
    };
    let (authority, path) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
    let default_port = if https { 443 } else { 80 };
    // `[::1]:7710` style IPv6 literals keep their brackets for connecting.
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !p.contains(']') => (h, p.parse().with_context(|| format!("{url}: bad port"))?),
        _ => (authority, default_port),
    };
    if host.is_empty() {
        bail!("{url}: no host");
    }
    let prefix = path.trim_end_matches('/');
    let prefix = if prefix.is_empty() { String::new() } else { format!("/{prefix}") };
    Ok(Url { https, host: host.to_owned(), port, prefix })
}

pub struct Remote {
    url: Url,
    token: Option<String>,
    read_only: bool,
    tls: Option<Arc<rustls::ClientConfig>>,
    /// Marks the server as unreachable until its modification time + [`BACKOFF`].
    down_marker: PathBuf,
}

impl Remote {
    /// `cache_dir` holds the back-off marker.
    pub fn new(s: &RemoteSettings, cache_dir: &Path) -> Result<Remote> {
        let url = parse_url(&s.url)?;
        let tls = if url.https {
            let ca = s.ca.as_deref().context("https cache server needs a CA certificate (COREFARM_CACHE_REMOTE_CA)")?;
            Some(match &s.identity {
                Some(dir) => {
                    let files =
                        corefarm_proto::tls::TlsFiles { ca: ca.to_owned(), ..TlsFiles::in_dir(dir, "initiator") };
                    corefarm_proto::tls::client_config(&files)?
                }
                None => corefarm_proto::tls::client_config_no_client_auth(ca)?,
            })
        } else {
            None
        };
        Ok(Remote {
            url,
            token: s.token.clone(),
            read_only: s.read_only,
            tls,
            down_marker: cache_dir.join("remote-down"),
        })
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Whether a recent connection problem says to leave the server alone.
    pub fn backing_off(&self) -> bool {
        let Ok(m) = std::fs::metadata(&self.down_marker) else { return false };
        let since = m.modified().ok().and_then(|t| SystemTime::now().duration_since(t).ok());
        since.is_some_and(|d| d < BACKOFF)
    }

    fn note_down(&self) {
        if let Some(dir) = self.down_marker.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&self.down_marker, b"");
    }

    /// Downloads an entry: `Ok(None)` when the server doesn't have it.
    pub fn get(&self, key: &Digest) -> Result<Option<Vec<u8>>> {
        let (status, body) = self.request("GET", key, &[])?;
        match status {
            200 => Ok(Some(body)),
            404 => Ok(None),
            other => bail!("server answered {other} {}", http::reason(other)),
        }
    }

    /// Uploads an entry.
    pub fn put(&self, key: &Digest, data: &[u8]) -> Result<()> {
        if self.read_only {
            bail!("shared cache is read-only for this client");
        }
        match self.request("PUT", key, data)? {
            (200 | 201, _) => Ok(()),
            (other, _) => bail!("server answered {other} {}", http::reason(other)),
        }
    }

    fn connect(&self) -> Result<Box<dyn Conn>> {
        let addr = (self.url.host.trim_matches(['[', ']']), self.url.port)
            .to_socket_addrs()?
            .next()
            .with_context(|| format!("cannot resolve {}", self.url.host))?;
        let s = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
        s.set_nodelay(true)?;
        s.set_read_timeout(Some(IO_TIMEOUT))?;
        s.set_write_timeout(Some(IO_TIMEOUT))?;
        Ok(match &self.tls {
            Some(cfg) => Box::new(corefarm_proto::tls::connect(cfg, s)?),
            None => Box::new(s),
        })
    }

    /// One request on a fresh connection. Connection problems start the back-off.
    fn request(&self, method: &str, key: &Digest, body: &[u8]) -> Result<(u16, Vec<u8>)> {
        let conn = self.connect().inspect_err(|_| self.note_down())?;
        let r = self.exchange(conn, method, key, body);
        if r.is_err() {
            self.note_down();
        }
        r
    }

    fn exchange(&self, mut conn: Box<dyn Conn>, method: &str, key: &Digest, body: &[u8]) -> Result<(u16, Vec<u8>)> {
        let head = request_head(&self.url, method, key, self.token.as_deref(), body.len());
        conn.write_all(head.as_bytes())?;
        conn.write_all(body)?;
        conn.flush()?;
        let mut r = BufReader::new(conn);
        let reply = http::read_head(&mut r)?;
        let status = reply.status()?;
        let body = match reply.content_length()? {
            Some(len) => http::read_body(&mut r, len, MAX_ENTRY)?,
            None => Vec::new(),
        };
        Ok((status, body))
    }
}

fn request_head(url: &Url, method: &str, key: &Digest, token: Option<&str>, len: usize) -> String {
    let mut head = format!(
        "{method} {}/v1/{} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\nContent-Length: {len}\r\n",
        url.prefix,
        digest_hex(key),
        url.host,
        url.port
    );
    if let Some(t) = token {
        head.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    head.push_str("\r\n");
    head
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let u = parse_url("http://cache:7710").unwrap();
        assert_eq!(u, Url { https: false, host: "cache".into(), port: 7710, prefix: String::new() });
        let u = parse_url("https://cache.example.com/corefarm/").unwrap();
        assert_eq!((u.https, u.port, u.prefix.as_str()), (true, 443, "/corefarm"));
        assert_eq!(parse_url("http://[::1]:99").unwrap().host, "[::1]");
        assert_eq!(parse_url("http://[::1]").unwrap().port, 80);
        assert!(parse_url("ftp://x").is_err());
        assert!(parse_url("http://:80").is_err());
        assert!(parse_url("http://x:port").is_err());
    }

    #[test]
    fn request_heads_carry_key_and_token() {
        let url = parse_url("http://c:1/p").unwrap();
        let key = [0xabu8; 32];
        let head = request_head(&url, "PUT", &key, Some("t0k"), 5);
        assert!(head.starts_with(&format!("PUT /p/v1/{} HTTP/1.1\r\n", "ab".repeat(32))));
        assert!(head.contains("Authorization: Bearer t0k\r\n"));
        assert!(head.contains("Content-Length: 5\r\n"));
        assert!(!request_head(&url, "GET", &key, None, 0).contains("Authorization"));
    }

    fn settings(url: &str, read_only: bool) -> RemoteSettings {
        RemoteSettings { url: url.into(), token: None, read_only, ca: None, identity: None }
    }

    #[test]
    fn read_only_never_uploads() {
        let dir = std::env::temp_dir().join(format!("corefarm-remote-ro-{}", std::process::id()));
        // Nothing listens on port 9 of the test machine; a read-only client
        // must refuse before even trying.
        let r = Remote::new(&settings("http://127.0.0.1:9", true), &dir).unwrap();
        let err = r.put(&[0; 32], b"x").unwrap_err();
        assert!(err.to_string().contains("read-only"), "{err}");
        assert!(!r.backing_off(), "no connection was attempted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreachable_server_backs_off() {
        let dir = std::env::temp_dir().join(format!("corefarm-remote-down-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let r = Remote::new(&settings(&format!("http://127.0.0.1:{port}"), false), &dir).unwrap();
        assert!(!r.backing_off());
        assert!(r.get(&[0; 32]).is_err());
        assert!(r.backing_off());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn https_needs_a_ca() {
        assert!(Remote::new(&settings("https://c:1", false), Path::new("/nonexistent")).is_err());
    }
}
