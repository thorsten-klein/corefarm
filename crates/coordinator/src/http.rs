//! A minimal HTTP/1.1 server for the web UI and its JSON API. One request
//! per connection; no keep-alive, no chunked bodies.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use anyhow::{Context, Result, bail};

const MAX_BODY: usize = 64 * 1024;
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
}

impl Response {
    pub fn json(value: &impl serde::Serialize) -> Response {
        Response {
            status: 200,
            content_type: "application/json",
            body: serde_json::to_vec(value).unwrap_or_else(|_| b"null".to_vec()),
        }
    }

    pub fn html(body: &'static str) -> Response {
        Response { status: 200, content_type: "text/html; charset=utf-8", body: body.as_bytes().to_vec() }
    }

    pub fn error(status: u16, msg: impl Into<String>) -> Response {
        Response::json_status(status, &serde_json::json!({ "error": msg.into() }))
    }

    fn json_status(status: u16, value: &serde_json::Value) -> Response {
        Response { status, content_type: "application/json", body: value.to_string().into_bytes() }
    }
}

pub fn read_request(r: &mut impl Read) -> Result<Request> {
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
    if len > MAX_BODY {
        bail!("body too large");
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body)?;
    Ok(Request { method, path, headers, body })
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    }
}

pub fn write_response(w: &mut impl Write, resp: &Response) -> Result<()> {
    write!(
        w,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\n\
         Content-Security-Policy: default-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'\r\n\
         Connection: close\r\n\r\n",
        resp.status,
        reason(resp.status),
        resp.content_type,
        resp.body.len()
    )?;
    w.write_all(&resp.body)?;
    w.flush()?;
    Ok(())
}

/// Serves one connection with `handler`.
pub fn serve(mut s: TcpStream, handler: impl Fn(&Request) -> Response) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let resp = match read_request(&mut s) {
        Ok(req) => handler(&req),
        Err(e) => Response::error(400, format!("{e:#}")),
    };
    write_response(&mut s, &resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_requests() {
        let raw = b"POST /api/helpers/a HTTP/1.1\r\nHost: x\r\nX-Corefarm: 1\r\nContent-Length: 4\r\n\r\n{\"a\"}";
        let req = read_request(&mut &raw[..]).unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/api/helpers/a");
        assert_eq!(req.header("x-corefarm"), Some("1"));
        assert_eq!(req.body, b"{\"a\"");
        let big = format!("POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n", MAX_BODY + 1);
        assert!(read_request(&mut big.as_bytes()).is_err());
        assert!(read_request(&mut &b"\r\n"[..]).is_err());
    }

    #[test]
    fn writes_responses() {
        let mut out = Vec::new();
        write_response(&mut out, &Response::json(&serde_json::json!({"ok": true}))).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("Content-Length: 11\r\n"));
        assert!(text.ends_with("{\"ok\":true}"));
    }
}
