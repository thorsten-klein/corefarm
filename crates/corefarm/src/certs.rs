//! `corefarm certs`: the farm's certificate authority on the command line.
//!
//! The work is done in `corefarm_proto::pki`; this module parses arguments,
//! prints results and builds join bundles.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use corefarm_proto::cli::{is_help, positional};
use corefarm_proto::join::{self, Code};
use corefarm_proto::pki::{self, CertInfo, Leaf, Role};

pub const USAGE: &str = "\
usage: corefarm certs <command> [OPTIONS]

  init DIR [--san HOST]... [--days N]
        create a farm CA in DIR with a first helper and a first initiator
        certificate (DIR is then the TLS directory of helpers and initiators)
  issue --ca DIR --role initiator|helper --name NAME [--out DIR] [--days N] [--san HOST]...
        issue another certificate from the CA, e.g. one per developer, CI
        runner or helper. Writes ca.pem, <role>.pem and <role>.key to --out
        (default: CA-DIR/NAME), ready for --tls
  bundle --ca DIR --name NAME [-o OUT] [--coordinator HOST:PORT]... [--helper HOST:PORT[=SLOTS]]...
         [--cache URL] [--days N]
        issue an initiator certificate and pack it with ca.pem and a config.toml
        into a join bundle for a colleague or CI (OUT: NAME.tar by default; a
        name not ending in .tar makes a directory)
  invite --name NAME [--initiator-only] | --helper-machine [--ca DIR] [--coordinator HOST:PORT]
         [--join-dir DIR] [--hours N] [--cache URL] [--days N]
        print a join code: the new machine then gets its certificates from the
        coordinator. With --name, for one machine of this developer: initiator
        and helper, or only initiator. With --helper-machine, for any number of
        helpers until it expires.
        Run it on the coordinator's machine. DIR defaults to `ca` next to this
        program; --coordinator and --join-dir (`join` next to the coordinator's
        state file) are remembered there. --hours: validity (default: 24)
  join CODE --role initiator|helper --out DIR
        get the files a join code stands for (setup.sh and
        `corefarm init --join CODE` do this for you)
  join HOST:PORT --password-file FILE [--name USER] --out DIR
        the same for a helper, with an admin's web UI password instead of a code
        (FILE: its first line is the password, `-` is stdin; USER: default admin)
  list DIR
        certificates the CA issued: name, role, expiry, fingerprint, revoked
  revoke --ca DIR NAME|FINGERPRINT
        revoke all certificates with this name (or the one with this
        fingerprint) by adding it to DIR/revoked.txt; copy that file into the
        TLS directory of every helper, coordinator and cache server
  show FILE
        name, role, expiry, SANs and fingerprint of a certificate

  --san HOST   extra DNS name or IP address for helper certificates, so that
               standard HTTPS clients (curl, browsers) accept the cache server or
               coordinator under that name; repeatable
  --days N     validity in days (default: 1095)";

/// Options shared by the subcommands; each uses the ones it needs.
#[derive(Debug, Default)]
struct Opts {
    positional: Vec<String>,
    ca: Option<PathBuf>,
    role: Option<String>,
    name: Option<String>,
    out: Option<PathBuf>,
    days: Option<u32>,
    sans: Vec<String>,
    coordinators: Vec<String>,
    helpers: Vec<String>,
    cache: Option<String>,
    helper_machine: bool,
    initiator_only: bool,
    join_dir: Option<PathBuf>,
    hours: Option<u32>,
    password_file: Option<PathBuf>,
}

fn parse(args: &[String]) -> Result<Opts> {
    let mut o = Opts::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().cloned().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--ca" => o.ca = Some(value()?.into()),
            "--role" => o.role = Some(value()?),
            "--name" => o.name = Some(value()?),
            "--out" | "-o" => o.out = Some(value()?.into()),
            "--days" => o.days = Some(value()?.parse().context("--days")?),
            "--san" => o.sans.push(value()?),
            "--coordinator" => o.coordinators.push(value()?),
            "--helper" => o.helpers.push(value()?),
            "--cache" => o.cache = Some(value()?),
            "--helper-machine" => o.helper_machine = true,
            "--initiator-only" => o.initiator_only = true,
            "--join-dir" => o.join_dir = Some(value()?.into()),
            "--password-file" => o.password_file = Some(value()?.into()),
            "--hours" => o.hours = Some(value()?.parse().context("--hours")?),
            other => o.positional.push(positional("argument", Some(other))?.to_owned()),
        }
    }
    Ok(o)
}

pub fn main(args: &[OsString]) -> i32 {
    let args: Option<Vec<String>> = args.iter().map(|a| a.to_str().map(String::from)).collect();
    let Some(args) = args else {
        eprintln!("corefarm certs: non-UTF-8 argument");
        return 2;
    };
    match args.first().map(String::as_str) {
        None => {
            eprintln!("{USAGE}");
            return 2;
        }
        Some(a) if is_help(a) => {
            println!("{USAGE}");
            return 0;
        }
        _ => {}
    }
    if args.iter().any(|a| is_help(a)) {
        println!("{USAGE}");
        return 0;
    }
    match run(&args[0], &args[1..]) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("corefarm certs: {e:#}");
            1
        }
    }
}

fn run(cmd: &str, rest: &[String]) -> Result<()> {
    let o = parse(rest)?;
    match cmd {
        "init" => init(&o),
        "issue" => issue(&o),
        "bundle" => bundle(&o),
        "invite" => invite(&o),
        "join" => join(&o),
        "list" => list(&o),
        "revoke" => revoke(&o),
        "show" => show(&o),
        other => bail!("unknown command {other:?}\n{USAGE}"),
    }
}

/// The single positional argument a command takes.
fn one_positional<'a>(o: &'a Opts, what: &str) -> Result<&'a str> {
    match o.positional.as_slice() {
        [one] => Ok(one),
        [] => bail!("missing {what}"),
        [_, extra, ..] => bail!("unexpected argument {extra}"),
    }
}

fn no_positional(o: &Opts) -> Result<()> {
    match o.positional.first() {
        Some(extra) => bail!("unexpected argument {extra}"),
        None => Ok(()),
    }
}

fn ca_dir(o: &Opts) -> Result<&Path> {
    o.ca.as_deref().context("--ca DIR is required (the directory made by `corefarm certs init`)")
}

fn print_written(files: &[PathBuf]) {
    for p in files {
        println!("wrote {}", p.display());
    }
}

/// `certs init DIR` (also `corefarmd gen-certs DIR`).
fn init(o: &Opts) -> Result<()> {
    let dir = PathBuf::from(one_positional(o, "directory")?);
    let written = pki::init(&dir, &o.sans, o.days.unwrap_or(pki::DEFAULT_DAYS))?;
    print_written(&written);
    println!("{}", init_hint(&dir));
    Ok(())
}

/// What to do after `init`.
pub fn init_hint(dir: &Path) -> String {
    let d = dir.display();
    format!(
        "\nHelpers need ca.pem, helper.pem and helper.key        (corefarm-helper --tls {d})\n\
         Initiators need ca.pem, initiator.pem and initiator.key (corefarmd --tls {d})\n\
         Give everybody their own certificate:  corefarm certs issue --ca {d} --role initiator --name NAME\n\
         or a ready-made join bundle:          corefarm certs bundle --ca {d} --name NAME --coordinator HOST:7690\n\
         Keep ca.key offline; it can issue certificates the whole farm trusts."
    )
}

fn issue(o: &Opts) -> Result<()> {
    no_positional(o)?;
    let ca = ca_dir(o)?;
    let role = Role::parse(o.role.as_deref().context("--role initiator|helper is required")?)?;
    let name = o.name.clone().context("--name NAME is required")?;
    let out = o.out.clone().unwrap_or_else(|| ca.join(&name));
    let leaf = Leaf { role, name, days: o.days.unwrap_or(pki::DEFAULT_DAYS), sans: o.sans.clone() };
    let issued = pki::issue(ca, &leaf, &out)?;
    print_written(&issued.files);
    print_info(&issued.info);
    let flag = if role == Role::Helper { "corefarm-helper --tls" } else { "corefarmd --tls" };
    println!("\nUse it with: {flag} {}", out.display());
    Ok(())
}

fn print_info(c: &CertInfo) {
    println!("name:        {}", c.name);
    println!("role:        {}", c.role.as_str());
    println!("expires:     {} ({} days)", c.expires(), c.days_left());
    if !c.sans.is_empty() {
        println!("names:       {}", c.sans.join(", "));
    }
    println!("fingerprint: {}", c.fingerprint);
}

fn status(c: &CertInfo) -> String {
    if c.revoked {
        "revoked".into()
    } else if c.days_left() < 0 {
        "expired".into()
    } else if c.days_left() < 30 {
        format!("expires in {} days", c.days_left())
    } else {
        "valid".into()
    }
}

fn list(o: &Opts) -> Result<()> {
    let dir = match (&o.ca, o.positional.as_slice()) {
        (Some(ca), []) => ca.clone(),
        _ => PathBuf::from(one_positional(o, "CA directory")?),
    };
    let certs = pki::list(&dir)?;
    println!("{:<24} {:<10} {:<11} {:<18} {:<20} STATUS", "NAME", "ROLE", "EXPIRES", "FINGERPRINT", "SERIAL");
    for c in &certs {
        println!(
            "{:<24} {:<10} {:<11} {:<18} {:<20} {}",
            c.name,
            c.role.as_str(),
            c.expires(),
            &c.fingerprint[..16],
            &c.serial[..c.serial.len().min(16)],
            status(c)
        );
    }
    Ok(())
}

fn revoke(o: &Opts) -> Result<()> {
    let ca = ca_dir(o)?;
    let what = one_positional(o, "certificate name or fingerprint")?;
    let revoked = pki::revoke(ca, what)?;
    if revoked.is_empty() {
        println!("{what} is already revoked");
        return Ok(());
    }
    for c in &revoked {
        println!("revoked {} ({}, fingerprint {})", c.name, c.role.as_str(), &c.fingerprint[..16]);
    }
    println!(
        "\nNow copy {} into the TLS directory of every helper, coordinator and cache server\n\
         (or point their --revoked option at it). Running servers pick it up on the next connection.",
        ca.join(pki::REVOKED_FILE).display()
    );
    Ok(())
}

fn show(o: &Opts) -> Result<()> {
    let file = one_positional(o, "certificate file")?;
    print_info(&pki::info_file(Path::new(file))?);
    Ok(())
}

/// The `config.toml` of a join bundle.
fn bundle_config(o: &Opts, info: &CertInfo) -> String {
    let quote = |v: &[String]| v.iter().map(|s| format!("{s:?}")).collect::<Vec<_>>().join(", ");
    let mut c = format!(
        "# corefarm join bundle for {:?}, valid until {}.\n\
         # Install it with `corefarm init --join BUNDLE`, or by hand: put ca.pem,\n\
         # initiator.pem and initiator.key into ~/.config/corefarm/tls (the key\n\
         # readable only by you) and this file at ~/.config/corefarm/config.toml.\n\
         \n[daemon]\ntls = \"~/.config/corefarm/tls\"\n",
        info.name,
        info.expires()
    );
    if !o.coordinators.is_empty() {
        c.push_str(&format!("coordinator = [{}]\n", quote(&o.coordinators)));
    }
    if !o.helpers.is_empty() {
        c.push_str(&format!("helpers = [{}]\n", quote(&o.helpers)));
    }
    if let Some(url) = &o.cache {
        c.push_str(&format!("\n[cache]\nremote = {url:?}\n"));
        if url.starts_with("https://") {
            c.push_str("# Verified against tls/ca.pem; the certificate above authenticates you.\n");
        }
    }
    c
}

fn bundle(o: &Opts) -> Result<()> {
    no_positional(o)?;
    let ca = ca_dir(o)?;
    let name = o.name.clone().context("--name NAME is required")?;
    pki::check_name(&name)?;
    if let Some(url) = &o.cache {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            bail!("--cache {url}: expected http:// or https://");
        }
    }
    let out = o.out.clone().unwrap_or_else(|| PathBuf::from(format!("{name}.tar")));
    if out.exists() {
        bail!("{} already exists; refusing to overwrite", out.display());
    }
    let as_tar = out.extension().is_some_and(|e| e == "tar");
    let dir = if as_tar { staging_dir(&out)? } else { out.clone() };
    let r = fill_bundle(o, ca, &name, &dir).and_then(|info| {
        if as_tar {
            write_tar(&dir, &out)?;
        }
        Ok(info)
    });
    if as_tar {
        let _ = std::fs::remove_dir_all(&dir);
    }
    let info = r?;
    println!("wrote {} (certificate {:?}, expires {})", out.display(), info.name, info.expires());
    println!("It contains a private key: hand it over like a password.");
    Ok(())
}

/// What `certs invite` remembers in the CA directory.
const INVITE_FILE: &str = "invite.toml";

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct InviteSettings {
    coordinator: Option<String>,
    join_dir: Option<PathBuf>,
    /// Web UI, if other machines reach it. Written by the setup scripts.
    web: Option<String>,
}

fn invite_settings(o: &Opts, ca: &Path) -> Result<(String, PathBuf, Option<String>)> {
    let path = ca.join(INVITE_FILE);
    let saved = match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("read {}", path.display()))?,
        Err(_) => InviteSettings::default(),
    };
    let coordinator = o.coordinators.first().cloned().or(saved.coordinator);
    let coordinator = coordinator.context("--coordinator HOST:PORT is required the first time")?;
    let join_dir = o.join_dir.clone().or(saved.join_dir).context("--join-dir DIR is required the first time")?;
    let join_dir = std::path::absolute(join_dir)?;
    if !o.coordinators.is_empty() || o.join_dir.is_some() {
        // Debug strings are valid TOML basic strings for paths and addresses.
        let mut text = format!("coordinator = {coordinator:?}\njoin_dir = {:?}\n", join_dir.display().to_string());
        if let Some(web) = &saved.web {
            text += &format!("web = {web:?}\n");
        }
        std::fs::write(&path, text).with_context(|| format!("write {}", path.display()))?;
    }
    Ok((coordinator, join_dir, saved.web))
}

fn default_ca() -> Option<PathBuf> {
    let ca = std::env::current_exe().ok()?.parent()?.join("ca");
    ca.join("ca.pem").is_file().then_some(ca)
}

/// The commands for the new machine; without a web UI only the one after the installation.
/// `role`: "helper", "initiator", or "" for both.
fn join_commands(web: Option<&str>, role: &str, code: &Code) -> String {
    let args = format!("{role} {code}");
    let args = args.trim_start();
    match web {
        Some(web) => format!(
            "Run this on the new machine.\n\nLinux:\n  curl -fsS {web}/install.sh | sh -s {args}\n\n\
             Windows, in PowerShell:\n  irm {web}/install.ps1 | iex; corefarm-join {args}"
        ),
        None if role == "helper" => format!("Give this code to the setup script on the new machine:\n  {code}"),
        None => format!("Install corefarm on the new machine and run:\n  corefarm init --join {code}"),
    }
}

/// Prints only the code when it is not on a terminal, for scripts.
fn print_code(code: &Code, web: Option<&str>, role: &str, who: &str, hours: u32) {
    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        println!("{who}, valid for {hours} hours. {}", join_commands(web, role, code));
    } else {
        println!("{code}");
    }
}

fn invite(o: &Opts) -> Result<()> {
    no_positional(o)?;
    let ca = o.ca.clone().or_else(default_ca).context("--ca DIR is required (the directory made by `certs init`)")?;
    if o.helper_machine == o.name.is_some() {
        bail!("give either --helper-machine or --name NAME");
    }
    let (coordinator, join_dir, web) = invite_settings(o, &ca)?;
    let hours = o.hours.unwrap_or(24);
    let valid = std::time::Duration::from_secs(u64::from(hours) * 3600);
    let ca_pem = ca.join("ca.pem");
    let Some(name) = o.name.as_deref() else {
        let code = join::invite(&join_dir, &coordinator, &ca_pem, None, true, &[], valid)?;
        print_code(&code, web.as_deref(), "helper", "Join code for helpers", hours);
        return Ok(());
    };
    pki::check_name(name)?;
    let dir = staging_dir(&ca.join("invite"))?;
    let opts =
        Opts { coordinators: vec![coordinator.clone()], cache: o.cache.clone(), days: o.days, ..Opts::default() };
    let code = fill_bundle(&opts, &ca, name, &dir).and_then(|_| {
        join::invite(&join_dir, &coordinator, &ca_pem, Some((name, &dir)), !o.initiator_only, &[], valid)
    });
    let _ = std::fs::remove_dir_all(&dir);
    let role = if o.initiator_only { "initiator" } else { "" };
    print_code(&code?, web.as_deref(), role, &format!("Join code for one machine of {name}"), hours);
    Ok(())
}

/// The first line of `file` (`-`: of stdin).
fn read_password(file: &Path) -> Result<String> {
    use std::io::BufRead;
    let mut line = String::new();
    if file == Path::new("-") {
        std::io::stdin().lock().read_line(&mut line)?;
    } else {
        let f = std::fs::File::open(file).with_context(|| format!("read {}", file.display()))?;
        std::io::BufReader::new(f).read_line(&mut line)?;
    }
    // Windows PowerShell may put a byte order mark in front.
    Ok(line.trim_start_matches('\u{feff}').trim_end_matches(['\r', '\n']).to_owned())
}

fn join(o: &Opts) -> Result<()> {
    if let Some(file) = &o.password_file {
        let coordinator = one_positional(o, "coordinator (HOST:PORT)")?;
        let out = o.out.as_deref().context("--out DIR is required")?;
        let user = o.name.as_deref().unwrap_or("admin");
        print_written(&join::redeem_password(coordinator, user, &read_password(file)?, out)?);
        return Ok(());
    }
    let code = Code::parse(one_positional(o, "join code")?).context("this is not a join code")?;
    let role = Role::parse(o.role.as_deref().context("--role initiator|helper is required")?)?;
    let out = o.out.as_deref().context("--out DIR is required")?;
    print_written(&join::redeem(&code, role, out)?);
    Ok(())
}

/// Issues the certificate and writes the config into `dir`.
fn fill_bundle(o: &Opts, ca: &Path, name: &str, dir: &Path) -> Result<CertInfo> {
    let leaf = Leaf {
        role: Role::Initiator,
        name: name.to_owned(),
        days: o.days.unwrap_or(pki::DEFAULT_DAYS),
        sans: Vec::new(),
    };
    let issued = pki::issue(ca, &leaf, dir)?;
    let config = bundle_config(o, &issued.info);
    pki::write_file(&dir.join("config.toml"), config.as_bytes(), false)?;
    Ok(issued.info)
}

/// A private directory next to `out` to assemble the bundle in.
fn staging_dir(out: &Path) -> Result<PathBuf> {
    let parent = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let dir = parent.join(format!(".corefarm-bundle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    #[cfg(unix)]
    let builder = {
        let mut b = std::fs::DirBuilder::new();
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b
    };
    #[cfg(not(unix))]
    let builder = std::fs::DirBuilder::new();
    builder.create(&dir).with_context(|| format!("create {}", dir.display()))?;
    Ok(dir)
}

/// Files of a bundle, in archive order, and whether each is secret.
pub const BUNDLE_FILES: [(&str, bool); 4] =
    [("ca.pem", false), ("initiator.pem", false), ("initiator.key", true), ("config.toml", false)];

/// Writes the bundle files of `dir` into a tar archive (POSIX ustar), at its root.
fn write_tar(dir: &Path, out: &Path) -> Result<()> {
    let mut tar = Vec::new();
    for (name, secret) in BUNDLE_FILES {
        let data = std::fs::read(dir.join(name)).with_context(|| format!("read {name}"))?;
        tar.extend_from_slice(&tar_header(name, data.len() as u64, if secret { 0o600 } else { 0o644 }));
        tar.extend_from_slice(&data);
        tar.resize(tar.len().div_ceil(512) * 512, 0);
    }
    // Two empty blocks end the archive.
    tar.resize(tar.len() + 1024, 0);
    pki::write_file(out, &tar, true)
}

fn tar_header(name: &str, size: u64, mode: u32) -> [u8; 512] {
    let mut h = [0u8; 512];
    let mut put = |at: usize, s: &str| h[at..at + s.len()].copy_from_slice(s.as_bytes());
    put(0, name);
    put(100, &format!("{mode:07o}"));
    put(108, "0000000");
    put(116, "0000000");
    put(124, &format!("{size:011o}"));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    put(136, &format!("{now:011o}"));
    put(156, "0");
    put(257, "ustar\u{0}00");
    // The checksum is computed with its own field as spaces.
    h[148..156].fill(b' ');
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    let field = format!("{sum:06o}\u{0} ");
    h[148..156].copy_from_slice(field.as_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn options() {
        let o = parse(&v(&["--ca", "ca", "--name", "ci", "--san", "a", "--san", "1.2.3.4", "x"])).unwrap();
        assert_eq!(o.ca.as_deref(), Some(Path::new("ca")));
        assert_eq!(o.sans, ["a", "1.2.3.4"]);
        assert_eq!(o.positional, ["x"]);
        assert!(parse(&v(&["--bogus"])).is_err(), "unknown options are not file names");
        assert!(parse(&v(&["--days", "x"])).is_err());
        assert!(parse(&v(&["--ca"])).is_err());
    }

    #[test]
    fn tar_headers_are_valid() {
        let h = tar_header("ca.pem", 1234, 0o644);
        assert_eq!(&h[257..263], b"ustar\0");
        let stored = std::str::from_utf8(&h[148..154]).unwrap();
        let mut copy = h;
        copy[148..156].fill(b' ');
        let sum: u32 = copy.iter().map(|&b| u32::from(b)).sum();
        assert_eq!(u32::from_str_radix(stored, 8).unwrap(), sum);
        assert_eq!(std::str::from_utf8(&h[124..135]).unwrap(), "00000002322");
    }

    #[test]
    fn bundle_config_is_valid_toml() {
        let o =
            parse(&v(&["--coordinator", "coord:7690", "--helper", "h:7700=8", "--cache", "https://c:7710"])).unwrap();
        let info = CertInfo {
            name: "alice".into(),
            role: Role::Initiator,
            serial: "01".into(),
            not_after: 0,
            fingerprint: "00".repeat(32),
            sans: Vec::new(),
            revoked: false,
        };
        let text = bundle_config(&o, &info);
        let c = corefarm_proto::config::Config::parse(&text).unwrap();
        assert_eq!(c.daemon.coordinator, ["coord:7690"]);
        assert_eq!(c.daemon.helpers, ["h:7700=8"]);
        assert_eq!(c.cache.remote.as_deref(), Some("https://c:7710"));
    }
}
