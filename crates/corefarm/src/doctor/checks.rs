//! The setup checks of `corefarm doctor`.

use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use corefarm_proto::config::Config;
use corefarm_proto::ipc::{self, LocalStream};
use corefarm_proto::status::{DaemonStatus, HelperState};
use corefarm_proto::{DaemonMsg, Platform, StubMsg, read_frame, write_frame};

use super::{Level, Report};
use crate::autostart;

const CONFIG: &str = "Configuration";
const DAEMON: &str = "corefarmd";
const FARM: &str = "Helpers";
const TLS: &str = "TLS";
const CACHE: &str = "Result cache";
const BUILDS: &str = "Builds";

/// Certificates expiring within this many days get a warning.
const EXPIRY_WARN_DAYS: i64 = 30;

/// What the checks found out, for the command analysis.
pub struct Env {
    pub config: Config,
    pub status: Option<DaemonStatus>,
}

impl Env {
    /// Helpers that take jobs right now.
    pub fn usable(&self) -> impl Iterator<Item = &HelperState> {
        self.status.iter().flat_map(|s| s.helpers.iter()).filter(|h| usable(h))
    }

    /// Whether some usable helper can run sandboxed exec jobs of this machine.
    pub fn exec_capable(&self) -> bool {
        let here = Platform::current();
        self.usable().any(|h| h.info.as_ref().is_some_and(|i| i.sandbox && i.platform == here))
    }
}

fn usable(h: &HelperState) -> bool {
    h.info.is_some() && !h.down && !h.retired && h.slots > 0
}

pub fn environment(r: &mut Report, no_start: bool) -> Env {
    let config = check_config(r);
    let status = check_daemon(r, no_start);
    if let Some(st) = &status {
        check_farm(r, st);
    }
    check_tls(r, &config, status.as_ref());
    check_cache(r);
    check_builds(r);
    Env { config, status }
}

/// The user's config file: the one in use, or where `corefarm init` writes.
fn config_hint() -> String {
    crate::init::config_target().display().to_string()
}

fn check_config(r: &mut Report) -> Config {
    let main = check_main_config(r);
    let more = Config::additional();
    if more.is_empty() {
        return main;
    }
    let mut ok = true;
    for p in &more {
        match Config::from_file(p) {
            Ok(_) => r.add(CONFIG, Level::Ok, format!("additional config file {}", p.display())),
            Err(e) => {
                ok = false;
                r.add(CONFIG, Level::Fail, format!("additional config file {} is missing or invalid", p.display()))
                    .detail(format!("{e:#}"))
                    .fix("correct the file, or remove it from COREFARM_CONFIGS")
            }
        };
    }
    if ok { Config::load_strict().unwrap_or(main) } else { main }
}

fn check_main_config(r: &mut Report) -> Config {
    let explicit = std::env::var_os("COREFARM_CONFIG").filter(|p| !p.is_empty());
    match Config::path() {
        Some(p) => match Config::from_file(&p) {
            Ok(c) => {
                r.add(CONFIG, Level::Ok, format!("config file {}", p.display()));
                c
            }
            Err(e) => {
                r.add(CONFIG, Level::Fail, format!("config file {} is invalid", p.display()))
                    .detail(format!("{e:#}"))
                    .fix("correct the line named above; settings are listed in the config file reference");
                Config::default()
            }
        },
        None if explicit.is_some() => {
            let p = PathBuf::from(explicit.unwrap_or_default());
            r.add(CONFIG, Level::Fail, format!("COREFARM_CONFIG={} does not exist", p.display()))
                .fix("unset COREFARM_CONFIG, or run `corefarm init` to create the file");
            Config::default()
        }
        None => {
            r.add(CONFIG, Level::Info, "no config file: using defaults")
                .detail(format!("looked for: {}", list_paths(&Config::candidates())))
                .fix(format!(
                    "corefarm init --helper HOST:7700   (or --coordinator HOST:7690); writes {}",
                    config_hint()
                ));
            Config::default()
        }
    }
}

fn list_paths(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
}

/// Asks `corefarmd` for its status; `paths` are checked against its exports
/// for jobs started in `cwd`.
pub fn query(mut sock: LocalStream, cwd: &str, paths: Vec<String>) -> Result<DaemonStatus, String> {
    write_frame(&mut sock, &StubMsg::Status { cwd: cwd.to_owned(), paths }).map_err(|e| format!("{e:#}"))?;
    match read_frame(&mut sock) {
        Ok(DaemonMsg::Status(st)) => Ok(*st),
        Ok(other) => Err(format!("unexpected answer {other:?}")),
        Err(_) => Err("corefarmd doesn't understand the status request: it is older than this corefarm".into()),
    }
}

fn how_to_start() -> Vec<String> {
    let mut fix = Vec::new();
    if cfg!(target_os = "linux") {
        fix.push("corefarm init --service     (installs and starts the systemd user unit)".into());
        fix.push("systemctl --user enable --now corefarmd     (if the unit is installed)".into());
    }
    if cfg!(windows) {
        fix.push("Start-Process corefarmd -WindowStyle Hidden     (PowerShell)".into());
    } else {
        fix.push("corefarmd &     (or run `corefarmd` in a terminal of its own to watch its log)".into());
    }
    fix
}

/// The connection, and whether corefarmd was only started now.
fn connect_daemon(r: &mut Report, no_start: bool) -> Option<(LocalStream, bool)> {
    let endpoint = ipc::default_endpoint();
    if let Ok(s) = ipc::connect(&endpoint) {
        return Some((s, false));
    }
    if no_start || !autostart::enabled() {
        let c = r.add(DAEMON, Level::Fail, format!("corefarmd is not running (nothing listens on {endpoint})"));
        c.detail("every job runs locally until it is started");
        for f in how_to_start() {
            c.fix(f);
        }
        return None;
    }
    match autostart::connect() {
        Ok(s) => {
            let log = autostart::log_path().map(|p| p.display().to_string()).unwrap_or_default();
            r.add(DAEMON, Level::Info, "corefarmd was not running; started it in the background")
                .detail(format!("log: {log}"))
                .detail("builds start it the same way when needed (COREFARM_AUTOSTART=0 turns that off)");
            Some((s, true))
        }
        Err(why) => {
            let c = r.add(DAEMON, Level::Fail, "corefarmd is not running and could not be started");
            c.detail(why);
            for f in how_to_start() {
                c.fix(f);
            }
            None
        }
    }
}

/// A new corefarmd needs a moment to get its helpers from the coordinator.
fn wait_for_farm(mut st: DaemonStatus, cwd: &str) -> DaemonStatus {
    let deadline = Instant::now() + Duration::from_secs(3);
    while is_connecting(&st) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        let Ok(sock) = ipc::connect(&st.endpoint) else { break };
        let Ok(next) = query(sock, cwd, Vec::new()) else { break };
        st = next;
    }
    st
}

fn is_connecting(st: &DaemonStatus) -> bool {
    let settled = st.coordinator_error.is_some() || st.switched_off || only_own_helper(st);
    !st.coordinators.is_empty() && !settled && !st.helpers.iter().any(usable)
}

fn check_daemon(r: &mut Report, no_start: bool) -> Option<DaemonStatus> {
    let (sock, started) = connect_daemon(r, no_start)?;
    let cwd = std::env::current_dir().unwrap_or_default().display().to_string();
    let first = query(sock, &cwd, Vec::new());
    let st = match first.map(|st| if started { wait_for_farm(st, &cwd) } else { st }) {
        Ok(st) => st,
        Err(why) => {
            r.add(DAEMON, Level::Fail, "corefarmd answers but can't report its status")
                .detail(why)
                .fix("restart corefarmd with the version installed next to this corefarm");
            return None;
        }
    };
    let c = r.add(DAEMON, Level::Ok, format!("running: pid {}, version {}, at {}", st.pid, st.version, st.endpoint));
    c.detail(format!("config: {}", st.config.as_deref().unwrap_or("none (defaults and command line)")));
    let mine = corefarm_proto::VERSION;
    if st.version != mine {
        r.add(DAEMON, Level::Warn, format!("corefarmd is version {}, corefarm is {mine}", st.version))
            .fix("restart corefarmd so both are the same version");
    }
    Some(st)
}

fn check_farm(r: &mut Report, st: &DaemonStatus) {
    if st.helpers.is_empty() && st.coordinators.is_empty() {
        r.add(FARM, Level::Fail, "no helpers and no coordinator configured: every job runs locally")
            .fix("corefarm init --helper HOST:7700 --force     (or --coordinator HOST:7690)")
            .fix(format!("or add to {}:", config_hint()))
            .fix("  [daemon]")
            .fix("  helpers = [\"HOST:7700\"]     # or: coordinator = \"HOST:7690\"")
            .fix("then restart corefarmd");
        return;
    }
    check_coordinator(r, st);
    for h in st.helpers.iter().filter(|h| !h.retired) {
        check_helper(r, h);
    }
    let remote: u32 = st.helpers.iter().filter(|h| usable(h)).map(|h| h.slots).sum();
    if remote == 0 && (only_own_helper(st) || st.switched_off) {
        return;
    }
    if remote == 0 {
        r.add(FARM, Level::Fail, "no helper takes jobs right now: every job runs locally");
        return;
    }
    check_sandbox(r, st);
    let total = st.local_slots + remote;
    r.add(FARM, Level::Info, format!("{} local slots, {remote} helper slots", st.local_slots))
        .detail("jobs fill the local slots first; only jobs beyond them go to helpers")
        .fix(format!("build with at least -j{total} (e.g. corefarm run -- make -j{total})"));
}

/// Everything works, but the farm has no other machine yet.
fn only_own_helper(st: &DaemonStatus) -> bool {
    st.own_helper && st.helpers.iter().all(|h| h.retired)
}

fn check_coordinator(r: &mut Report, st: &DaemonStatus) {
    if st.coordinators.is_empty() {
        return;
    }
    let all = st.coordinators.join(", ");
    match (&st.coordinator, &st.coordinator_error) {
        (Some(c), _) if st.switched_off => {
            r.add(
                FARM,
                Level::Info,
                format!("coordinator {c}: this initiator is switched off, so its jobs run locally"),
            )
            .fix("to switch it on, click this machine in the coordinator's web UI and check \"Initiator\"");
        }
        (Some(c), _) if only_own_helper(st) => {
            r.add(FARM, Level::Info, format!("coordinator {c}: only offers the helper on this machine"))
                .detail("the local slots already use its cores, so every job runs locally for now")
                .fix("add another machine to the farm (\"Add a machine\" in the coordinator's web UI)");
        }
        (Some(c), _) => {
            let n = st.helpers.iter().filter(|h| h.from_coordinator && !h.retired).count();
            let level = if n == 0 { Level::Fail } else { Level::Ok };
            let c = r.add(FARM, level, format!("coordinator {c}: {n} helpers offered"));
            if n == 0 {
                c.detail("no helper of this initiator's pool is registered, enabled and within its schedule")
                    .fix("check the coordinator's web UI (Machines) and the helpers' --coordinator option");
            }
        }
        (None, Some(e)) => {
            r.add(FARM, Level::Fail, format!("coordinator {all} not reachable"))
                .detail(e.clone())
                .fix("check the address and port ([daemon] coordinator), firewalls, and that TLS settings match");
        }
        (None, None) => {
            r.add(FARM, Level::Warn, format!("still connecting to coordinator {all}"));
        }
    }
}

fn helper_line(h: &HelperState) -> String {
    let Some(i) = &h.info else { return format!("helper {}", h.addr) };
    let tools: Vec<String> = i.toolchains.iter().map(|t| format!("{} {}", t.kind.driver(), t.version)).collect();
    let mut line = format!(
        "helper {}: {}/{}, {} slots, sandbox {}",
        h.addr,
        i.platform.os,
        i.platform.arch,
        h.slots,
        if i.sandbox { "yes" } else { "no" }
    );
    if !tools.is_empty() {
        line += &format!(", {}", tools.join(", "));
    }
    line
}

fn check_helper(r: &mut Report, h: &HelperState) {
    if usable(h) {
        r.add(FARM, Level::Ok, helper_line(h));
        return;
    }
    let why = h.error.clone().unwrap_or_else(|| "no answer yet".into());
    let paused = why.starts_with(corefarm_proto::PAUSED_PREFIX);
    let level = if paused { Level::Warn } else { Level::Fail };
    let c = r.add(FARM, level, format!("{}: {why}", helper_line(h)));
    if paused {
        c.detail("it skips jobs while paused (schedule, load or disabled in the coordinator)");
    } else if h.slots == 0 {
        c.detail("it offers 0 slots");
    } else {
        c.fix(format!("check that corefarm-helper runs on {} and listens on a reachable address", h.addr))
            .fix("(the default --listen 127.0.0.1:7700 only serves its own machine; use --listen 0.0.0.0:7700)");
    }
}

fn check_sandbox(r: &mut Report, st: &DaemonStatus) {
    let here = Platform::current();
    let exec = st
        .helpers
        .iter()
        .filter(|h| usable(h))
        .any(|h| h.info.as_ref().is_some_and(|i| i.sandbox && i.platform == here));
    if exec {
        r.add(FARM, Level::Ok, "sandboxed exec mode available: whole compiler runs and allowed tools go remote");
    } else {
        r.add(FARM, Level::Info, "no helper runs sandboxed exec jobs for this machine: compile mode only")
            .detail("compilers: preprocessed here, compiled on the helper; other tools stay local")
            .detail(format!(
                "exec mode needs a helper with the same OS/CPU ({}/{}) and user namespaces, FUSE and overlayfs",
                here.os, here.arch
            ));
    }
}

fn is_loopback(addr: &str) -> bool {
    let host = addr.rsplit_once(':').map_or(addr, |(h, _)| h);
    matches!(host, "localhost" | "[::1]" | "::1") || host.starts_with("127.")
}

fn check_tls(r: &mut Report, cfg: &Config, st: Option<&DaemonStatus>) {
    let Some(dir) = &cfg.daemon.tls else {
        let remote = st.into_iter().flat_map(|s| s.helpers.iter()).any(|h| !is_loopback(&h.addr));
        let coord = cfg.daemon.coordinator.iter().any(|a| !is_loopback(a));
        if remote || coord {
            r.add(TLS, Level::Warn, "no TLS: traffic to helpers is unencrypted, and helpers run anyone's jobs")
                .fix("corefarm init --join BUNDLE --force     (bundle from your farm admin: ca.pem, initiator.pem/key)")
                .fix("or create a farm CA: corefarm certs init DIR, then [daemon] tls = \"DIR\"");
        }
        return;
    };
    let files = corefarm_proto::tls::TlsFiles::in_dir(dir, "initiator");
    let missing: Vec<String> =
        [&files.ca, &files.cert, &files.key].iter().filter(|p| !p.is_file()).map(|p| p.display().to_string()).collect();
    if !missing.is_empty() {
        r.add(TLS, Level::Fail, format!("[daemon] tls = {}: files missing", dir.display()))
            .detail(missing.join(", "))
            .fix("copy ca.pem, initiator.pem and initiator.key there (corefarm init --join BUNDLE does it)");
        return;
    }
    if let Err(e) = corefarm_proto::tls::client_config(&files) {
        r.add(TLS, Level::Fail, format!("TLS files in {} are unusable", dir.display())).detail(format!("{e:#}"));
        return;
    }
    r.add(TLS, Level::Ok, format!("TLS files in {}", dir.display()));
    for p in [&files.cert, &files.ca] {
        check_expiry(r, p);
    }
}

fn check_expiry(r: &mut Report, path: &Path) {
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject;
    let Some(end) = CertificateDer::from_pem_file(path).ok().and_then(|c| super::x509::not_after(&c)) else {
        return;
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let days = (end - now) / 86_400;
    if end <= now {
        r.add(TLS, Level::Fail, format!("{} has expired", path.display()))
            .fix("ask your farm admin for a new certificate bundle, then corefarm init --join BUNDLE --force");
    } else if days < EXPIRY_WARN_DAYS {
        r.add(TLS, Level::Warn, format!("{} expires in {days} days", path.display()))
            .fix("ask your farm admin for a new certificate bundle");
    }
}

fn check_cache(r: &mut Report) {
    let Some(s) = crate::cache::Settings::from_env() else {
        r.add(CACHE, Level::Info, "off: identical compiles run again")
            .fix(format!("to turn it on, add to {}:", config_hint()))
            .fix("  [cache]")
            .fix("  enabled = true");
        return;
    };
    match writable(&s.dir) {
        Ok(()) => r.add(CACHE, Level::Ok, format!("local cache {} ({} MiB)", s.dir.display(), s.max_bytes >> 20)),
        Err(e) => r
            .add(CACHE, Level::Warn, format!("local cache {} is not writable", s.dir.display()))
            .detail(e)
            .fix("set [cache] dir to a writable directory"),
    };
    if let Some(remote) = &s.remote {
        check_shared_cache(r, &remote.url);
    }
}

fn writable(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let probe = dir.join(format!(".doctor-{}", std::process::id()));
    std::fs::write(&probe, b"").map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(probe);
    Ok(())
}

fn check_shared_cache(r: &mut Report, url: &str) {
    let parsed = match crate::remote::parse_url(url) {
        Ok(u) => u,
        Err(e) => {
            r.add(CACHE, Level::Warn, format!("shared cache {url}: bad URL")).detail(format!("{e:#}"));
            return;
        }
    };
    let host = parsed.host.trim_start_matches('[').trim_end_matches(']');
    let reachable = (host, parsed.port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.next())
        .is_some_and(|a| TcpStream::connect_timeout(&a, Duration::from_secs(3)).is_ok());
    if reachable {
        r.add(CACHE, Level::Ok, format!("shared cache {url} reachable"));
    } else {
        r.add(CACHE, Level::Warn, format!("shared cache {url} not reachable"))
            .detail("builds still work; they just don't get or share results")
            .fix("check [cache] remote, the server (corefarm cache serve) and firewalls");
    }
}

fn check_builds(r: &mut Report) {
    if cfg!(corefarm_shim) {
        r.add(BUILDS, Level::Ok, "interception available: corefarm run -- make -j32 (no CC= changes needed)");
    } else {
        r.add(BUILDS, Level::Info, "no interception on this platform: set the compiler to the wrapper")
            .detail("CC=\"corefarm gcc\" CXX=\"corefarm g++\", or corefarm cl for MSVC builds");
    }
    match autostart::daemon_binary() {
        Some(_) if autostart::enabled() => {
            r.add(BUILDS, Level::Ok, "corefarmd starts automatically when a build needs it");
        }
        Some(_) => {
            r.add(BUILDS, Level::Info, "auto-start of corefarmd is off (COREFARM_AUTOSTART / [daemon] autostart)");
        }
        None => {
            r.add(BUILDS, Level::Warn, "corefarmd not found next to corefarm or in PATH: it can't be auto-started")
                .fix("install corefarmd next to corefarm");
        }
    }
    check_local_sandbox(r);
}

/// Whether this machine could run sandboxed jobs as a helper.
#[cfg(target_os = "linux")]
fn check_local_sandbox(r: &mut Report) {
    let Some(helper) = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("corefarm-helper"))) else {
        return;
    };
    if !helper.is_file() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("corefarm-doctor-{}", std::process::id()));
    let out =
        std::process::Command::new(&helper).arg("sandbox-probe").arg(&dir).stdin(std::process::Stdio::null()).output();
    let _ = std::fs::remove_dir_all(&dir);
    let Ok(out) = out else { return };
    match out.status.code() {
        Some(0 | 2) => {
            r.add(BUILDS, Level::Ok, "this machine supports the sandbox (as a helper it could run exec jobs)");
        }
        _ => {
            r.add(BUILDS, Level::Info, "this machine can't run sandboxed jobs as a helper (compile mode only)")
                .detail(String::from_utf8_lossy(&out.stderr).trim().to_owned());
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn check_local_sandbox(_: &mut Report) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_addresses() {
        assert!(is_loopback("127.0.0.1:7700"));
        assert!(is_loopback("localhost:1"));
        assert!(is_loopback("[::1]:7700"));
        assert!(!is_loopback("10.0.0.1:7700"));
        assert!(!is_loopback("build1:7700"));
    }
}
