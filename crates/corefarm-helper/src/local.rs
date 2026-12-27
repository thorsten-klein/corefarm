//! The local control endpoint: `corefarm-helper status`, `pause` and
//! `resume` talk to the running helper on the same machine.
//!
//! This is for the person sitting at a helper machine ("I need my cores for
//! the next two hours"), so it works without a coordinator and needs no
//! network access. Transport and access control are in `endpoint.rs`.
//!
//! One request per connection: [`Request`] -> [`Reply`], as bincode frames.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use corefarm_proto::{Conn, read_frame, write_frame};
use serde::{Deserialize, Serialize};

use crate::control::{Control, format_duration};
use crate::endpoint;

/// Requests are tiny; a limit keeps a local client from making the helper
/// allocate a huge frame before the token is checked.
const MAX_REQUEST: u64 = 64 * 1024;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Request {
    /// Must match the endpoint's token (empty on Unix).
    pub token: String,
    pub command: Command,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Command {
    Status,
    /// Stop taking new jobs, for this many seconds or until `Resume`.
    Pause {
        secs: Option<u64>,
    },
    Resume,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Reply {
    Status(Status),
    Error(String),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Status {
    pub name: String,
    pub version: String,
    pub listen: String,
    pub sandbox: bool,
    pub slots: u32,
    pub accepting: bool,
    pub paused_reason: Option<String>,
    /// `Some(None)`: paused on this machine until resumed.
    pub local_pause: Option<Option<u64>>,
    pub jobs: Vec<Job>,
    pub coordinator: Option<Coordinator>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Job {
    pub peer: String,
    pub label: String,
    pub secs: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Coordinator {
    pub addr: String,
    pub connected: bool,
    pub error: Option<String>,
}

/// What the helper knows about itself that doesn't change at runtime.
#[derive(Debug, Clone)]
pub struct Info {
    pub name: String,
    pub listen: String,
    pub sandbox: bool,
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

/// Starts the endpoint at `path` in a background thread.
pub fn serve(control: Arc<Control>, info: Info, path: &Path) -> Result<()> {
    let (listener, token) = endpoint::bind(path)?;
    thread::spawn(move || {
        loop {
            match endpoint::accept(&listener) {
                Ok(mut conn) => {
                    if let Err(e) = handle(&control, &info, &token, &mut *conn) {
                        eprintln!("[corefarm-helper] control: {e:#}");
                    }
                }
                Err(e) => eprintln!("[corefarm-helper] control accept: {e}"),
            }
        }
    });
    Ok(())
}

/// Requests are handled one at a time on the accept thread: they are quick,
/// and this keeps a misbehaving client from spawning threads.
fn handle(control: &Control, info: &Info, token: &str, conn: &mut dyn Conn) -> Result<()> {
    let req: Request = read_frame(&mut (&mut *conn).take(MAX_REQUEST))?;
    let reply = if endpoint::same_token(&req.token, token) {
        execute(control, info, &req.command)
    } else {
        Reply::Error("invalid token".into())
    };
    write_frame(conn, &reply)
}

pub fn execute(control: &Control, info: &Info, command: &Command) -> Reply {
    match command {
        Command::Status => {}
        Command::Pause { secs } => {
            let d = secs.map(Duration::from_secs);
            eprintln!(
                "[corefarm-helper] local pause requested {}",
                d.map(|d| format!("for {}", format_duration(d))).unwrap_or_else(|| "until resumed".into())
            );
            control.pause(d);
        }
        Command::Resume => {
            eprintln!("[corefarm-helper] resume requested");
            control.resume();
        }
    }
    Reply::Status(status(control, info))
}

fn status(control: &Control, info: &Info) -> Status {
    let now = Instant::now();
    let verdict = control.check();
    Status {
        name: info.name.clone(),
        version: env!("CARGO_PKG_VERSION").into(),
        listen: info.listen.clone(),
        sandbox: info.sandbox,
        slots: control.slots.total() as u32,
        accepting: verdict.is_ok(),
        paused_reason: verdict.err(),
        local_pause: control.local_pause().map(|p| p.until.map(|u| u.saturating_duration_since(now).as_secs())),
        jobs: control
            .jobs()
            .into_iter()
            .map(|j| Job { peer: j.peer, label: j.label, secs: now.duration_since(j.started).as_secs() })
            .collect(),
        coordinator: control.link().map(|l| Coordinator { addr: l.addr, connected: l.connected, error: l.error }),
    }
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

const CLIENT_USAGE: &str = "\
usage: corefarm-helper status [OPTIONS]
       corefarm-helper pause [--for DURATION] [OPTIONS]
       corefarm-helper resume [OPTIONS]

Shows or changes the state of the helper running on this machine.
pause stops taking new jobs (running jobs finish), until resume or for
DURATION (e.g. 90s, 30m, 2h, 1h30m, 1d).

  --control PATH   control endpoint of the helper (default: the one in the helper's
                   --workdir, then the system service's)
  --workdir DIR    the helper's --workdir
  --config FILE    config file to read the helper's workdir from";

/// Runs a client subcommand. `resolve` turns the remaining options into the
/// endpoint path the helper would use with the same options.
pub fn client(cmd: &str, args: Vec<String>, resolve: impl Fn(Vec<String>) -> Result<PathBuf>) -> Result<()> {
    let mut duration = None;
    let mut rest = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--for" if cmd == "pause" => {
                duration = Some(parse_duration(&it.next().context("--for needs a value")?)?);
            }
            "-h" | "--help" => {
                println!("{CLIENT_USAGE}");
                return Ok(());
            }
            _ => rest.push(a),
        }
    }
    let command = match cmd {
        "status" => Command::Status,
        "pause" => Command::Pause { secs: duration.map(|d: Duration| d.as_secs()) },
        _ => Command::Resume,
    };
    let explicit = rest.iter().any(|a| a == "--control");
    let mut candidates = vec![resolve(rest)?];
    if !explicit {
        candidates.push(endpoint::system_path());
    }
    let status = request(&candidates, &command)?;
    print!("{}", report(&command, &status));
    Ok(())
}

/// Sends `command` to the first endpoint that exists.
fn request(candidates: &[PathBuf], command: &Command) -> Result<Status> {
    let Some(path) = candidates.iter().find(|p| p.exists()) else {
        let tried = candidates.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ");
        bail!("no running helper found (tried {tried}); pass the helper's --workdir or --control");
    };
    let (mut conn, token) = endpoint::connect(path)?;
    write_frame(&mut conn, &Request { token, command: command.clone() })?;
    match read_frame(&mut conn).with_context(|| format!("no reply from {}", path.display()))? {
        Reply::Status(s) => Ok(s),
        Reply::Error(e) => bail!("{e}"),
    }
}

/// `90s`, `30m`, `2h`, `1h30m`, `1d`. A unit is required, so `pause --for 2`
/// can't silently mean seconds when minutes were meant.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let mut total = 0u64;
    let mut number = String::new();
    for c in s.trim().chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86400,
            _ => bail!("bad duration {s:?}: unknown unit {c:?} (use s, m, h, d)"),
        };
        let n: u64 = number.parse().with_context(|| format!("bad duration {s:?}"))?;
        total = total.saturating_add(n.saturating_mul(unit));
        number.clear();
    }
    if !number.is_empty() {
        bail!("bad duration {s:?}: missing unit (e.g. {number}m)");
    }
    if total == 0 {
        bail!("bad duration {s:?}: must be longer than 0s");
    }
    Ok(Duration::from_secs(total))
}

/// Human-readable answer to `command`.
pub fn report(command: &Command, s: &Status) -> String {
    let mut out = String::new();
    match command {
        Command::Pause { secs: Some(n) } => {
            out += &format!("paused for {}\n", format_duration(Duration::from_secs(*n)));
        }
        Command::Pause { secs: None } => out += "paused until `corefarm-helper resume`\n",
        Command::Resume => out += "resumed\n",
        Command::Status => {}
    }
    out += &format!(
        "helper:      {} (corefarm {}), listening on {}, sandbox: {}\n",
        s.name,
        s.version,
        s.listen,
        if s.sandbox { "yes" } else { "no" }
    );
    let state = match &s.paused_reason {
        None => "accepting jobs".to_owned(),
        Some(why) => format!("paused: {why}"),
    };
    out += &format!("state:       {state}\n");
    out += &format!("slots:       {} of {} busy\n", s.jobs.len(), s.slots);
    let coordinator = match &s.coordinator {
        None => "none".to_owned(),
        Some(c) if c.connected => format!("{} (connected)", c.addr),
        Some(c) => format!("{} (not connected: {})", c.addr, c.error.as_deref().unwrap_or("connecting")),
    };
    out += &format!("coordinator: {coordinator}\n");
    for j in &s.jobs {
        out += &format!("  {:>6}  {:<21}  {}\n", format_duration(Duration::from_secs(j.secs)), j.peer, j.label);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::Policy;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("1d").unwrap(), Duration::from_secs(86400));
        for bad in ["", "2", "0m", "1x", "h", "1h30"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }

    fn info() -> Info {
        Info { name: "box".into(), listen: "127.0.0.1:7700".into(), sandbox: false }
    }

    #[test]
    fn commands() {
        let c = Control::new(Policy { slots: 3, ..Policy::default() });
        let Reply::Status(s) = execute(&c, &info(), &Command::Status) else { panic!() };
        assert!(s.accepting && s.local_pause.is_none() && s.coordinator.is_none());
        assert_eq!(s.slots, 3);

        let Reply::Status(s) = execute(&c, &info(), &Command::Pause { secs: Some(7200) }) else { panic!() };
        assert!(!s.accepting);
        assert!(matches!(s.local_pause, Some(Some(n)) if n > 7190));
        assert!(report(&Command::Pause { secs: Some(7200) }, &s).starts_with("paused for 2h00m\n"));

        let _job = c.track("10.0.0.1:4000", "compile a.c");
        let Reply::Status(s) = execute(&c, &info(), &Command::Resume) else { panic!() };
        assert!(s.accepting && s.local_pause.is_none());
        assert_eq!(s.jobs.len(), 1);
        let text = report(&Command::Status, &s);
        assert!(text.contains("state:       accepting jobs"), "{text}");
        assert!(text.contains("slots:       1 of 3 busy"), "{text}");
        assert!(text.contains("compile a.c"), "{text}");
    }

    /// Round trip through the real transport, including token checks.
    #[test]
    fn endpoint_round_trip() {
        let dir = std::env::temp_dir().join(format!("cf-ctl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = endpoint::default_path(&dir);
        let c = Control::new(Policy { slots: 2, ..Policy::default() });
        serve(Arc::clone(&c), info(), &path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            // A second helper must not take over a live endpoint.
            assert!(endpoint::bind(&path).is_err());
        }
        let s = request(std::slice::from_ref(&path), &Command::Pause { secs: None }).unwrap();
        assert!(!s.accepting);
        assert!(c.check().is_err());
        let s = request(std::slice::from_ref(&path), &Command::Resume).unwrap();
        assert!(s.accepting);

        // A wrong token is refused (the token is empty on Unix, so send one).
        let (mut conn, token) = endpoint::connect(&path).unwrap();
        let req = Request { token: format!("{token}x"), command: Command::Pause { secs: None } };
        write_frame(&mut conn, &req).unwrap();
        assert_eq!(read_frame::<_, Reply>(&mut conn).unwrap(), Reply::Error("invalid token".into()));
        assert!(c.check().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
