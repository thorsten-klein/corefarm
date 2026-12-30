//! The agent side of automatic updates, shared by `corefarm-helper` and
//! `corefarmd` (see [`crate::update`] for the protocol).
//!
//! At start, when it connects to a coordinator, and every [`CHECK_INTERVAL`]
//! the agent asks its coordinator for a build of itself. When one
//! [applies](UpdateOffer::applies_to) and auto-update is on, or an admin asked
//! for it in the web UI, it:
//!
//! 1. downloads the program file and checks its size and SHA-256;
//! 2. stops taking new jobs and waits until none is running (a helper only as
//!    long as a job may take, so that a job that hangs can't block the update);
//! 3. replaces its executable: next to it as a temporary file renamed over
//!    the original (Unix), or by renaming the running `.exe` to `.exe.old`
//!    first (Windows; the `.old` file is removed at the next start). When the
//!    executable's directory is not writable (packaged installs), the build is
//!    kept in a staging directory instead and run from there;
//! 4. restarts itself with the same arguments: `exec` on Unix; on Windows a
//!    new process, or, under the service manager, an exit that the service's
//!    restart-on-failure setting turns into a restart.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::machine::{AUTO_UPDATE, MachineInfo};
use crate::update::{AgentBuild, PACKAGE, Sha256, UpdateOffer, binary_name, verify};
use crate::{Conn, CoordReply, CoordRequest, read_frame, write_frame, write_frame_with};

/// How often an agent asks for a newer build.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Delay of the first check, so the agent registers first.
const FIRST_CHECK: Duration = Duration::from_secs(3);
/// Exit code of a Windows service that restarts itself for an update.
pub const RESTART_EXIT_CODE: i32 = 75;

/// In the staging directory: the version that an admin asked for. The agent
/// goes back to it after a restart, also without auto-update.
const ASKED_FILE: &str = "asked";

/// When to install an offered build. Otherwise it is only logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Install {
    /// `auto_update = true`.
    Always,
    /// When an admin asks for it in the web UI.
    OnRequest,
    /// `auto_update = false`.
    Never,
}

/// What the configuration allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub install: Install,
    /// Only ever run this version (asked from the coordinator as pinned).
    pub pin: Option<String>,
}

impl Policy {
    /// `auto_update` and `update_version` of the config file.
    pub fn new(auto_update: Option<bool>, default: Install, pin: Option<String>) -> Policy {
        let install = auto_update.map_or(default, |on| if on { Install::Always } else { Install::Never });
        Policy { install, pin }
    }
}

/// Wakes the updater before the next [`CHECK_INTERVAL`]. `Some(true)`: an admin asked.
struct Wake(Mutex<Option<bool>>, Condvar);

static WAKE: Wake = Wake(Mutex::new(None), Condvar::new());

impl Wake {
    fn set(&self, asked: bool) {
        let mut w = self.0.lock().unwrap();
        *w = Some(asked || *w == Some(true));
        self.1.notify_all();
    }

    /// Waits at most `time`; returns whether an admin asked.
    fn wait(&self, time: Duration) -> bool {
        let guard = self.0.lock().unwrap();
        let (mut w, _) = self.1.wait_timeout_while(guard, time, |w| w.is_none()).unwrap();
        w.take() == Some(true)
    }
}

/// Call this when connected to a coordinator: it learns the version of this
/// agent, and may have a new build.
pub fn check_soon() {
    WAKE.set(false);
}

/// The coordinator sent [`CoordReply::UpdateNow`].
pub fn install_now() {
    WAKE.set(true);
}

/// How the updater talks to the agent about its jobs.
pub trait Drain: Send + Sync {
    /// `Some(reason)`: stop taking new jobs; `None`: take them again.
    fn drain(&self, reason: Option<String>);
    /// Jobs running or about to run.
    fn busy(&self) -> usize;
}

/// One agent's updater.
pub struct Agent {
    /// [`crate::update::HELPER`] or [`crate::update::DAEMON`].
    pub program: &'static str,
    /// The name the agent registers with.
    pub name: String,
    /// Coordinators, tried in order.
    pub coordinators: Vec<String>,
    pub tls: Option<Arc<rustls::ClientConfig>>,
    pub policy: Policy,
    /// Where builds go when the executable's directory is not writable.
    pub staging: PathBuf,
    /// Restart after this time even if a job is still running.
    pub max_wait: Option<Duration>,
}

/// Downloads the release archive for this system into `dir`, if the coordinator
/// has a newer version. Returns the offer and the file.
pub fn fetch_package(
    coordinators: Vec<String>,
    tls: Option<Arc<rustls::ClientConfig>>,
    dir: &Path,
) -> Result<Option<(UpdateOffer, PathBuf)>> {
    let policy = Policy { install: Install::Never, pin: None };
    let name = String::new();
    let agent = Agent { program: PACKAGE, name, coordinators, tls, policy, staging: dir.to_owned(), max_wait: None };
    let build = AgentBuild::current(PACKAGE, "");
    let (idx, offer) = crate::failover::first_reachable(&agent.coordinators, |a| agent.ask(a, &build))?;
    let offer = offer.with_context(|| format!("the coordinator has no package for {}", build.target))?;
    if !offer.applies_to(&build.version) {
        return Ok(None);
    }
    let file = dir.join(if cfg!(windows) { "package.zip" } else { "package.tar.gz" });
    agent.download(&agent.coordinators[idx], &build, &offer, &file)?;
    Ok(Some((offer, file)))
}

/// Starts checking for updates in the background.
pub fn spawn(agent: Agent, drain: Arc<dyn Drain>) {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            eprintln!("[{}] automatic updates off: cannot locate this program: {e}", agent.program);
            return;
        }
    };
    remove_old(&exe);
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    thread::spawn(move || {
        thread::sleep(FIRST_CHECK);
        let mut asked = WAKE.wait(Duration::ZERO);
        loop {
            if let Err(e) = agent.check(&exe, &args, &*drain, asked) {
                eprintln!("[{}] update: {e:#}", agent.program);
            }
            asked = WAKE.wait(CHECK_INTERVAL);
        }
    });
}

/// The file a Windows update moves the running executable to.
fn old_path(exe: &Path) -> PathBuf {
    let mut s = exe.as_os_str().to_owned();
    s.push(".old");
    PathBuf::from(s)
}

/// Removes what the last update left behind.
fn remove_old(exe: &Path) {
    let _ = fs::remove_file(old_path(exe));
}

impl Agent {
    fn connect(&self, addr: &str) -> Result<Box<dyn Conn>> {
        let sa = addr.to_socket_addrs()?.next().with_context(|| format!("cannot resolve {addr}"))?;
        let s = TcpStream::connect_timeout(&sa, Duration::from_secs(5))?;
        s.set_nodelay(true)?;
        s.set_read_timeout(Some(Duration::from_secs(60)))?;
        Ok(match &self.tls {
            Some(cfg) => Box::new(crate::tls::connect(cfg, s)?),
            None => Box::new(s),
        })
    }

    /// Asks one coordinator what it has for `build`.
    fn ask(&self, addr: &str, build: &AgentBuild) -> Result<Option<UpdateOffer>> {
        let mut c = self.connect(addr)?;
        // The web UI says why there is no upgrade.
        let off = self.policy.install == Install::Never;
        let about: MachineInfo = off.then(|| (AUTO_UPDATE.to_owned(), "off".to_owned())).into_iter().collect();
        let check = CoordRequest::UpdateCheck { build: build.clone(), want: self.policy.pin.clone() };
        write_frame_with(&mut c, &check, &about)?;
        // Coordinators without update support close the connection.
        match read_frame(&mut c).context("no answer (coordinator without update support?)")? {
            CoordReply::Update(offer) => Ok(offer),
            CoordReply::Rejected(why) => bail!("rejected: {why}"),
            other => bail!("unexpected reply {other:?}"),
        }
    }

    /// One round: check, and if an update applies, install it and restart.
    /// Returns only when nothing was installed. `asked`: by an admin.
    fn check(&self, exe: &Path, args: &[OsString], drain: &dyn Drain, asked: bool) -> Result<()> {
        let build = AgentBuild::current(self.program, &self.name);
        let (idx, offer) = crate::failover::first_reachable(&self.coordinators, |a| self.ask(a, &build))?;
        let Some(offer) = offer.filter(|o| o.applies_to(&build.version)) else { return Ok(()) };
        if !self.may_install(&offer, asked) {
            eprintln!(
                "[{}] update: {} is available (running {}); auto_update is off",
                self.program, offer.version, build.version
            );
            return Ok(());
        }
        let place = Placement::choose(exe, &self.staging, self.program, &build.target, &offer.version)?;
        if !place.cached(&offer) {
            eprintln!("[{}] update: downloading {} (running {})", self.program, offer.version, build.version);
            self.download(&self.coordinators[idx], &build, &offer, &place.download)?;
        }
        eprintln!("[{}] update: {} verified; waiting for running jobs to finish", self.program, offer.version);
        drain.drain(Some(format!("updating to {}", offer.version)));
        if !wait_idle(drain, self.max_wait) {
            eprintln!(
                "[{}] update: {} job(s) still running after the time limit; stopping them",
                self.program,
                drain.busy()
            );
        }
        if asked && !place.in_place {
            fs::write(self.staging.join(ASKED_FILE), &offer.version).context("remember the version")?;
        }
        let launch = match place.install() {
            Ok(launch) => launch,
            Err(e) => {
                if place.in_place {
                    let _ = fs::remove_file(&place.download);
                }
                drain.drain(None);
                return Err(e);
            }
        };
        eprintln!("[{}] update: restarting as {} ({})", self.program, offer.version, launch.display());
        let e = restart(&launch, args);
        drain.drain(None);
        Err(e)
    }

    fn may_install(&self, offer: &UpdateOffer, asked: bool) -> bool {
        match self.policy.install {
            Install::Always => true,
            Install::Never => false,
            Install::OnRequest => {
                asked || fs::read_to_string(self.staging.join(ASKED_FILE)).is_ok_and(|v| v == offer.version)
            }
        }
    }

    /// Downloads an offered build to `dest` and verifies it.
    fn download(&self, addr: &str, build: &AgentBuild, offer: &UpdateOffer, dest: &Path) -> Result<()> {
        let mut c = self.connect(addr)?;
        let req = CoordRequest::UpdateFetch {
            program: build.program.clone(),
            version: offer.version.clone(),
            target: build.target.clone(),
        };
        write_frame(&mut c, &req)?;
        let r = receive(&mut *c, offer, dest);
        if r.is_err() {
            let _ = fs::remove_file(dest);
        }
        r
    }
}

/// Writes the `UpdateData` stream to `dest` and checks it against the offer.
fn receive(c: &mut dyn Conn, offer: &UpdateOffer, dest: &Path) -> Result<()> {
    let mut f = fs::File::create(dest).with_context(|| format!("create {}", dest.display()))?;
    let (mut hash, mut size) = (Sha256::default(), 0u64);
    loop {
        match read_frame(c)? {
            CoordReply::UpdateData(chunk) if chunk.is_empty() => break,
            CoordReply::UpdateData(chunk) => {
                size += chunk.len() as u64;
                if size > offer.size {
                    bail!("download larger than the offered {} bytes", offer.size);
                }
                hash.update(&chunk);
                f.write_all(&chunk).with_context(|| format!("write {}", dest.display()))?;
            }
            CoordReply::Rejected(why) => bail!("download rejected: {why}"),
            other => bail!("unexpected reply {other:?}"),
        }
    }
    f.sync_all()?;
    drop(f);
    verify(size, &hash.finish(), offer)?;
    make_executable(dest)
}

#[cfg(unix)]
fn make_executable(p: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // Run by the same user that installs it: owner-only.
    fs::set_permissions(p, fs::Permissions::from_mode(0o700)).with_context(|| format!("chmod {}", p.display()))
}

#[cfg(not(unix))]
fn make_executable(_: &Path) -> Result<()> {
    Ok(())
}

/// Waits until no job has been running for a second, at most `limit`. Returns
/// whether that happened.
fn wait_idle(drain: &dyn Drain, limit: Option<Duration>) -> bool {
    let start = Instant::now();
    while limit.is_none_or(|l| start.elapsed() < l) {
        if drain.busy() == 0 {
            // A job may have been accepted just before the drain started.
            thread::sleep(Duration::from_secs(1));
            if drain.busy() == 0 {
                return true;
            }
        }
        thread::sleep(Duration::from_secs(1));
    }
    false
}

/// Where a new build is downloaded to and how it is put in place.
#[derive(Debug, PartialEq)]
struct Placement {
    /// The running executable.
    exe: PathBuf,
    download: PathBuf,
    /// Replace `exe` (its directory is writable), or run `download` as is.
    in_place: bool,
}

impl Placement {
    fn choose(exe: &Path, staging: &Path, program: &str, target: &str, version: &str) -> Result<Placement> {
        let dir = exe.parent().context("executable has no directory")?;
        let name = exe.file_name().context("executable has no name")?.to_string_lossy();
        let tmp = dir.join(format!(".{name}.update-{}", std::process::id()));
        if fs::File::create(&tmp).is_ok() {
            return Ok(Placement { exe: exe.to_owned(), download: tmp, in_place: true });
        }
        if cfg!(windows) && std::env::args().any(|a| a == "--service") {
            // The service manager would start the old file again.
            bail!("cannot write to {} (needed to update a service in place)", dir.display());
        }
        create_private_dir(staging)?;
        let file = binary_name(&format!("{program}-{version}"), target);
        Ok(Placement { exe: exe.to_owned(), download: staging.join(file), in_place: false })
    }

    /// A staged build from an earlier start that matches the offer.
    fn cached(&self, offer: &UpdateOffer) -> bool {
        !self.in_place
            && fs::metadata(&self.download).is_ok_and(|m| m.len() == offer.size)
            && crate::update::sha256_file(&self.download).is_ok_and(|h| h.eq_ignore_ascii_case(&offer.sha256))
    }

    /// Puts the build in place; returns what to start.
    fn install(&self) -> Result<PathBuf> {
        if !self.in_place {
            return Ok(self.download.clone());
        }
        replace(&self.exe, &self.download)?;
        Ok(self.exe.clone())
    }
}

fn create_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod {}", dir.display()))?;
    }
    Ok(())
}

/// Atomically replaces `exe` with `new` (same directory).
#[cfg(not(windows))]
fn replace(exe: &Path, new: &Path) -> Result<()> {
    fs::rename(new, exe).with_context(|| format!("replace {}", exe.display()))
}

/// A running `.exe` can't be overwritten, but it can be renamed.
#[cfg(windows)]
fn replace(exe: &Path, new: &Path) -> Result<()> {
    let old = old_path(exe);
    let _ = fs::remove_file(&old);
    fs::rename(exe, &old).with_context(|| format!("rename {} to {}", exe.display(), old.display()))?;
    if let Err(e) = fs::rename(new, exe) {
        let _ = fs::rename(&old, exe);
        return Err(e).with_context(|| format!("replace {}", exe.display()));
    }
    Ok(())
}

/// Replaces this process with `exe`; returns only on failure.
#[cfg(unix)]
fn restart(exe: &Path, args: &[OsString]) -> anyhow::Error {
    use std::os::unix::process::CommandExt;
    let e = std::process::Command::new(exe).args(args).exec();
    anyhow::anyhow!("cannot start {}: {e}", exe.display())
}

#[cfg(not(unix))]
fn restart(exe: &Path, args: &[OsString]) -> anyhow::Error {
    if std::env::args().any(|a| a == "--service") {
        // Not a clean stop: the service manager restarts the service.
        std::process::exit(RESTART_EXIT_CODE);
    }
    match std::process::Command::new(exe).args(args).spawn() {
        Ok(_) => std::process::exit(0),
        Err(e) => anyhow::anyhow!("cannot start {}: {e}", exe.display()),
    }
}

/// Per-user state directory for staged builds of `corefarmd`:
/// `$XDG_STATE_HOME/corefarm/update`, `~/.local/state/corefarm/update`, or
/// `%LOCALAPPDATA%\corefarm\update`.
pub fn default_staging_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state")))
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir)
        .join("corefarm")
        .join("update")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::sha256_hex;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("corefarm-updater-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn offer(data: &[u8]) -> UpdateOffer {
        UpdateOffer { version: "9.9.9".into(), sha256: sha256_hex(data), size: data.len() as u64, pinned: false }
    }

    /// A coordinator that answers one `UpdateFetch` with `chunks`.
    fn serve_chunks(chunks: Vec<Vec<u8>>) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let _: CoordRequest = read_frame(&mut s).unwrap();
            for c in chunks {
                write_frame(&mut s, &CoordReply::UpdateData(c)).unwrap();
            }
        });
        addr
    }

    fn agent() -> Agent {
        Agent {
            program: crate::update::HELPER,
            name: "h".into(),
            coordinators: vec![],
            tls: None,
            policy: Policy { install: Install::Always, pin: None },
            staging: std::env::temp_dir(),
            max_wait: None,
        }
    }

    #[test]
    fn downloads_and_verifies() {
        let dir = temp_dir("download");
        let data = vec![42u8; 3 * 1000];
        let build = AgentBuild::current(crate::update::HELPER, "h");
        let dest = dir.join("new");
        let addr = serve_chunks(vec![data[..1000].to_vec(), data[1000..].to_vec(), vec![]]);
        agent().download(&addr, &build, &offer(&data), &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), data);

        // A corrupted download is refused and removed.
        let addr = serve_chunks(vec![vec![43u8; 3000], vec![]]);
        let e = agent().download(&addr, &build, &offer(&data), &dest).unwrap_err();
        assert!(format!("{e:#}").contains("checksum"), "{e:#}");
        assert!(!dest.exists());

        // More than offered: refused before it fills the disk.
        let addr = serve_chunks(vec![vec![42u8; 4000], vec![]]);
        let e = agent().download(&addr, &build, &offer(&data), &dest).unwrap_err();
        assert!(format!("{e:#}").contains("larger"), "{e:#}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replaces_in_place_or_stages() {
        let dir = temp_dir("place");
        let exe = dir.join("corefarm-helper");
        fs::write(&exe, b"old").unwrap();
        let p = Placement::choose(&exe, &dir.join("staging"), "corefarm-helper", "x86_64-unknown-linux-gnu", "9.9.9")
            .unwrap();
        assert!(p.in_place);
        assert_eq!(p.download.parent(), Some(dir.as_path()));
        fs::write(&p.download, b"new").unwrap();
        assert_eq!(p.install().unwrap(), exe);
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert!(!p.download.exists());

        let staged = Placement {
            exe: exe.clone(),
            download: dir.join("staging").join("corefarm-helper-9.9.9"),
            in_place: false,
        };
        fs::create_dir_all(dir.join("staging")).unwrap();
        fs::write(&staged.download, b"newer").unwrap();
        assert!(staged.cached(&offer(b"newer")));
        assert!(!staged.cached(&offer(b"other")));
        assert_eq!(staged.install().unwrap(), staged.download);
        assert_eq!(fs::read(&exe).unwrap(), b"new", "a staged build leaves the executable alone");
        remove_old(&exe);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn installs_when_asked_unless_forbidden() {
        let policy = |auto| Policy::new(auto, Install::OnRequest, None);
        let dir = temp_dir("asked");
        let may = |auto, asked| {
            Agent { policy: policy(auto), staging: dir.clone(), ..agent() }.may_install(&offer(b"x"), asked)
        };
        assert!(may(Some(true), false));
        assert!(!may(Some(false), true));
        assert!(!may(None, false));
        assert!(may(None, true));
        // After a restart it goes back to the version that was asked for, but to no other.
        fs::write(dir.join(ASKED_FILE), "9.9.8").unwrap();
        assert!(!may(None, false));
        fs::write(dir.join(ASKED_FILE), "9.9.9").unwrap();
        assert!(may(None, false));
        assert!(!may(Some(false), false));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_request_is_not_lost() {
        let wake = Wake(Mutex::new(None), Condvar::new());
        assert!(!wake.wait(Duration::ZERO));
        wake.set(true);
        wake.set(false);
        assert!(wake.wait(Duration::from_secs(60)), "returns at once");
        assert!(!wake.wait(Duration::ZERO), "only once");
    }

    struct Jobs(AtomicUsize);

    impl Drain for Jobs {
        fn drain(&self, _: Option<String>) {}
        fn busy(&self) -> usize {
            // Counts down: busy for a few polls, then idle.
            let n = self.0.load(Ordering::Relaxed);
            self.0.store(n.saturating_sub(1), Ordering::Relaxed);
            n.min(1)
        }
    }

    #[test]
    fn waits_for_jobs() {
        let jobs = Jobs(AtomicUsize::new(2));
        assert!(wait_idle(&jobs, None));
        assert_eq!(jobs.0.load(Ordering::Relaxed), 0);
        assert_eq!(old_path(Path::new("a/b.exe")), PathBuf::from("a/b.exe.old"));
    }

    #[test]
    fn does_not_wait_forever_for_a_job() {
        let jobs = Jobs(AtomicUsize::new(usize::MAX));
        assert!(!wait_idle(&jobs, Some(Duration::from_millis(1))));
    }
}
