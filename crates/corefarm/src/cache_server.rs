//! `corefarm cache serve`: the shared result cache.
//!
//! Stores the same entries as the local cache, under the same keys, in a
//! directory with the same layout and least-recently-used eviction. The
//! server doesn't look inside entries: computing keys stays with the
//! clients, which know the compiler and the preprocessed source.
//!
//! ```text
//! GET  /v1/<key>   200 + entry, or 404
//! HEAD /v1/<key>   same, without the body
//! PUT  /v1/<key>   store an entry (201)
//! GET  /health     200, no token needed (for monitoring)
//! ```
//!
//! Access is controlled by bearer tokens: one set may read, another may read
//! and write. Typically developers get a read token and CI a write token, so
//! only builds from a trusted pipeline land in the cache everybody uses.

use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use corefarm_proto::{Conn, digest_hex};

use crate::cache::{self, Cache, Settings};
use crate::http::{self, Head};

pub const USAGE: &str = "\
usage: corefarm cache serve --listen ADDR --dir DIR [OPTIONS]

  --listen ADDR            address to listen on (e.g. 0.0.0.0:7710)
  --dir DIR                where entries are stored
  --max-size MB            size limit; least recently used entries go first (default: 5120)
  --tls DIR                serve HTTPS with DIR/helper.pem and DIR/helper.key (corefarmd gen-certs);
                           clients verify it against DIR/ca.pem
  --read-token-file FILE   tokens (one per line) that may download; without it anyone may
  --write-token-file FILE  tokens (one per line) that may upload and download; without it
                           nobody can upload";

/// Connections served at the same time; more get 503.
const MAX_CONNECTIONS: usize = 256;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest entry accepted, also bounded by the cache size.
const MAX_ENTRY: u64 = 1 << 30;

/// Accepted bearer tokens.
#[derive(Debug, Default)]
pub struct Tokens {
    /// `None`: reading needs no token.
    pub read: Option<Vec<String>>,
    /// Empty: nobody can write.
    pub write: Vec<String>,
}

/// Compares without an early exit, so response times don't reveal how much
/// of a guessed token was right.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn listed(list: &[String], token: &str) -> bool {
    // No `any()`: check every token, for the same reason as in `same`.
    list.iter().fold(false, |found, t| found | same(t, token))
}

impl Tokens {
    /// Status code refusing the request, or `None` to allow it.
    pub fn check(&self, write: bool, token: Option<&str>) -> Option<u16> {
        let may_write = token.is_some_and(|t| listed(&self.write, t));
        if write {
            return match token {
                _ if may_write => None,
                _ if self.write.is_empty() => Some(403),
                // Authenticated, but only for reading.
                Some(t) if self.read.as_deref().is_some_and(|r| listed(r, t)) => Some(403),
                _ => Some(401),
            };
        }
        match &self.read {
            None => None,
            Some(r) if may_write || token.is_some_and(|t| listed(r, t)) => None,
            Some(_) => Some(401),
        }
    }
}

/// Reads a token file: one token per line, `#` comments allowed. Several
/// tokens let a token be rotated without a flag day.
fn read_tokens(path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let tokens: Vec<String> =
        text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from).collect();
    if tokens.is_empty() {
        bail!("{}: no token in file", path.display());
    }
    Ok(tokens)
}

pub struct Server {
    cache: Cache,
    tokens: Tokens,
    max_entry: u64,
}

/// What a request gets back.
#[derive(Debug, PartialEq)]
pub struct Reply {
    pub status: u16,
    /// Announced body length; differs from `body.len()` only for `HEAD`.
    pub len: u64,
    pub body: Vec<u8>,
}

fn reply(status: u16) -> Reply {
    Reply { status, len: 0, body: Vec::new() }
}

fn with_body(body: Vec<u8>) -> Reply {
    Reply { status: 200, len: body.len() as u64, body }
}

impl Server {
    pub fn new(dir: PathBuf, max_bytes: u64, tokens: Tokens) -> Server {
        Server {
            cache: Cache::new(Settings { dir, max_bytes, remote: None }),
            tokens,
            max_entry: MAX_ENTRY.min(max_bytes),
        }
    }

    /// Answers one request whose head was read; the body (if any) follows in `body`.
    pub fn respond(&self, head: &Head, body: &mut dyn BufRead) -> Reply {
        let Ok((method, path)) = head.request_line() else { return reply(400) };
        if path == "/health" && matches!(method, "GET" | "HEAD") {
            return with_body(b"ok\n".to_vec());
        }
        let Some(hex) = path.strip_prefix("/v1/") else { return reply(404) };
        let Some(key) = cache::parse_key(hex) else { return reply(400) };
        let write = match method {
            "GET" | "HEAD" => false,
            "PUT" => true,
            _ => return reply(405),
        };
        if let Some(status) = self.tokens.check(write, head.bearer()) {
            if write {
                self.discard_body(head, body);
            }
            return reply(status);
        }
        match method {
            "GET" => self.cache.get_raw(&key).map_or_else(|| reply(404), with_body),
            // A HEAD reply carries the length of the body it doesn't send.
            "HEAD" => self.cache.len_of(&key).map_or_else(|| reply(404), |len| Reply { len, ..reply(200) }),
            _ => self.store(head, &key, body),
        }
    }

    /// Reads and drops the body of a refused upload. Closing a connection
    /// with unread data makes the kernel reset it, and the client would see
    /// a broken connection instead of the status code.
    fn discard_body(&self, head: &Head, body: &mut dyn BufRead) {
        if let Ok(Some(len)) = head.content_length() {
            if len <= self.max_entry {
                let _ = std::io::copy(&mut std::io::Read::take(body, len), &mut std::io::sink());
            }
        }
    }

    fn store(&self, head: &Head, key: &corefarm_proto::Digest, body: &mut dyn BufRead) -> Reply {
        let len = match head.content_length() {
            Ok(Some(len)) => len,
            Ok(None) => return reply(411),
            Err(_) => return reply(400),
        };
        if len > self.max_entry {
            return reply(413);
        }
        let Ok(data) = http::read_body(body, len, self.max_entry) else { return reply(400) };
        match self.cache.put_raw(key, &data) {
            Ok(()) => reply(201),
            Err(e) => {
                eprintln!("[corefarm cache] store {}: {e:#}", digest_hex(key));
                reply(500)
            }
        }
    }

    /// Serves one connection: a single request, then close.
    fn serve(&self, conn: Box<dyn Conn>, peer: &str) -> Result<()> {
        let mut r = BufReader::new(conn);
        let head = match http::read_head(&mut r) {
            Ok(h) => h,
            Err(e) => {
                let _ = http::write_response(r.get_mut(), 400, 0, b"");
                return Err(e);
            }
        };
        let rep = self.respond(&head, &mut r);
        eprintln!("[corefarm cache] {peer} {} {} {}", short(&head.start), rep.status, rep.len);
        http::write_response(r.get_mut(), rep.status, rep.len, &rep.body)
    }
}

/// The request line with the key shortened, for the log.
fn short(start: &str) -> String {
    let mut parts = start.split(' ');
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();
    let path = match path.strip_prefix("/v1/") {
        Some(hex) if hex.len() > 16 => format!("/v1/{}...", &hex[..16]),
        _ => path.to_owned(),
    };
    format!("{method} {path}")
}

struct Options {
    listen: String,
    dir: PathBuf,
    max_mb: u64,
    tls: Option<PathBuf>,
    read_tokens: Option<PathBuf>,
    write_tokens: Option<PathBuf>,
}

fn parse_args(args: &[OsString]) -> Result<Options> {
    let args: Vec<String> =
        args.iter().map(|a| a.to_str().map(String::from)).collect::<Option<_>>().context("non-UTF-8 argument")?;
    let (mut listen, mut dir, mut max_mb) = (None, None, cache::DEFAULT_SIZE_MB);
    let (mut tls, mut read_tokens, mut write_tokens) = (None, None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().cloned().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--listen" => listen = Some(value()?),
            "--dir" => dir = Some(PathBuf::from(value()?)),
            "--max-size" => max_mb = value()?.parse().context("--max-size")?,
            "--tls" => tls = Some(PathBuf::from(value()?)),
            "--read-token-file" => read_tokens = Some(PathBuf::from(value()?)),
            "--write-token-file" => write_tokens = Some(PathBuf::from(value()?)),
            other => bail!("unknown argument {other}\n{USAGE}"),
        }
    }
    Ok(Options {
        listen: listen.context("--listen is required")?,
        dir: dir.context("--dir is required")?,
        max_mb,
        tls,
        read_tokens,
        write_tokens,
    })
}

pub fn main(args: &[OsString]) -> i32 {
    if args.first().is_some_and(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return 0;
    }
    match run(args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("corefarm cache serve: {e:#}");
            2
        }
    }
}

fn run(args: &[OsString]) -> Result<()> {
    let o = parse_args(args)?;
    let tokens = Tokens {
        read: o.read_tokens.as_deref().map(read_tokens).transpose()?,
        write: o.write_tokens.as_deref().map(read_tokens).transpose()?.unwrap_or_default(),
    };
    let tls = match &o.tls {
        Some(d) => {
            Some(corefarm_proto::tls::server_config_no_client_auth(&d.join("helper.pem"), &d.join("helper.key"))?)
        }
        None => None,
    };
    std::fs::create_dir_all(&o.dir).with_context(|| format!("create {}", o.dir.display()))?;
    let listener = TcpListener::bind(&o.listen).with_context(|| format!("listen on {}", o.listen))?;
    eprintln!(
        "[corefarm cache] listening on {} (dir: {}, max: {} MiB, tls: {}, reads: {}, writes: {})",
        listener.local_addr()?,
        o.dir.display(),
        o.max_mb,
        if tls.is_some() { "yes" } else { "no" },
        if tokens.read.is_some() { "token" } else { "anyone" },
        if tokens.write.is_empty() { "nobody" } else { "token" },
    );
    let server = Arc::new(Server::new(o.dir, o.max_mb * 1024 * 1024, tokens));
    let active = Arc::new(AtomicUsize::new(0));
    for conn in listener.incoming() {
        match conn {
            Ok(sock) => spawn_connection(&server, &active, tls.clone(), sock),
            Err(e) => eprintln!("[corefarm cache] accept: {e}"),
        }
    }
    Ok(())
}

/// Decrements the connection count when a connection thread ends, however it ends.
struct Active(Arc<AtomicUsize>);

impl Drop for Active {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn spawn_connection(
    server: &Arc<Server>,
    active: &Arc<AtomicUsize>,
    tls: Option<Arc<rustls::ServerConfig>>,
    mut sock: TcpStream,
) {
    let peer = sock.peer_addr().map(|a| a.to_string()).unwrap_or_default();
    let _ = sock.set_read_timeout(Some(IO_TIMEOUT));
    let _ = sock.set_write_timeout(Some(IO_TIMEOUT));
    if active.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
        active.fetch_sub(1, Ordering::Relaxed);
        // Plain text even on a TLS port: the client sees a failed
        // handshake, which it treats as a miss like any other error.
        let _ = http::write_response(&mut sock, 503, 0, b"");
        return;
    }
    let guard = Active(Arc::clone(active));
    let server = Arc::clone(server);
    std::thread::spawn(move || {
        let _guard = guard;
        let conn: Box<dyn Conn> = match &tls {
            Some(cfg) => match corefarm_proto::tls::accept(cfg, sock) {
                Ok(s) => Box::new(s),
                Err(e) => return eprintln!("[corefarm cache] {peer}: {e:#}"),
            },
            None => Box::new(sock),
        };
        if let Err(e) = server.serve(conn, &peer) {
            eprintln!("[corefarm cache] {peer}: {e:#}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(read: Option<&[&str]>, write: &[&str]) -> Tokens {
        let v = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        Tokens { read: read.map(v), write: v(write) }
    }

    #[test]
    fn token_rules() {
        let t = tokens(Some(&["dev"]), &["ci"]);
        assert_eq!(t.check(false, Some("dev")), None);
        assert_eq!(t.check(false, Some("ci")), None, "writers may read");
        assert_eq!(t.check(false, None), Some(401));
        assert_eq!(t.check(false, Some("devX")), Some(401));
        assert_eq!(t.check(true, Some("ci")), None);
        assert_eq!(t.check(true, Some("dev")), Some(403), "read token can't write");
        assert_eq!(t.check(true, None), Some(401));
        assert_eq!(t.check(true, Some("guess")), Some(401));

        let open_reads = tokens(None, &["ci"]);
        assert_eq!(open_reads.check(false, None), None);
        assert_eq!(open_reads.check(true, None), Some(401));

        let no_writers = tokens(None, &[]);
        assert_eq!(no_writers.check(true, Some("anything")), Some(403));
    }

    #[test]
    fn token_files() {
        let f = std::env::temp_dir().join(format!("corefarm-tokens-{}", std::process::id()));
        std::fs::write(&f, "# CI\n  new-token \n\nold-token\n").unwrap();
        assert_eq!(read_tokens(&f).unwrap(), ["new-token", "old-token"]);
        std::fs::write(&f, "# nothing\n").unwrap();
        assert!(read_tokens(&f).is_err());
        let _ = std::fs::remove_file(&f);
    }

    fn request(server: &Server, text: &str) -> Reply {
        let mut r = text.as_bytes();
        let head = http::read_head(&mut r).unwrap();
        server.respond(&head, &mut r)
    }

    #[test]
    fn get_put_head_roundtrip() {
        let dir = std::env::temp_dir().join(format!("corefarm-serve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let server = Server::new(dir.clone(), 1 << 20, tokens(Some(&["r"]), &["w"]));
        let key = "ab".repeat(32);
        let get = format!("GET /v1/{key} HTTP/1.1\r\nAuthorization: Bearer r\r\n\r\n");
        assert_eq!(request(&server, &get).status, 404);

        let put = |tok: &str| {
            format!("PUT /v1/{key} HTTP/1.1\r\nAuthorization: Bearer {tok}\r\nContent-Length: 5\r\n\r\nhello")
        };
        assert_eq!(request(&server, &put("r")).status, 403);
        assert_eq!(request(&server, &put("w")).status, 201);
        assert_eq!(request(&server, &get), with_body(b"hello".to_vec()));
        let head = format!("HEAD /v1/{key} HTTP/1.1\r\nAuthorization: Bearer r\r\n\r\n");
        assert_eq!(request(&server, &head), Reply { status: 200, len: 5, body: Vec::new() });
        assert_eq!(request(&server, &format!("GET /v1/{key} HTTP/1.1\r\n\r\n")).status, 401);

        // Bad keys, methods, lengths.
        assert_eq!(request(&server, "GET /v1/../x HTTP/1.1\r\n\r\n").status, 400);
        assert_eq!(request(&server, &format!("DELETE /v1/{key} HTTP/1.1\r\n\r\n")).status, 405);
        assert_eq!(request(&server, "GET /other HTTP/1.1\r\n\r\n").status, 404);
        assert_eq!(request(&server, "GET /health HTTP/1.1\r\n\r\n").status, 200);
        let no_len = format!("PUT /v1/{key} HTTP/1.1\r\nAuthorization: Bearer w\r\n\r\n");
        assert_eq!(request(&server, &no_len).status, 411);
        let big = format!("PUT /v1/{key} HTTP/1.1\r\nAuthorization: Bearer w\r\nContent-Length: {}\r\n\r\n", 2 << 20);
        assert_eq!(request(&server, &big).status, 413);
        let short_body = format!("PUT /v1/{key} HTTP/1.1\r\nAuthorization: Bearer w\r\nContent-Length: 9\r\n\r\nabc");
        assert_eq!(request(&server, &short_body).status, 400);
        assert_eq!(request(&server, &get).body, b"hello", "failed upload left the entry alone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_and_server_over_tcp() {
        use crate::cache::RemoteSettings;
        use crate::remote::Remote;
        let dir = std::env::temp_dir().join(format!("corefarm-serve-tcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let server = Arc::new(Server::new(dir.join("srv"), 1 << 20, tokens(None, &["w"])));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let active = Arc::new(AtomicUsize::new(0));
        std::thread::spawn(move || {
            for sock in listener.incoming().flatten() {
                spawn_connection(&server, &active, None, sock);
            }
        });
        let client = |token: Option<&str>| {
            let s = RemoteSettings { url: url.clone(), token: token.map(String::from), read_only: false, ca: None };
            Remote::new(&s, &dir.join("client")).unwrap()
        };
        let key = [7u8; 32];
        let writer = client(Some("w"));
        assert_eq!(writer.get(&key).unwrap(), None);
        writer.put(&key, b"entry").unwrap();
        let reader = client(None);
        assert_eq!(reader.get(&key).unwrap().as_deref(), Some(&b"entry"[..]));
        assert!(reader.put(&key, b"poison").is_err(), "anonymous uploads are refused");
        assert_eq!(reader.get(&key).unwrap().as_deref(), Some(&b"entry"[..]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_lines_shorten_keys() {
        assert_eq!(short(&format!("GET /v1/{} HTTP/1.1", "a".repeat(64))), "GET /v1/aaaaaaaaaaaaaaaa...");
        assert_eq!(short("GET /health HTTP/1.1"), "GET /health");
    }

    #[test]
    fn arguments() {
        let a = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        let o = parse_args(&a(&["--listen", "0:1", "--dir", "/d", "--max-size", "10"])).unwrap();
        assert_eq!((o.listen.as_str(), o.max_mb), ("0:1", 10));
        assert!(parse_args(&a(&["--dir", "/d"])).is_err());
        assert!(parse_args(&a(&["--listen", "x", "--dir", "/d", "--bogus"])).is_err());
    }
}
