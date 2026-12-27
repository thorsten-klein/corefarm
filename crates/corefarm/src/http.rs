//! Just enough HTTP/1.1 for the shared result cache.
//!
//! One request per connection (`Connection: close`) and bodies with a
//! `Content-Length` only. Both ends are corefarm, so there is no need for
//! chunked encoding, pipelining or keep-alive; a reverse proxy in between
//! speaks this subset as well.

use std::io::{BufRead, Read, Write};

use anyhow::{Context, Result, bail};

/// Longest accepted request or response head (start line plus headers).
pub const MAX_HEAD: usize = 16 * 1024;

/// Start line and headers of a request or response.
#[derive(Debug, Default, PartialEq)]
pub struct Head {
    pub start: String,
    pub headers: Vec<(String, String)>,
}

impl Head {
    /// First header with this name (names are case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// `Content-Length`, if present.
    pub fn content_length(&self) -> Result<Option<u64>> {
        match self.header("content-length") {
            None => Ok(None),
            Some(v) => Ok(Some(v.trim().parse().with_context(|| format!("bad Content-Length {v:?}"))?)),
        }
    }

    /// The token of an `Authorization: Bearer <token>` header.
    pub fn bearer(&self) -> Option<&str> {
        let v = self.header("authorization")?.trim();
        let (scheme, token) = v.split_once(' ')?;
        scheme.eq_ignore_ascii_case("bearer").then(|| token.trim()).filter(|t| !t.is_empty())
    }

    /// `(method, path)` of a request line `METHOD /path HTTP/1.x`.
    pub fn request_line(&self) -> Result<(&str, &str)> {
        let mut parts = self.start.split(' ');
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(m), Some(p), Some(v), None) if v.starts_with("HTTP/1.") && !m.is_empty() => Ok((m, p)),
            _ => bail!("bad request line {:?}", self.start),
        }
    }

    /// Status code of a response line `HTTP/1.x 200 OK`.
    pub fn status(&self) -> Result<u16> {
        let mut parts = self.start.splitn(3, ' ');
        match (parts.next(), parts.next()) {
            (Some(v), Some(code)) if v.starts_with("HTTP/1.") => {
                code.parse().with_context(|| format!("bad status line {:?}", self.start))
            }
            _ => bail!("bad status line {:?}", self.start),
        }
    }
}

/// Reads a head up to and including the empty line that ends it.
pub fn read_head(r: &mut impl BufRead) -> Result<Head> {
    let mut head = Head::default();
    let mut total = 0;
    loop {
        let mut line = Vec::new();
        let n = r.by_ref().take((MAX_HEAD - total + 1) as u64).read_until(b'\n', &mut line)?;
        total += n;
        if total > MAX_HEAD {
            bail!("HTTP head larger than {MAX_HEAD} bytes");
        }
        if n == 0 || line.last() != Some(&b'\n') {
            bail!("connection closed in the middle of an HTTP head");
        }
        let line = std::str::from_utf8(&line).context("non-UTF-8 HTTP head")?.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if head.start.is_empty() {
                bail!("empty HTTP head");
            }
            return Ok(head);
        }
        if head.start.is_empty() {
            head.start = line.to_owned();
        } else {
            let (name, value) = line.split_once(':').with_context(|| format!("bad header line {line:?}"))?;
            head.headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
}

/// Reads exactly `len` body bytes, refusing more than `limit`.
pub fn read_body(r: &mut (impl Read + ?Sized), len: u64, limit: u64) -> Result<Vec<u8>> {
    if len > limit {
        bail!("body of {len} bytes exceeds the limit of {limit}");
    }
    let mut body = Vec::with_capacity(len as usize);
    r.take(len).read_to_end(&mut body)?;
    if (body.len() as u64) < len {
        bail!("connection closed after {} of {len} body bytes", body.len());
    }
    Ok(body)
}

/// Reason phrase for the status codes the cache uses.
pub fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Content Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}

/// Writes a complete response announcing a body of `len` bytes. `body` is
/// either that body or, answering `HEAD`, empty.
pub fn write_response(w: &mut impl Write, status: u16, len: u64, body: &[u8]) -> Result<()> {
    let mut out = format!("HTTP/1.1 {status} {}\r\nContent-Length: {len}\r\nConnection: close\r\n", reason(status));
    if status == 401 {
        out.push_str("WWW-Authenticate: Bearer\r\n");
    }
    out.push_str("\r\n");
    let mut buf = out.into_bytes();
    buf.extend_from_slice(body);
    w.write_all(&buf)?;
    w.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(text: &str) -> Result<Head> {
        read_head(&mut text.as_bytes())
    }

    #[test]
    fn parses_requests() {
        let h =
            head("PUT /v1/ab HTTP/1.1\r\nHost: x\r\ncontent-length: 12\r\nAuthorization: Bearer  s3cret \r\n\r\nbody")
                .unwrap();
        assert_eq!(h.request_line().unwrap(), ("PUT", "/v1/ab"));
        assert_eq!(h.content_length().unwrap(), Some(12));
        assert_eq!(h.bearer(), Some("s3cret"));
        assert_eq!(h.header("HOST"), Some("x"));
        // Bare LF line ends are accepted too.
        let h = head("GET / HTTP/1.0\nauthorization: basic abc\n\n").unwrap();
        assert_eq!(h.bearer(), None);
        assert_eq!(h.content_length().unwrap(), None);
    }

    #[test]
    fn rejects_malformed_heads() {
        assert!(head("GET / HTTP/1.1\r\nHost: x\r\n").is_err(), "unterminated");
        assert!(head("\r\n").is_err());
        assert!(head("GET / HTTP/1.1\r\nno colon\r\n\r\n").is_err());
        assert!(head("GET /\r\n\r\n").unwrap().request_line().is_err());
        assert!(head("GET / SPDY/3\r\n\r\n").unwrap().request_line().is_err());
        assert!(head("GET / HTTP/1.1\r\nContent-Length: -1\r\n\r\n").unwrap().content_length().is_err());
        let huge = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(MAX_HEAD));
        assert!(head(&huge).is_err());
    }

    #[test]
    fn parses_responses_and_bodies() {
        let mut r = "HTTP/1.1 404 Not Found\r\nContent-Length: 3\r\n\r\nabcdef".as_bytes();
        let h = read_head(&mut r).unwrap();
        assert_eq!(h.status().unwrap(), 404);
        assert_eq!(read_body(&mut r, 3, 10).unwrap(), b"abc");
        assert!(read_body(&mut "ab".as_bytes(), 3, 10).is_err(), "short body");
        assert!(read_body(&mut "abc".as_bytes(), 3, 2).is_err(), "over the limit");
        assert!(head("HTTP/2 200\r\n\r\n").unwrap().status().is_err());
    }

    #[test]
    fn writes_responses() {
        let mut out = Vec::new();
        write_response(&mut out, 401, 2, b"no").unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 401 Unauthorized\r\n"));
        assert!(text.contains("WWW-Authenticate: Bearer\r\n"));
        assert!(text.ends_with("\r\n\r\nno"));
        let mut out = Vec::new();
        write_response(&mut out, 200, 4, b"").unwrap();
        assert!(String::from_utf8(out).unwrap().ends_with("Content-Length: 4\r\nConnection: close\r\n\r\n"));
    }
}
