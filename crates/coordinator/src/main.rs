//! `corefarm-coordinator`: one place to see and steer a farm.
//!
//! - Helpers register (`corefarm-helper --coordinator ADDR`) and report their
//!   status every few seconds; the coordinator answers with their settings
//!   (enabled, donated slots), which can be changed at runtime in the web UI.
//! - Initiators (`corefarmd --coordinator ADDR`) get the list of usable
//!   helpers instead of a static `--helper` list, and report finished jobs,
//!   which the UI shows as builds and a job log.
//! - The web UI and its JSON API listen on loopback by default.

mod http;
mod state;

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::exit;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use corefarm_proto::{Conn, CoordReply, CoordRequest, PROTOCOL_VERSION, read_frame, write_frame};
use serde::Deserialize;

use crate::http::{Request, Response};
use crate::state::{HelperSettings, State};

const USAGE: &str = "\
usage: corefarm-coordinator [OPTIONS]

  --listen ADDR    address for helpers and initiators (default: 0.0.0.0:7690)
  --ui ADDR        web UI and JSON API (default: 127.0.0.1:7680); has no login, keep it on
                   loopback or behind a reverse proxy with authentication
  --tls DIR        require mutual TLS on --listen; uses DIR/ca.pem, DIR/helper.pem, DIR/helper.key
  --state FILE     where settings made in the UI are kept
                   (default: ~/.local/state/corefarm/coordinator.json)
  --config FILE    config file ([coordinator] section); options override it
  --service        run as a Windows service (set by `corefarm-coordinator service install`)
  -h, --help       show this help
  -V, --version    show the version";

const UI_HTML: &str = include_str!("ui.html");

struct Config {
    listen: String,
    ui: String,
    tls: Option<PathBuf>,
    state: PathBuf,
}

fn default_state_file() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state")))
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    base.join("corefarm").join("coordinator.json")
}

fn parse_args(args: Vec<String>) -> Result<Config> {
    let file = match args.iter().position(|a| a == "--config") {
        Some(i) => {
            corefarm_proto::config::Config::from_file(Path::new(args.get(i + 1).context("--config needs a value")?))?
        }
        None => corefarm_proto::config::Config::load_strict()?,
    }
    .coordinator;
    let mut cfg = Config {
        listen: file.listen.unwrap_or_else(|| "0.0.0.0:7690".into()),
        ui: file.ui.unwrap_or_else(|| "127.0.0.1:7680".into()),
        tls: file.tls,
        state: file.state.unwrap_or_else(default_state_file),
    };
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--listen" => cfg.listen = value()?,
            "--ui" => cfg.ui = value()?,
            "--tls" => cfg.tls = Some(value()?.into()),
            "--state" => cfg.state = value()?.into(),
            "--config" => {
                value()?;
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                exit(0);
            }
            "-V" | "--version" => {
                println!("corefarm-coordinator {}", env!("CARGO_PKG_VERSION"));
                exit(0);
            }
            other => bail!("unknown argument: {other}\n{USAGE}"),
        }
    }
    Ok(cfg)
}

struct Coordinator {
    state: Mutex<State>,
    state_file: PathBuf,
    tls: Option<Arc<rustls::ServerConfig>>,
}

impl Coordinator {
    fn save(&self, st: &State) {
        if let Err(e) = state::save_persisted(&self.state_file, &st.persisted) {
            eprintln!("[coordinator] cannot save settings: {e:#}");
        }
    }

    fn handle_client(&self, s: TcpStream) -> Result<()> {
        s.set_nodelay(true)?;
        let peer = s.peer_addr()?;
        // Helpers and initiators talk every few seconds; silence means gone.
        s.set_read_timeout(Some(Duration::from_secs(30)))?;
        let mut conn: Box<dyn Conn> = match &self.tls {
            Some(cfg) => Box::new(corefarm_proto::tls::accept(cfg, s).with_context(|| format!("TLS from {peer}"))?),
            None => Box::new(s),
        };
        match read_frame(&mut conn)? {
            CoordRequest::HelperHello { version, name, port, advertise, info } => {
                if version != PROTOCOL_VERSION {
                    let why =
                        format!("protocol version {version} not supported (coordinator speaks {PROTOCOL_VERSION})");
                    return write_frame(&mut conn, &CoordReply::Rejected(why));
                }
                let addr = advertise.unwrap_or_else(|| SocketAddr::new(peer.ip(), port).to_string());
                eprintln!(
                    "[coordinator] helper {name} at {addr}: {}/{}, sandbox: {}, slots: {}",
                    info.platform.os,
                    info.platform.arch,
                    if info.sandbox { "yes" } else { "no" },
                    info.slots
                );
                {
                    let mut st = self.state.lock().unwrap();
                    if let Some(other) = st.name_taken(&name, &addr) {
                        drop(st);
                        let why = format!("helper name {name} is already used by {other} (pick another with --name)");
                        eprintln!("[coordinator] rejected helper at {addr}: {why}");
                        return write_frame(&mut conn, &CoordReply::Rejected(why));
                    }
                    st.helper_connected(&name, addr, info);
                }
                write_frame(&mut conn, &CoordReply::Welcome)?;
                let r = self.helper_loop(&name, &mut *conn);
                self.state.lock().unwrap().helper_disconnected(&name);
                eprintln!("[coordinator] helper {name} disconnected");
                r
            }
            CoordRequest::DaemonHello { version, name } => {
                if version != PROTOCOL_VERSION {
                    let why =
                        format!("protocol version {version} not supported (coordinator speaks {PROTOCOL_VERSION})");
                    return write_frame(&mut conn, &CoordReply::Rejected(why));
                }
                eprintln!("[coordinator] initiator {name} connected from {}", peer.ip());
                self.state.lock().unwrap().initiator_connected(&name);
                write_frame(&mut conn, &CoordReply::Welcome)?;
                let r = self.daemon_loop(&name, &mut *conn);
                self.state.lock().unwrap().initiator_disconnected(&name);
                eprintln!("[coordinator] initiator {name} disconnected");
                r
            }
            other => bail!("expected a hello from {peer}, got {other:?}"),
        }
    }

    fn helper_loop(&self, name: &str, conn: &mut dyn Conn) -> Result<()> {
        loop {
            match read_frame(conn)? {
                CoordRequest::HelperStatus(status) => {
                    let s = self.state.lock().unwrap().helper_status(name, status);
                    write_frame(conn, &CoordReply::HelperSettings { enabled: s.enabled, slots: s.slots })?;
                }
                other => bail!("unexpected message from helper {name}: {other:?}"),
            }
        }
    }

    fn daemon_loop(&self, name: &str, conn: &mut dyn Conn) -> Result<()> {
        loop {
            match read_frame(conn)? {
                CoordRequest::DaemonPoll { reports } => {
                    let reply = {
                        let mut st = self.state.lock().unwrap();
                        st.initiator_seen(name);
                        st.record(name, reports);
                        CoordReply::Helpers {
                            helpers: st.offered(),
                            max_remote: st.persisted.settings.max_remote_per_initiator,
                        }
                    };
                    write_frame(conn, &reply)?;
                }
                other => bail!("unexpected message from initiator {name}: {other:?}"),
            }
        }
    }

    fn handle_http(&self, req: &Request) -> Response {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/") | ("GET", "/index.html") => Response::html(UI_HTML),
            ("GET", "/api/state") => Response::json(&self.state.lock().unwrap().snapshot()),
            ("POST", path) => {
                // A custom header can't be sent cross-site without a CORS
                // preflight, which this server never approves.
                if req.header("x-corefarm") != Some("1") {
                    return Response::error(403, "missing X-Corefarm header");
                }
                if let Some(name) = path.strip_prefix("/api/helpers/") {
                    self.update_helper(&percent_decode(name), &req.body)
                } else if path == "/api/settings" {
                    self.update_settings(&req.body)
                } else {
                    Response::error(404, "not found")
                }
            }
            ("GET", _) => Response::error(404, "not found"),
            _ => Response::error(405, "method not allowed"),
        }
    }

    fn update_helper(&self, name: &str, body: &[u8]) -> Response {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Update {
            enabled: Option<bool>,
            /// `null` clears the override.
            #[serde(default, with = "double_option")]
            slots: Option<Option<u32>>,
        }
        let u: Update = match serde_json::from_slice(body) {
            Ok(u) => u,
            Err(e) => return Response::error(400, e.to_string()),
        };
        let mut st = self.state.lock().unwrap();
        if !st.has_helper(name) {
            return Response::error(404, format!("no helper named {name}"));
        }
        let mut s: HelperSettings = st.helper_settings(name);
        if let Some(e) = u.enabled {
            s.enabled = e;
        }
        if let Some(slots) = u.slots {
            s.slots = slots;
        }
        eprintln!(
            "[coordinator] helper {name}: {}, slots: {}",
            if s.enabled { "enabled" } else { "disabled" },
            s.slots.map(|n| n.to_string()).unwrap_or_else(|| "own setting".into())
        );
        st.set_helper_settings(name, s.clone());
        self.save(&st);
        Response::json(&s)
    }

    fn update_settings(&self, body: &[u8]) -> Response {
        /// Missing fields keep their value; `null` clears a limit.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Update {
            #[serde(default, with = "double_option")]
            max_remote_per_initiator: Option<Option<u32>>,
            #[serde(default, with = "double_option")]
            max_load: Option<Option<f64>>,
            #[serde(default, with = "double_option")]
            min_free_mem_mb: Option<Option<u64>>,
        }
        let u: Update = match serde_json::from_slice(body) {
            Ok(u) => u,
            Err(e) => return Response::error(400, e.to_string()),
        };
        if u.max_load.flatten().is_some_and(|l| l.is_nan() || l <= 0.0)
            || u.max_remote_per_initiator.flatten() == Some(0)
        {
            return Response::error(400, "values must be positive");
        }
        let mut st = self.state.lock().unwrap();
        let mut new = st.persisted.settings.clone();
        if let Some(v) = u.max_remote_per_initiator {
            new.max_remote_per_initiator = v;
        }
        if let Some(v) = u.max_load {
            new.max_load = v;
        }
        if let Some(v) = u.min_free_mem_mb {
            new.min_free_mem_mb = v;
        }
        eprintln!("[coordinator] settings: {new:?}");
        st.persisted.settings = new.clone();
        self.save(&st);
        Response::json(&new)
    }
}

/// Distinguishes a missing field from an explicit `null`.
mod double_option {
    use serde::{Deserialize, Deserializer};

    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<Option<T>>, D::Error> {
        Option::<T>::deserialize(d).map(Some)
    }
}

fn percent_decode(s: &str) -> String {
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn run(args: Vec<String>) -> Result<()> {
    let cfg = parse_args(args)?;
    let tls = match &cfg.tls {
        Some(dir) => Some(corefarm_proto::tls::server_config(&corefarm_proto::tls::TlsFiles::in_dir(dir, "helper"))?),
        None => None,
    };
    let persisted = state::load_persisted(&cfg.state)?;
    let coord = Arc::new(Coordinator { state: Mutex::new(State::new(persisted)), state_file: cfg.state.clone(), tls });

    let listener = TcpListener::bind(&cfg.listen).with_context(|| format!("bind {}", cfg.listen))?;
    let ui = TcpListener::bind(&cfg.ui).with_context(|| format!("bind {}", cfg.ui))?;
    let (listen_addr, ui_addr) = (listener.local_addr()?, ui.local_addr()?);
    eprintln!(
        "[coordinator] listening on {listen_addr} (tls: {}), web UI on http://{ui_addr}/ (state: {})",
        if coord.tls.is_some() { "yes" } else { "no" },
        cfg.state.display()
    );
    if !listen_addr.ip().is_loopback() && coord.tls.is_none() {
        eprintln!(
            "[coordinator] WARNING: no --tls. Anyone who can reach {listen_addr} can register helpers \
             and receive the helper list."
        );
    }
    if !ui_addr.ip().is_loopback() {
        eprintln!(
            "[coordinator] WARNING: the web UI on {ui_addr} has no login; anyone who can reach it can change settings."
        );
    }

    {
        let coord = Arc::clone(&coord);
        thread::spawn(move || {
            for s in ui.incoming().flatten() {
                let coord = Arc::clone(&coord);
                thread::spawn(move || {
                    let _ = http::serve(s, |req| coord.handle_http(req));
                });
            }
        });
    }
    for s in listener.incoming() {
        let s = match s {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[coordinator] accept: {e}");
                continue;
            }
        };
        let coord = Arc::clone(&coord);
        thread::spawn(move || {
            if let Err(e) = coord.handle_client(s) {
                let msg = format!("{e:#}");
                // Clients going away is normal.
                if !msg.contains("failed to fill whole buffer") && !msg.contains("timed out") {
                    eprintln!("[coordinator] connection: {msg}");
                }
            }
        });
    }
    Ok(())
}

const SERVICE: corefarm_proto::service::Service = corefarm_proto::service::Service {
    name: "corefarm-coordinator",
    display_name: "corefarm coordinator",
    description: "Finds corefarm helpers, applies their settings and serves the farm's web UI.",
};

fn main() {
    // Also handles `service install|uninstall|start|stop` and `--service` (Windows).
    if let Err(e) = corefarm_proto::service::main(&SERVICE, std::env::args().skip(1).collect(), run) {
        eprintln!("corefarm-coordinator: {e:#}");
        exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_names() {
        assert_eq!(percent_decode("build%2D1"), "build-1");
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("bad%zz"), "bad%zz");
        assert_eq!(percent_decode("end%2"), "end%2");
    }

    fn coord() -> Coordinator {
        Coordinator {
            state: Mutex::new(State::new(Default::default())),
            state_file: std::env::temp_dir().join(format!("corefarm-coord-test-{}.json", std::process::id())),
            tls: None,
        }
    }

    fn post(path: &str, body: &str, header: bool) -> Request {
        let mut headers = vec![];
        if header {
            headers.push(("X-Corefarm".into(), "1".into()));
        }
        Request { method: "POST".into(), path: path.into(), headers, body: body.as_bytes().to_vec() }
    }

    #[test]
    fn api() {
        let c = coord();
        let get = Request { method: "GET".into(), path: "/api/state".into(), headers: vec![], body: vec![] };
        assert_eq!(c.handle_http(&get).status, 200);
        assert_eq!(c.handle_http(&post("/api/settings", "{}", false)).status, 403);
        assert_eq!(c.handle_http(&post("/api/settings", r#"{"max_load": 0.8}"#, true)).status, 200);
        assert_eq!(c.state.lock().unwrap().persisted.settings.max_load, Some(0.8));
        assert_eq!(c.handle_http(&post("/api/settings", r#"{"max_load": -1}"#, true)).status, 400);
        // Missing fields keep their value, unknown ones are rejected, `null` clears.
        assert_eq!(c.handle_http(&post("/api/settings", r#"{"min_free_mem_mb": 512}"#, true)).status, 200);
        assert_eq!(c.state.lock().unwrap().persisted.settings.max_load, Some(0.8));
        assert_eq!(c.handle_http(&post("/api/settings", r#"{"max_loads": 1}"#, true)).status, 400);
        assert_eq!(c.handle_http(&post("/api/settings", r#"{"max_load": null}"#, true)).status, 200);
        assert_eq!(c.state.lock().unwrap().persisted.settings.max_load, None);
        assert_eq!(c.state.lock().unwrap().persisted.settings.min_free_mem_mb, Some(512));
        assert_eq!(c.handle_http(&post("/api/helpers/nope", r#"{"enabled": false}"#, true)).status, 404);

        c.state.lock().unwrap().helper_connected(
            "h1",
            "10.0.0.1:7700".into(),
            corefarm_proto::HelperInfo {
                version: PROTOCOL_VERSION,
                platform: corefarm_proto::Platform::current(),
                sandbox: false,
                slots: 8,
                toolchains: Vec::new(),
            },
        );
        assert_eq!(c.handle_http(&post("/api/helpers/h1", r#"{"slots": 2}"#, true)).status, 200);
        assert_eq!(c.state.lock().unwrap().helper_settings("h1").slots, Some(2));
        // `null` clears the override; a missing field leaves it alone.
        assert_eq!(c.handle_http(&post("/api/helpers/h1", r#"{"enabled": false}"#, true)).status, 200);
        assert_eq!(c.state.lock().unwrap().helper_settings("h1"), HelperSettings { enabled: false, slots: Some(2) });
        assert_eq!(c.handle_http(&post("/api/helpers/h1", r#"{"slots": null}"#, true)).status, 200);
        assert_eq!(c.state.lock().unwrap().helper_settings("h1").slots, None);
        assert_eq!(c.handle_http(&post("/api/helpers/h1", r#"{"bogus": 1}"#, true)).status, 400);
        let _ = std::fs::remove_file(&c.state_file);
    }
}
