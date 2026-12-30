//! `corefarm init`: writes the user's config file, optionally installs the
//! systemd user unit for `corefarmd`, then runs `corefarm doctor`.
//!
//! Flag-driven; asks for missing values when stdin is a terminal (unless
//! `--yes`). `--join BUNDLE` takes what a farm admin hands out: a directory,
//! `.tar`, `.tar.gz`/`.tgz` or `.zip` with `ca.pem`, `initiator.pem`,
//! `initiator.key` and optionally a `config.toml` whose `[daemon]` and
//! `[cache]` settings are used as defaults (at the top or one directory down).

use std::ffi::OsString;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use corefarm_proto::config::Config;
use corefarm_proto::join::Code;

const USAGE: &str = "\
usage: corefarm init [OPTIONS]

Writes the corefarm config file for this user (see below), sets up TLS files, optionally
installs corefarmd as a systemd user service, and runs `corefarm doctor`. Asks for missing
values when run in a terminal.

  --coordinator HOST:PORT  get helpers from a coordinator (repeatable: standbys)
  --helper HOST:PORT[=N]   a helper and its slots (repeatable)
  --join CODE|BUNDLE       join code from the web UI (*Add a machine*), or a farm bundle:
                           directory, .tar, .tar.gz, .tgz or .zip with ca.pem, initiator.pem,
                           initiator.key and an optional config.toml
  --tls DIR                use the TLS files in DIR (ca.pem, initiator.pem, initiator.key)
  --export DIR             let sandboxed jobs read DIR (SDKs, toolchains, sibling repos; repeatable)
  --cache                  turn the local result cache on
  --cache-remote URL       shared cache server (http(s)://host:port; turns the cache on)
  --local-slots N          jobs run on this machine before helpers get work
  --service                install and start the systemd user unit for corefarmd (Linux)
  --no-service             don't (default without a terminal; corefarmd is started on demand)
  --force                  replace an existing config file (kept as config.toml.bak)
  --keep                   if there is a config file, keep it and change nothing
  --print                  only print the config file that would be written
  --yes                    don't ask anything
  --no-doctor              don't run `corefarm doctor` at the end";

#[derive(Default, Debug)]
struct Opts {
    coordinators: Vec<String>,
    helpers: Vec<String>,
    join: Option<PathBuf>,
    tls: Option<PathBuf>,
    exports: Vec<PathBuf>,
    cache: bool,
    cache_remote: Option<String>,
    local_slots: Option<usize>,
    service: Option<bool>,
    force: bool,
    keep: bool,
    print: bool,
    yes: bool,
    no_doctor: bool,
}

/// The config file `corefarm init` writes and fixes point to:
/// `$COREFARM_CONFIG`, else the user's (`~/.config/corefarm/config.toml`).
pub fn config_target() -> PathBuf {
    Config::candidates().into_iter().find(|p| !p.starts_with("/etc")).unwrap_or_else(|| PathBuf::from("config.toml"))
}

fn parse_args(args: &[OsString]) -> Result<Option<Opts>> {
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let mut o = Opts::default();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--coordinator" => o.coordinators.push(value()?),
            "--helper" => o.helpers.push(value()?),
            "--join" => o.join = Some(value()?.into()),
            "--tls" => o.tls = Some(value()?.into()),
            "--export" => o.exports.push(value()?.into()),
            "--cache" => o.cache = true,
            "--cache-remote" => o.cache_remote = Some(value()?),
            "--local-slots" => o.local_slots = Some(value()?.parse().context("--local-slots")?),
            "--service" => o.service = Some(true),
            "--no-service" => o.service = Some(false),
            "--force" => o.force = true,
            "--keep" => o.keep = true,
            "--print" => o.print = true,
            "--yes" | "-y" => o.yes = true,
            "--no-doctor" => o.no_doctor = true,
            "-h" | "--help" => return Ok(None),
            other => bail!("unknown option {other:?}\n{USAGE}"),
        }
    }
    for h in &o.helpers {
        corefarm_proto::config::parse_helper(h, 4).with_context(|| format!("--helper {h}"))?;
    }
    Ok(Some(o))
}

pub fn main(args: &[OsString]) -> i32 {
    match parse_args(args).and_then(|o| o.map(run).transpose()) {
        Ok(Some(code)) => code,
        Ok(None) => {
            println!("{USAGE}");
            0
        }
        Err(e) => {
            eprintln!("corefarm init: {e:#}");
            1
        }
    }
}

fn run(mut o: Opts) -> Result<i32> {
    let target = config_target();
    let dir = target.parent().map(Path::to_path_buf).unwrap_or_default();
    if o.keep && target.exists() {
        println!("{} exists and is kept: builds use the farm in it", target.display());
        if !o.no_doctor {
            // Its result is not about what was done here.
            crate::doctor::main(&[]);
        }
        return Ok(0);
    }
    let mut snippet = Config::default();
    if let Some(bundle) = o.join.clone() {
        let code = bundle.to_str().and_then(Code::parse);
        if code.is_some() && target.exists() && !o.force && !o.print {
            // Before the code is used up.
            bail!("{} exists; use --force to replace it (the old file is kept as .bak)", target.display());
        }
        let (tls, cfg) = match code {
            Some(_) if o.print => bail!("--print would use up the join code"),
            Some(code) => join_code(&code, &dir)?,
            None => join(&bundle, &dir.join("tls"), o.print)?,
        };
        o.tls.get_or_insert(tls);
        snippet = cfg;
    }
    let interactive = !o.yes && !o.print && std::io::stdin().is_terminal();
    if interactive {
        ask_missing(&mut o, &snippet)?;
    }
    let text = render(&o, &snippet)?;
    if o.print {
        print!("{text}");
        return Ok(0);
    }
    write_config(&target, &text, o.force)?;
    println!("wrote {}", target.display());
    let service = o.service.unwrap_or(false) || (interactive && o.service.is_none() && offer_service()?);
    if service {
        install_service()?;
    } else {
        stop_running_daemon();
    }
    if o.no_doctor {
        return Ok(0);
    }
    println!("\nChecking the setup (corefarm doctor):");
    Ok(crate::doctor::main(&[]))
}

/// Settings for the config file: flags, then the bundle's config.
fn render(o: &Opts, snippet: &Config) -> Result<String> {
    let d = &snippet.daemon;
    let coordinators = if o.coordinators.is_empty() { d.coordinator.clone() } else { o.coordinators.clone() };
    let helpers = if o.helpers.is_empty() { d.helpers.clone() } else { o.helpers.clone() };
    let mut exports = d.exports.clone();
    for e in &o.exports {
        let abs = std::fs::canonicalize(e).with_context(|| format!("--export {}", e.display()))?;
        if !exports.contains(&abs) {
            exports.push(abs);
        }
    }
    let mut out = String::from(
        "# corefarm configuration, written by `corefarm init`.\n\
         # Reference: https://thorsten-klein.github.io/corefarm/configuration/config-file.html\n\n[daemon]\n",
    );
    if coordinators.is_empty() && helpers.is_empty() {
        out += "# No helpers yet: every job runs locally. Add helpers or a coordinator:\n\
                # helpers = [\"buildbox1:7700=16\"]\n# coordinator = \"coord.example.com:7690\"\n";
    }
    match coordinators.as_slice() {
        [] => {}
        [one] => out += &format!("coordinator = {}\n", quote(one)),
        many => out += &format!("coordinator = {}\n", list(many.iter().map(String::as_str))),
    }
    if !helpers.is_empty() {
        out += &format!("helpers = {}\n", list(helpers.iter().map(String::as_str)));
    }
    if let Some(p) = d.pool.as_deref() {
        out += &format!("pool = {}\n", quote(p));
    }
    if let Some(n) = o.local_slots.or(d.local_slots) {
        out += &format!("local_slots = {n}\n");
    }
    if let Some(tls) = o.tls.as_ref().or(d.tls.as_ref()) {
        out += &format!("tls = {}\n", quote(&abs_display(tls)));
    }
    if !exports.is_empty() {
        let shown: Vec<String> = exports.iter().map(|p| p.display().to_string()).collect();
        out += &format!("exports = {}\n", list(shown.iter().map(String::as_str)));
    }
    if !d.remote_tools.is_empty() {
        out += &format!("remote_tools = {}\n", list(d.remote_tools.iter().map(String::as_str)));
    }
    if !d.remote_tests.is_empty() {
        let tests: Vec<String> = d.remote_tests.iter().map(|t| list(t.iter().map(String::as_str))).collect();
        out += &format!("remote_tests = [{}]\n", tests.join(", "));
    }
    if !d.exclude.is_empty() {
        out += &format!("exclude = {}\n", list(d.exclude.iter().map(String::as_str)));
    }
    out += &render_cache(o, snippet);
    Ok(out)
}

fn render_cache(o: &Opts, snippet: &Config) -> String {
    let c = &snippet.cache;
    let remote = o.cache_remote.clone().or_else(|| c.remote.clone());
    if !o.cache && remote.is_none() && c.enabled.is_none() {
        return "\n[cache]\n# enabled = true    # reuse results of identical compiles\n".into();
    }
    let mut out = format!("\n[cache]\nenabled = {}\n", o.cache || remote.is_some() || c.enabled == Some(true));
    if let Some(r) = remote {
        out += &format!("remote = {}\n", quote(&r));
    }
    if let Some(t) = &c.remote_token {
        out += &format!("remote_token = {}\n", quote(t));
    }
    if c.remote_read_only == Some(true) {
        out += "remote_read_only = true\n";
    }
    out
}

fn abs_display(p: &Path) -> String {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()).display().to_string()
}

/// A TOML basic string.
fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out += "\\\"",
            '\\' => out += "\\\\",
            c if c.is_control() => out += &format!("\\u{:04x}", c as u32),
            c => out.push(c),
        }
    }
    out + "\""
}

fn list<'a>(items: impl Iterator<Item = &'a str>) -> String {
    format!("[{}]", items.map(quote).collect::<Vec<_>>().join(", "))
}

fn write_config(target: &Path, text: &str, force: bool) -> Result<()> {
    Config::parse(text).context("generated config is invalid (please report this)")?;
    if let Ok(old) = std::fs::read_to_string(target) {
        if old == text {
            return Ok(());
        }
        let d = diff(&old, text);
        if !force {
            eprintln!("{} exists; with --force it would change like this:\n{d}", target.display());
            bail!("refusing to overwrite {} (use --force; the old file is kept as .bak)", target.display());
        }
        println!("changes to {}:\n{d}", target.display());
        std::fs::copy(target, target.with_extension("toml.bak")).context("back up the old config file")?;
    }
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    std::fs::write(target, text).with_context(|| format!("write {}", target.display()))
}

/// A line diff (`-` old, `+` new, `  ` same), from the longest common subsequence.
fn diff(old: &str, new: &str) -> String {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let mut lcs = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] { lcs[i + 1][j + 1] + 1 } else { lcs[i + 1][j].max(lcs[i][j + 1]) };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, String::new());
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            out += &format!("  {}\n", a[i]);
            (i, j) = (i + 1, j + 1);
        } else if j < b.len() && (i == a.len() || lcs[i][j + 1] > lcs[i + 1][j]) {
            out += &format!("+ {}\n", b[j]);
            j += 1;
        } else {
            out += &format!("- {}\n", a[i]);
            i += 1;
        }
    }
    out
}

// -- bundle -------------------------------------------------------------------

const TLS_FILES: [&str; 3] = ["ca.pem", "initiator.pem", "initiator.key"];

/// Copies the bundle's TLS files to `tls_dir` and returns it with the
/// bundle's config (default when it has none).
fn join(bundle: &Path, tls_dir: &Path, dry_run: bool) -> Result<(PathBuf, Config)> {
    let scratch = std::env::temp_dir().join(format!("corefarm-join-{}", std::process::id()));
    let src = if bundle.is_dir() { bundle.to_path_buf() } else { extract(bundle, &scratch)? };
    let result = (|| {
        let root = bundle_root(&src).with_context(|| format!("{}: no ca.pem in it", bundle.display()))?;
        let cfg = match root.join("config.toml") {
            p if p.is_file() => Config::from_file(&p)?,
            _ => Config::default(),
        };
        if !dry_run {
            copy_tls(&root, tls_dir)?;
        }
        Ok((tls_dir.to_path_buf(), cfg))
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

/// Gets the bundle from the coordinator. It is unpacked inside the config
/// directory, not in a shared temporary one, as it contains a private key.
fn join_code(code: &Code, config_dir: &Path) -> Result<(PathBuf, Config)> {
    let scratch = config_dir.join(format!(".join-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let result = corefarm_proto::join::redeem(code, corefarm_proto::pki::Role::Initiator, &scratch)
        .and_then(|_| join(&scratch, &config_dir.join("tls"), false));
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

fn bundle_root(dir: &Path) -> Option<PathBuf> {
    if dir.join("ca.pem").is_file() {
        return Some(dir.to_path_buf());
    }
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find(|p| p.join("ca.pem").is_file())
}

fn extract(bundle: &Path, dest: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(dest)?;
    let name = bundle.to_string_lossy().to_ascii_lowercase();
    let mut cmd = if name.ends_with(".zip") && cfg!(unix) {
        let mut c = Command::new("unzip");
        c.arg("-q").arg(bundle).arg("-d").arg(dest);
        c
    } else {
        // GNU tar and bsdtar (Windows 10+, also reads .zip) detect compression.
        let mut c = Command::new("tar");
        c.arg("-xf").arg(bundle).arg("-C").arg(dest);
        c
    };
    let out = cmd.stdin(Stdio::null()).output().with_context(|| format!("unpack {}", bundle.display()))?;
    if !out.status.success() {
        bail!("unpack {}: {}", bundle.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(dest.to_path_buf())
}

fn copy_tls(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("create {}", to.display()))?;
    for name in TLS_FILES {
        let src = from.join(name);
        if !src.is_file() {
            bail!("bundle has no {name}");
        }
        let dst = to.join(name);
        std::fs::copy(&src, &dst).with_context(|| format!("copy {name} to {}", to.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if name.ends_with(".key") { 0o600 } else { 0o644 };
            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(mode))?;
        }
    }
    println!("TLS files copied to {}", to.display());
    Ok(())
}

// -- questions ----------------------------------------------------------------

fn ask(question: &str) -> Result<String> {
    print!("{question} ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

fn ask_list(question: &str) -> Result<Vec<String>> {
    Ok(ask(question)?.split([',', ' ']).filter(|s| !s.is_empty()).map(String::from).collect())
}

fn ask_missing(o: &mut Opts, snippet: &Config) -> Result<()> {
    let known = !o.coordinators.is_empty()
        || !o.helpers.is_empty()
        || !snippet.daemon.coordinator.is_empty()
        || !snippet.daemon.helpers.is_empty();
    if !known {
        o.coordinators = ask_list("Coordinator (HOST:PORT, empty if none):")?;
        if o.coordinators.is_empty() {
            o.helpers = ask_list("Helpers (HOST:PORT[=SLOTS], comma-separated, empty: none yet):")?;
        }
    }
    if o.exports.is_empty() {
        let dirs = ask_list("Directories outside the project your builds read (SDKs, toolchains; empty: none):")?;
        o.exports = dirs.into_iter().map(PathBuf::from).collect();
    }
    if !o.cache && o.cache_remote.is_none() {
        o.cache = yes(&ask("Turn on the local result cache? [Y/n]")?, true);
    }
    Ok(())
}

fn yes(answer: &str, default: bool) -> bool {
    match answer.to_ascii_lowercase().as_str() {
        "" => default,
        a => a.starts_with('y'),
    }
}

// -- service ------------------------------------------------------------------

fn has_systemd_user() -> bool {
    cfg!(target_os = "linux")
        && Command::new("systemctl")
            .args(["--user", "show-environment"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

fn offer_service() -> Result<bool> {
    if !has_systemd_user() {
        return Ok(false);
    }
    Ok(yes(&ask("Start corefarmd with your login session (systemd user unit)? [y/N]")?, false))
}

fn unit_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("systemd").join("user").join("corefarmd.service"))
}

fn unit_text(daemon: &Path) -> String {
    format!(
        "# Written by `corefarm init`. Settings: ~/.config/corefarm/config.toml\n\
         [Unit]\nDescription=corefarm initiator daemon\n\
         Documentation=https://thorsten-klein.github.io/corefarm/configuration/services.html\n\n\
         [Service]\nExecStart={}\nRestart=on-failure\n\n[Install]\nWantedBy=default.target\n",
        daemon.display()
    )
}

/// Installs, enables and (re)starts the systemd user unit.
fn install_service() -> Result<()> {
    if !cfg!(target_os = "linux") {
        println!("{}", service_hint());
        return Ok(());
    }
    let daemon = crate::autostart::daemon_binary().context("corefarmd not found next to corefarm or in PATH")?;
    let path = unit_path().context("no HOME or XDG_CONFIG_HOME for the systemd unit")?;
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
    std::fs::write(&path, unit_text(&daemon)).with_context(|| format!("write {}", path.display()))?;
    println!("wrote {}", path.display());
    if !has_systemd_user() {
        println!("no systemd user session here: corefarmd is started on demand by builds instead");
        return Ok(());
    }
    // A daemon started on demand would hold the socket.
    stop_running_daemon();
    for args in [&["daemon-reload"][..], &["enable", "corefarmd"], &["restart", "corefarmd"]] {
        let ok = Command::new("systemctl").arg("--user").args(args).status().is_ok_and(|s| s.success());
        if !ok {
            bail!("systemctl --user {} failed", args.join(" "));
        }
    }
    println!("corefarmd is enabled and running (systemctl --user status corefarmd)");
    Ok(())
}

fn service_hint() -> &'static str {
    if cfg!(windows) {
        "corefarmd is started on demand by builds. To start it at login instead, put a shortcut to \
         corefarmd.exe into shell:startup."
    } else {
        "corefarmd is started on demand by builds."
    }
}

/// A running daemon keeps its old settings: stop it, so the next build (or
/// the doctor run) starts one with the new config.
fn stop_running_daemon() {
    let Ok(sock) = corefarm_proto::ipc::connect(&corefarm_proto::ipc::default_endpoint()) else {
        println!("{}", service_hint());
        return;
    };
    let Ok(st) = crate::doctor::status(sock) else { return };
    if terminate(st.pid) {
        println!("stopped corefarmd (pid {}) so the new settings take effect; it starts again on demand", st.pid);
        wait_gone();
    } else {
        println!("corefarmd (pid {}) still runs with the old settings: restart it", st.pid);
    }
}

/// After an upgrade: the next build starts the new version.
pub fn stop_old_daemon() {
    let Ok(sock) = corefarm_proto::ipc::connect(&corefarm_proto::ipc::default_endpoint()) else { return };
    match crate::doctor::status(sock) {
        Ok(st) if terminate(st.pid) => {
            println!("stopped the old corefarmd (pid {}); it starts again on demand", st.pid)
        }
        _ => println!("corefarmd still runs with the old version: restart it"),
    }
}

#[cfg(unix)]
fn terminate(pid: u32) -> bool {
    // SAFETY: plain signal to a process of this user.
    unsafe { libc::kill(pid as i32, libc::SIGTERM) == 0 }
}

#[cfg(not(unix))]
fn terminate(pid: u32) -> bool {
    Command::new("taskkill").args(["/PID", &pid.to_string(), "/F"]).status().is_ok_and(|s| s.success())
}

fn wait_gone() {
    let endpoint = corefarm_proto::ipc::default_endpoint();
    for _ in 0..50 {
        if corefarm_proto::ipc::connect(&endpoint).is_err() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(args: &[&str]) -> Opts {
        parse_args(&args.iter().map(OsString::from).collect::<Vec<_>>()).unwrap().unwrap()
    }

    #[test]
    fn init_renders_valid_config() {
        let o = opts(&["--coordinator", "c:7690", "--helper", "h:7700=8", "--cache", "--local-slots", "2"]);
        let text = render(&o, &Config::default()).unwrap();
        let c = Config::parse(&text).unwrap();
        assert_eq!(c.daemon.coordinator, ["c:7690"]);
        assert_eq!(c.daemon.helpers, ["h:7700=8"]);
        assert_eq!(c.daemon.local_slots, Some(2));
        assert_eq!(c.cache.enabled, Some(true));
        assert!(parse_args(&[OsString::from("--helper"), OsString::from("h:1=x")]).is_err());
    }

    #[test]
    fn init_uses_bundle_config_as_defaults() {
        let snippet = Config::parse(
            "[daemon]\ncoordinator = \"farm:7690\"\npool = \"fw\"\n[cache]\nremote = \"http://c:7710\"\n",
        )
        .unwrap();
        let c = Config::parse(&render(&opts(&[]), &snippet).unwrap()).unwrap();
        assert_eq!(c.daemon.coordinator, ["farm:7690"]);
        assert_eq!(c.daemon.pool.as_deref(), Some("fw"));
        assert_eq!(c.cache.remote.as_deref(), Some("http://c:7710"));
        let c = Config::parse(&render(&opts(&["--coordinator", "x:1"]), &snippet).unwrap()).unwrap();
        assert_eq!(c.daemon.coordinator, ["x:1"]);
    }

    #[test]
    fn init_quotes_and_diffs() {
        assert_eq!(quote("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(diff("a\nb\n", "a\nc\n"), "  a\n- b\n+ c\n");
        assert!(yes("", true) && !yes("n", true) && yes("Yes", false));
    }
}
