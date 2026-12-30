//! `corefarm-coordinator`: one place to see and steer a farm.
//!
//! - Helpers register (`corefarm-helper --coordinator ADDR`) and report their
//!   status every few seconds; the coordinator answers with their settings
//!   (enabled, donated slots), which can be changed at runtime in the web UI.
//! - Initiators (`corefarmd --coordinator ADDR`) get the usable helpers of
//!   their pool and their fair share of them, and report finished jobs and
//!   demand, which the UI shows as builds, a timeline and statistics.
//! - The web UI and its JSON API listen on loopback by default and can
//!   require a login (`--users`).

mod api;
mod auth;
mod autoscale;
mod download;
mod fairshare;
mod history;
mod http;
mod pools;
mod reach;
mod release;
mod state;
mod update;
mod upgrade;

use std::io::BufRead;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::exit;
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use corefarm_proto::machine::MachineInfo;
use corefarm_proto::tls::{Accepted, ServerStream, TlsFiles};
use corefarm_proto::{
    Conn, CoordReply, CoordRequest, HelperInfo, PROTOCOL_VERSION, read_frame_with, write_frame, write_frame_with,
};

use crate::auth::{Sessions, Users};
use crate::autoscale::{Autoscaler, ScaleConfig};
use crate::state::{InitiatorHello, State};

const USAGE: &str = "\
usage: corefarm-coordinator [OPTIONS]
       corefarm-coordinator hash-password      (reads the password from stdin)
       corefarm-coordinator set-password FILE [USER]  (the same, and puts it into the users file
                                              FILE; adds USER as admin if missing, default: admin)
       corefarm-coordinator gen-token NAME [admin|viewer]
       corefarm-coordinator update add FILE | list    (builds offered to helpers; see update --help)

  --listen ADDR      address for helpers and initiators (default: 0.0.0.0:7690)
  --ui ADDR          web UI and JSON API (default: 127.0.0.1:7680); without --users it has no
                     login, so keep it on loopback or behind a reverse proxy with authentication
  --advertise H:P    address of this coordinator for other machines; goes into join codes made
                     in the web UI (default: this machine's IP address and the --listen port)
  --users FILE       require a login for the UI and API; users and API tokens are in FILE
  --tls DIR          require mutual TLS on --listen; uses DIR/ca.pem, DIR/helper.pem, DIR/helper.key
  --revoked FILE     refuse certificates listed in FILE (default: DIR/revoked.txt from --tls;
                     re-read when it changes)
  --state FILE       where settings made in the UI are kept; history, utilization and audit
                     log are kept next to it (default: ~/.local/state/corefarm/coordinator.json)
  --scale-up CMD     run CMD when demand exceeds the offered slots (see [coordinator] scale_*)
  --scale-down CMD   run CMD for a helper that has been idle
  --update-dir DIR   builds offered to helpers and initiators for automatic updates
                     (default: `updates` next to the --state file)
  --config FILE      config file ([coordinator] section); options override it
  --service          run as a Windows service (set by `corefarm-coordinator service install`)
  -h, --help         show this help
  -V, --version      show the version";

/// How often background work (autoscaling) runs; utilization is sampled
/// every second round.
const HOUSEKEEPING: Duration = Duration::from_secs(5);

struct Config {
    listen: String,
    ui: String,
    advertise: Option<String>,
    tls: Option<PathBuf>,
    revoked: Option<PathBuf>,
    state: PathBuf,
    users: Option<PathBuf>,
    history_jobs: usize,
    scale: ScaleConfig,
    update_dir: Option<PathBuf>,
    update_pin: Option<String>,
    web_upgrade: bool,
    release_check: bool,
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
    let secs = Duration::from_secs;
    let mut cfg = Config {
        listen: file.listen.unwrap_or_else(|| "0.0.0.0:7690".into()),
        ui: file.ui.unwrap_or_else(|| "127.0.0.1:7680".into()),
        advertise: file.advertise,
        tls: file.tls,
        revoked: file.revoked,
        state: file.state.unwrap_or_else(default_state_file),
        users: file.users,
        history_jobs: file.history_jobs.unwrap_or(state::DEFAULT_HISTORY_JOBS),
        scale: ScaleConfig {
            up: file.scale_up,
            down: file.scale_down,
            up_after: secs(file.scale_up_after_secs.unwrap_or(60)),
            idle_after: secs(file.scale_down_idle_mins.unwrap_or(15) * 60),
            interval: secs(file.scale_interval_secs.unwrap_or(120)),
        },
        update_dir: file.update_dir,
        update_pin: file.update_pin,
        web_upgrade: file.web_upgrade.unwrap_or(true),
        release_check: file.release_check.unwrap_or(true),
    };
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--listen" => cfg.listen = value()?,
            "--ui" => cfg.ui = value()?,
            "--advertise" => cfg.advertise = Some(value()?),
            "--tls" => cfg.tls = Some(value()?.into()),
            "--revoked" => cfg.revoked = Some(value()?.into()),
            "--state" => cfg.state = value()?.into(),
            "--users" => cfg.users = Some(value()?.into()),
            "--scale-up" => cfg.scale.up = Some(value()?),
            "--scale-down" => cfg.scale.down = Some(value()?),
            "--update-dir" => cfg.update_dir = Some(value()?.into()),
            "--config" => {
                value()?;
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                exit(0);
            }
            "-V" | "--version" => {
                println!("corefarm-coordinator {}", corefarm_proto::update::agent_version());
                exit(0);
            }
            other => bail!("unknown argument: {other}\n{USAGE}"),
        }
    }
    Ok(cfg)
}

pub struct Coordinator {
    state: Mutex<State>,
    state_file: PathBuf,
    tls: Option<Tls>,
    /// `HOST:PORT` other machines use for this coordinator.
    address: String,
    /// The UI only listens on loopback.
    ui_local: bool,
    /// Address of the UI for other machines, if they can reach it.
    ui_url: Option<String>,
    /// `None`: no login.
    users: Option<RwLock<Users>>,
    /// Where `users` come from; the web UI changes passwords there.
    users_file: PathBuf,
    sessions: Sessions,
    autoscaler: Mutex<Autoscaler>,
    /// Builds offered for automatic updates.
    updates: update::Store,
    /// Whether admins may upgrade in the web UI.
    web_upgrade: bool,
    /// Held during an upgrade.
    upgrading: Mutex<()>,
    /// A newer release on GitHub.
    release: Mutex<Option<release::Release>>,
}

struct Tls {
    config: Arc<rustls::ServerConfig>,
    /// For machines that redeem a join code (`corefarm_proto::join`).
    join: Arc<rustls::ServerConfig>,
    files: corefarm_proto::tls::TlsFiles,
}

/// A helper's registration, from either hello.
struct HelperJoin {
    version: u32,
    name: String,
    port: u16,
    advertise: Option<String>,
    info: HelperInfo,
    pool: Option<String>,
}

/// What a removed machine gets when it connects.
const REMOVED: &str =
    "this machine was removed from the farm and is banned (to allow it again: web UI, Settings, Machines)";

fn version_error(version: u32) -> Option<String> {
    (version != PROTOCOL_VERSION)
        .then(|| format!("protocol version {version} not supported (coordinator speaks {PROTOCOL_VERSION})"))
}

impl Coordinator {
    fn new(state: State, state_file: PathBuf, users: Option<Users>, scale: ScaleConfig) -> Self {
        Coordinator {
            state: Mutex::new(state),
            state_file,
            tls: None,
            address: String::new(),
            ui_local: false,
            ui_url: None,
            users: users.map(RwLock::new),
            users_file: PathBuf::new(),
            sessions: Sessions::default(),
            autoscaler: Mutex::new(Autoscaler::new(scale)),
            updates: update::Store::new(None, None),
            web_upgrade: true,
            upgrading: Mutex::default(),
            release: Mutex::default(),
        }
    }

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
            Some(t) => {
                let accepted = corefarm_proto::tls::accept_or_join(&t.config, &t.join, s)
                    .with_context(|| format!("TLS from {peer}"))?;
                let tls = match accepted {
                    Accepted::Peer(tls) => tls,
                    Accepted::Join(tls) => return self.serve_join(tls, peer, &t.files),
                };
                // Names are chosen by the peers; the certificate says who it really is.
                if let Some(who) = corefarm_proto::tls::peer_label(&tls.conn) {
                    eprintln!("[coordinator] {peer}: certificate {who}");
                }
                Box::new(tls)
            }
            None => Box::new(s),
        };
        let (request, machine) = read_frame_with(&mut conn)?;
        match request {
            CoordRequest::HelperHello { version, name, port, advertise, info } => {
                let join = HelperJoin { version, name, port, advertise, info, pool: None };
                self.serve_helper(&mut *conn, peer, join, machine)
            }
            CoordRequest::HelperRegister { version, name, port, advertise, info, pool } => {
                let join = HelperJoin { version, name, port, advertise, info, pool };
                self.serve_helper(&mut *conn, peer, join, machine)
            }
            CoordRequest::DaemonHello { version, name } => {
                let hello = InitiatorHello { pool: None, priority: None, local_slots: 0 };
                self.serve_daemon(&mut *conn, peer, version, &name, hello, machine)
            }
            CoordRequest::DaemonRegister { version, name, pool, priority, local_slots } => {
                let hello = InitiatorHello { pool, priority, local_slots };
                self.serve_daemon(&mut *conn, peer, version, &name, hello, machine)
            }
            // Whatever protocol version the agent speaks (see `corefarm_proto::update`).
            CoordRequest::UpdateCheck { build, want } => self.update_check(&mut *conn, peer, build, want, machine),
            CoordRequest::UpdateFetch { program, version, target } => {
                self.update_fetch(&mut *conn, &program, &version, &target)
            }
            other => bail!("expected a hello from {peer}, got {other:?}"),
        }
    }

    /// Hands out the certificate a join code stands for.
    fn serve_join(&self, mut conn: ServerStream, peer: SocketAddr, tls: &TlsFiles) -> Result<()> {
        let dir = self.state_file.with_file_name(corefarm_proto::join::JOIN_DIR);
        let joined = corefarm_proto::join::serve(&mut conn, &dir, tls).with_context(|| format!("{peer}"))?;
        let who = &joined.who;
        eprintln!("[coordinator] {peer}: {who} joined");
        let mut st = self.state.lock().unwrap();
        st.audit(who, "join", format!("got a certificate, from {}", peer.ip()));
        if let Some(name) = &joined.name {
            let kind = match joined.role {
                corefarm_proto::pki::Role::Helper => state::Kind::Helper,
                corefarm_proto::pki::Role::Initiator => state::Kind::Initiator,
            };
            st.joined(kind, name);
            self.save(&st);
        }
        Ok(())
    }

    fn serve_helper(&self, conn: &mut dyn Conn, peer: SocketAddr, j: HelperJoin, machine: MachineInfo) -> Result<()> {
        if let Some(why) = version_error(j.version) {
            return write_frame(conn, &CoordReply::Rejected(why));
        }
        let addr = j.advertise.unwrap_or_else(|| SocketAddr::new(peer.ip(), j.port).to_string());
        let name = j.name;
        let about = format!(
            "{}/{}, sandbox: {}, slots: {}, pool: {}",
            j.info.platform.os,
            j.info.platform.arch,
            if j.info.sandbox { "yes" } else { "no" },
            j.info.slots,
            j.pool.as_deref().unwrap_or(state::DEFAULT_POOL),
        );
        let id = {
            let mut st = self.state.lock().unwrap();
            if st.is_removed(state::Kind::Helper, &name) {
                drop(st);
                return write_frame(conn, &CoordReply::Rejected(REMOVED.into()));
            }
            if let Some(other) = st.name_taken(&name, &addr) {
                drop(st);
                let why = format!("helper name {name} is already used by {other} (pick another with --name)");
                eprintln!("[coordinator] rejected helper at {addr}: {why}");
                return write_frame(conn, &CoordReply::Rejected(why));
            }
            eprintln!("[coordinator] helper {name} at {addr}: {about}");
            st.set_machine_info(state::Kind::Helper, &name, machine);
            st.helper_connected(&name, addr, j.info, j.pool)
        };
        write_frame(conn, &CoordReply::Welcome)?;
        let r = self.helper_loop(&name, conn);
        self.state.lock().unwrap().helper_disconnected(&name, id);
        eprintln!("[coordinator] helper {name} disconnected");
        r
    }

    fn serve_daemon(
        &self,
        conn: &mut dyn Conn,
        peer: SocketAddr,
        version: u32,
        name: &str,
        hello: InitiatorHello,
        machine: MachineInfo,
    ) -> Result<()> {
        if let Some(why) = version_error(version) {
            return write_frame(conn, &CoordReply::Rejected(why));
        }
        if self.state.lock().unwrap().is_removed(state::Kind::Initiator, name) {
            return write_frame(conn, &CoordReply::Rejected(REMOVED.into()));
        }
        eprintln!(
            "[coordinator] initiator {name} connected from {} (pool: {}, priority: {})",
            peer.ip(),
            hello.pool.as_deref().unwrap_or(state::DEFAULT_POOL),
            hello.priority.unwrap_or(1)
        );
        let id = {
            let mut st = self.state.lock().unwrap();
            st.set_machine_info(state::Kind::Initiator, name, machine);
            st.initiator_connected(name, hello)
        };
        write_frame(conn, &CoordReply::Welcome)?;
        let r = self.daemon_loop(name, conn);
        self.state.lock().unwrap().initiator_disconnected(name, id);
        eprintln!("[coordinator] initiator {name} disconnected");
        r
    }

    fn helper_loop(&self, name: &str, conn: &mut dyn Conn) -> Result<()> {
        loop {
            let (request, jobs) = read_frame_with(conn)?;
            match request {
                CoordRequest::HelperStatus(status) => {
                    let (reply, cancel) = {
                        let mut st = self.state.lock().unwrap();
                        if !st.is_registered(state::Kind::Helper, name) {
                            drop(st);
                            // Removed. It keeps the last settings, so switch it off.
                            return write_frame(conn, &CoordReply::HelperSettings { enabled: false, slots: None });
                        }
                        let s = st.helper_status(name, status);
                        let cancel = st.helper_jobs(name, jobs);
                        let reply = if st.take_upgrade(state::Kind::Helper, name) {
                            CoordReply::UpdateNow
                        } else {
                            CoordReply::HelperSettings { enabled: s.enabled, slots: s.slots }
                        };
                        (reply, cancel)
                    };
                    write_frame_with(conn, &reply, &cancel)?;
                }
                other => bail!("unexpected message from helper {name}: {other:?}"),
            }
        }
    }

    fn daemon_loop(&self, name: &str, conn: &mut dyn Conn) -> Result<()> {
        loop {
            let (request, commands) = read_frame_with(conn)?;
            let (reports, demand) = match request {
                CoordRequest::DaemonReport { reports, demand } => (reports, demand),
                CoordRequest::DaemonPoll { reports } => {
                    (reports.into_iter().map(state::from_record).collect(), Default::default())
                }
                other => bail!("unexpected message from initiator {name}: {other:?}"),
            };
            let reply = {
                let mut st = self.state.lock().unwrap();
                if !st.is_registered(state::Kind::Initiator, name) {
                    drop(st);
                    // Removed. It keeps the last helpers, so give it none.
                    return write_frame(conn, &CoordReply::Helpers { helpers: Vec::new(), max_remote: Some(0) });
                }
                st.initiator_seen(name, demand);
                st.record(name, reports, commands);
                if st.take_upgrade(state::Kind::Initiator, name) {
                    CoordReply::UpdateNow
                } else {
                    CoordReply::Helpers { helpers: st.offered_to(name), max_remote: st.max_remote_for(name) }
                }
            };
            write_frame(conn, &reply)?;
        }
    }

    /// Autoscaling every round, utilization samples every second round.
    fn housekeeping(self: &Arc<Self>) {
        let mut round = 0u64;
        loop {
            thread::sleep(HOUSEKEEPING);
            round += 1;
            if round % 2 == 0 {
                let mut st = self.state.lock().unwrap();
                st.sample_utilization();
                st.sample_machines();
            }
            self.autoscale();
            self.updates.refresh();
            self.refresh_agents();
        }
    }

    fn autoscale(self: &Arc<Self>) {
        let mut scaler = self.autoscaler.lock().unwrap();
        if !scaler.cfg.enabled() {
            return;
        }
        let (pools, helpers) = {
            let st = self.state.lock().unwrap();
            (st.pool_loads(), st.idle_helpers())
        };
        let Some(action) = scaler.decide(Instant::now(), &pools, &helpers) else { return };
        eprintln!("[coordinator] autoscale: {}", action.describe());
        let me = Arc::clone(self);
        scaler.spawn(action, move |action, result| {
            eprintln!("[coordinator] autoscale: {}: {result}", action.describe());
            me.state.lock().unwrap().audit("autoscale", "autoscale", format!("{}: {result}", action.describe()));
        });
    }
}

/// `corefarm-coordinator hash-password`.
fn read_password() -> Result<String> {
    eprintln!("Password (one line on stdin):");
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    // Windows PowerShell may put a byte order mark in front.
    let pw = line.trim_start_matches('\u{feff}').trim_end_matches(['\r', '\n']);
    if pw.is_empty() {
        bail!("empty password");
    }
    Ok(pw.to_owned())
}

fn hash_password_cmd() -> Result<()> {
    println!("{}", auth::hash_password(&read_password()?, auth::DEFAULT_ITERATIONS));
    Ok(())
}

/// `corefarm-coordinator set-password FILE [USER]`.
fn set_password_cmd(file: Option<String>, user: Option<String>) -> Result<()> {
    let file = corefarm_proto::cli::positional("users file", file.as_deref()).context("set-password FILE")?.to_owned();
    let user = user.unwrap_or_else(|| "admin".into());
    Users::set_password(Path::new(&file), &user, &read_password()?, true)?;
    println!("{file}: password of {user} set; restart the coordinator");
    Ok(())
}

/// `corefarm-coordinator gen-token NAME [ROLE]`.
fn gen_token_cmd(name: Option<String>, role: Option<String>) -> Result<()> {
    if name.as_deref().is_some_and(corefarm_proto::cli::is_help) {
        println!("usage: corefarm-coordinator gen-token NAME [admin|viewer]");
        return Ok(());
    }
    let name = corefarm_proto::cli::positional("token name", name.as_deref()).context("gen-token NAME")?.to_owned();
    let role = role.unwrap_or_else(|| "viewer".into());
    if role != "admin" && role != "viewer" {
        bail!("role must be admin or viewer");
    }
    let token = auth::random_hex(32);
    let hash = auth::token_hash(&token);
    println!("token (give this to the script; it is not stored): {token}\n");
    println!("add to the users file:\n\n[[token]]\nname = \"{name}\"\nrole = \"{role}\"\nsha256 = \"{hash}\"");
    Ok(())
}

/// The address other machines most likely reach `listen` at.
fn default_address(listen: SocketAddr) -> String {
    if !listen.ip().is_unspecified() {
        return listen.to_string();
    }
    // Connecting a UDP socket sends nothing; it only picks the outgoing address.
    let ip = UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("192.0.2.1:9").and_then(|()| s.local_addr()))
        .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |a| a.ip());
    SocketAddr::new(ip, listen.port()).to_string()
}

fn warn_exposed(coord: &Coordinator, listen_addr: SocketAddr, ui_addr: SocketAddr) {
    if !listen_addr.ip().is_loopback() && coord.tls.is_none() {
        eprintln!(
            "[coordinator] WARNING: no --tls. Anyone who can reach {listen_addr} can register helpers \
             and receive the helper list."
        );
    }
    if !ui_addr.ip().is_loopback() && coord.users.is_none() {
        eprintln!(
            "[coordinator] WARNING: the web UI on {ui_addr} has no login; anyone who can reach it can change \
             settings. Use --users."
        );
    }
}

fn serve_forever(coord: &Arc<Coordinator>, listener: TcpListener, ui: TcpListener) {
    {
        let coord = Arc::clone(coord);
        thread::spawn(move || coord.housekeeping());
    }
    {
        let coord = Arc::clone(coord);
        thread::spawn(move || coord.check_helpers());
    }
    {
        let coord = Arc::clone(coord);
        thread::spawn(move || {
            for s in ui.incoming().flatten() {
                let coord = Arc::clone(&coord);
                thread::spawn(move || {
                    let _ = http::serve(s, |req| coord.max_body(req), |req| coord.handle_http(req));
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
        let coord = Arc::clone(coord);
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
}

fn run(args: Vec<String>) -> Result<()> {
    let mut args = args.into_iter().peekable();
    match args.peek().map(String::as_str) {
        Some("hash-password") => return hash_password_cmd(),
        Some("set-password") => {
            args.next();
            return set_password_cmd(args.next(), args.next());
        }
        Some("gen-token") => {
            args.next();
            return gen_token_cmd(args.next(), args.next());
        }
        Some("update") => {
            args.next();
            return update::cli(args.collect());
        }
        _ => {}
    }
    let cfg = parse_args(args.collect())?;
    upgrade::resume(&cfg.state);
    let users = cfg.users.as_deref().map(Users::load).transpose()?;
    let persisted = state::load_persisted(&cfg.state)?;
    let state = State::with_history(persisted, &cfg.state, cfg.history_jobs);
    let mut coord = Coordinator::new(state, cfg.state.clone(), users, cfg.scale.clone());
    let update_dir = update::expand_home(&cfg.update_dir.clone().unwrap_or_else(|| update::default_dir(&cfg.state)));
    coord.updates = update::Store::new(Some(update_dir), cfg.update_pin.clone());
    coord.web_upgrade = cfg.web_upgrade;
    if let Some(dir) = &cfg.tls {
        let files = corefarm_proto::tls::TlsFiles::in_dir(dir, "helper").with_revoked(cfg.revoked.clone());
        coord.tls = Some(Tls {
            config: corefarm_proto::tls::server_config(&files)?,
            join: corefarm_proto::tls::join_config(&files)?,
            files,
        });
    }

    let listener = TcpListener::bind(&cfg.listen).with_context(|| format!("bind {}", cfg.listen))?;
    let ui = TcpListener::bind(&cfg.ui).with_context(|| format!("bind {}", cfg.ui))?;
    let (listen_addr, ui_addr) = (listener.local_addr()?, ui.local_addr()?);
    coord.users_file = cfg.users.clone().unwrap_or_default();
    coord.address = cfg.advertise.clone().unwrap_or_else(|| default_address(listen_addr));
    coord.ui_local = ui_addr.ip().is_loopback();
    let host = coord.address.rsplit_once(':').map_or(coord.address.as_str(), |(host, _)| host);
    coord.ui_url = (!coord.ui_local).then(|| format!("http://{host}:{}", ui_addr.port()));
    let coord = Arc::new(coord);
    eprintln!(
        "[coordinator] listening on {listen_addr} (tls: {}), web UI on http://{ui_addr}/ (state: {}, login: {})",
        if coord.tls.is_some() { "yes" } else { "no" },
        cfg.state.display(),
        if coord.users.is_some() { "yes" } else { "no" },
    );
    if let Some(dir) = coord.updates.dir() {
        eprintln!("[coordinator] builds for automatic updates: {}", dir.display());
    }
    warn_exposed(&coord, listen_addr, ui_addr);
    upgrade::started(&cfg.state);
    if cfg.release_check {
        release::watch(&coord);
    }
    serve_forever(&coord, listener, ui);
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
