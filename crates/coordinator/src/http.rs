//! A minimal HTTP/1.1 server for the web UI and its JSON API. One request
//! per connection; no keep-alive, no chunked bodies.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use anyhow::{Context, Result, bail};

pub const MAX_BODY: usize = 64 * 1024;
const MAX_HEADER_LINES: usize = 100;

#[derive(Debug, PartialEq)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    /// Extra headers (`Set-Cookie`, `Location`, ...).
    pub headers: Vec<(&'static str, String)>,
    /// Sent after `body` instead of it when set: a file download, streamed.
    pub file: Option<(std::fs::File, u64)>,
}

impl Response {
    pub fn new(status: u16, content_type: &'static str, body: Vec<u8>) -> Response {
        Response { status, content_type, body, headers: Vec::new(), file: None }
    }

    /// A file download named `filename`, streamed from disk.
    pub fn file(path: &std::path::Path, filename: &str) -> Result<Response> {
        let f = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
        let len = f.metadata()?.len();
        let mut r = Response::new(200, "application/octet-stream", Vec::new())
            .with_header("Content-Disposition", format!("attachment; filename=\"{filename}\""));
        r.file = Some((f, len));
        Ok(r)
    }

    pub fn json(value: &impl serde::Serialize) -> Response {
        Response::new(200, "application/json", serde_json::to_vec(value).unwrap_or_else(|_| b"null".to_vec()))
    }

    pub fn html(body: &'static str) -> Response {
        Response::new(200, "text/html; charset=utf-8", body.as_bytes().to_vec())
    }

    /// A CSV download named `filename`.
    pub fn csv(body: String, filename: &str) -> Response {
        Response::new(200, "text/csv; charset=utf-8", body.into_bytes())
            .with_header("Content-Disposition", format!("attachment; filename=\"{filename}\""))
    }

    pub fn redirect(location: &str) -> Response {
        Response::new(302, "text/plain", Vec::new()).with_header("Location", location.to_owned())
    }

    pub fn with_header(mut self, name: &'static str, value: String) -> Response {
        self.headers.push((name, value));
        self
    }

    pub fn error(status: u16, msg: impl Into<String>) -> Response {
        Response::json_status(status, &serde_json::json!({ "error": msg.into() }))
    }

    fn json_status(status: u16, value: &serde_json::Value) -> Response {
        Response::new(status, "application/json", value.to_string().into_bytes())
    }
}

/// `max_body`: the largest body for a request, given without it.
pub fn read_request(r: &mut impl Read, max_body: impl Fn(&Request) -> usize) -> Result<Request> {
    let mut r = BufReader::new(r);
    let mut line = String::new();
    r.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (Some(method), Some(path)) = (parts.next(), parts.next()) else { bail!("bad request line {line:?}") };
    let (method, path) = (method.to_owned(), path.to_owned());
    let mut headers = Vec::new();
    for _ in 0..MAX_HEADER_LINES {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 {
            break;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    let len: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .map(|(_, v)| v.parse().context("bad Content-Length"))
        .transpose()?
        .unwrap_or(0);
    let mut req = Request { method, path, headers, body: Vec::new() };
    if len > max_body(&req) {
        bail!("body too large");
    }
    req.body = vec![0; len];
    r.read_exact(&mut req.body)?;
    Ok(req)
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        502 => "Bad Gateway",
        _ => "Error",
    }
}

pub fn write_response(w: &mut impl Write, resp: &mut Response) -> Result<()> {
    write!(
        w,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\n\
         Content-Security-Policy: default-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'\r\n\
         Connection: close\r\n",
        resp.status,
        reason(resp.status),
        resp.content_type,
        resp.file.as_ref().map_or(resp.body.len() as u64, |(_, len)| *len)
    )?;
    for (k, v) in &resp.headers {
        // Header values are built by this program; refuse to split headers anyway.
        if !v.contains(['\r', '\n']) {
            write!(w, "{k}: {v}\r\n")?;
        }
    }
    w.write_all(b"\r\n")?;
    match &mut resp.file {
        Some((f, _)) => {
            std::io::copy(f, w)?;
        }
        None => w.write_all(&resp.body)?,
    }
    w.flush()?;
    Ok(())
}

/// Serves one connection with `handler`.
pub fn serve(
    mut s: TcpStream,
    max_body: impl Fn(&Request) -> usize,
    handler: impl Fn(&Request) -> Response,
) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut resp = match read_request(&mut s, max_body) {
        Ok(req) => handler(&req),
        Err(e) => Response::error(400, format!("{e:#}")),
    };
    write_response(&mut s, &mut resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_requests() {
        let raw = b"POST /api/helpers/a HTTP/1.1\r\nHost: x\r\nX-Corefarm: 1\r\nContent-Length: 4\r\n\r\n{\"a\"}";
        let req = read_request(&mut &raw[..], |_| MAX_BODY).unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/api/helpers/a");
        assert_eq!(req.header("x-corefarm"), Some("1"));
        assert_eq!(req.body, b"{\"a\"");
        let big = format!("POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n", MAX_BODY + 1);
        assert!(read_request(&mut big.as_bytes(), |_| MAX_BODY).is_err());
        assert!(read_request(&mut &b"\r\n"[..], |_| MAX_BODY).is_err());
    }

    #[test]
    fn writes_responses() {
        let mut out = Vec::new();
        write_response(&mut out, &mut Response::json(&serde_json::json!({"ok": true}))).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("Content-Length: 11\r\n"));
        assert!(text.ends_with("{\"ok\":true}"));

        let mut out = Vec::new();
        write_response(&mut out, &mut Response::redirect("/login").with_header("Set-Cookie", "a=b\r\nX: y".into()))
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 302 Found\r\n"));
        assert!(text.contains("\r\nLocation: /login\r\n"));
        assert!(!text.contains("X: y"), "no header injection");
        assert!(text.ends_with("\r\n\r\n"));
    }
}
