//! Reaching `corefarmd`, starting it when it isn't running.
//!
//! When a wrapper (or `corefarm run`, or `corefarm doctor`) finds no daemon,
//! it starts one in the background: detached, as the same user, with the
//! same config file, logging to `$XDG_STATE_HOME/corefarm/corefarmd.log`.
//! A lock file makes sure only one of the many wrappers of a parallel build
//! starts it; the others wait for its socket. When starting fails, a marker
//! keeps wrappers from trying again for a minute, so a broken setup doesn't
//! start a daemon per compile.
//!
//! Off with `COREFARM_AUTOSTART=0` or `[daemon] autostart = false`.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use corefarm_proto::StubMsg;
use corefarm_proto::ipc::{self, LocalStream};
use corefarm_proto::status::BuildTag;

/// Opt-out switch.
pub const ENV: &str = "COREFARM_AUTOSTART";

/// How long to wait for a new daemon's socket. It probes its helpers before
/// listening, which takes up to the 5 s connect timeout for unreachable ones.
const WAIT_FOR_SOCKET: Duration = Duration::from_secs(10);
/// A lock older than this is left over from a crashed wrapper.
const STALE_LOCK: Duration = Duration::from_secs(20);
/// No new attempt for this long after one failed.
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// The log is rotated when it is larger than this at start.
const MAX_LOG: u64 = 10 << 20;

/// Connects to `corefarmd`, starting it first when allowed and needed. The
/// error says why there is no daemon and how to fix it, short enough for the
/// build summary's fallback reasons.
pub fn connect() -> Result<LocalStream, String> {
    let endpoint = ipc::default_endpoint();
    if let Ok(s) = ipc::connect(&endpoint) {
        return Ok(s);
    }
    if !enabled() {
        return Err(format!(
            "corefarmd not reachable at {endpoint} (auto-start is off; start it with `corefarmd &` \
             or see `corefarm doctor`)"
        ));
    }
    match start(&endpoint) {
        Ok(_) => ipc::connect(&endpoint).map_err(|e| format!("corefarmd started but not reachable: {e}")),
        Err(why) => Err(format!("corefarmd not reachable at {endpoint}: {why}")),
    }
}

/// Whether auto-start is on: `COREFARM_AUTOSTART`, then `[daemon] autostart`.
pub fn enabled() -> bool {
    match std::env::var(ENV) {
        Ok(v) if !v.is_empty() => !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"),
        _ => corefarm_proto::config::Config::load().daemon.autostart.unwrap_or(true),
    }
}

/// What [`start`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Started {
    /// This process started it.
    Here,
    /// Another wrapper started it at the same time.
    Elsewhere,
}

/// The first message of a wrapper's conversation with `corefarmd`, tagged
/// with the build it belongs to when `corefarm run` started it.
pub fn first_message(msg: StubMsg) -> StubMsg {
    match BuildTag::from_env() {
        Some(build) => StubMsg::Tagged { build, msg: Box::new(msg) },
        None => msg,
    }
}

/// For `corefarm run`: makes sure the daemon runs before the build starts
/// (so the wrappers don't race to start it), or says once why every job
/// will run locally.
pub fn announce() {
    if let Err(why) = connect() {
        eprintln!("[corefarm] {why}");
        eprintln!("[corefarm] all jobs run locally; `corefarm doctor` shows what to fix");
    }
}

/// [`corefarm_proto::status::BUILD_ENV`] for a build of `command` started here.
pub fn build_tag(command: &[String]) -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    BuildTag::new(&cwd, command).to_env()
}

/// `$XDG_STATE_HOME/corefarm` (`~/.local/state/corefarm`; Windows:
/// `%LOCALAPPDATA%\corefarm`).
pub fn state_dir() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let base = env("XDG_STATE_HOME")
        .or_else(|| env("HOME").map(|h| h.join(".local").join("state")))
        .or_else(|| env("LOCALAPPDATA"))?;
    Some(base.join("corefarm"))
}

/// Where an auto-started daemon logs.
pub fn log_path() -> Option<PathBuf> {
    state_dir().map(|d| d.join("corefarmd.log"))
}

/// Starts `corefarmd` for `endpoint` unless another process is doing so, and
/// waits until it listens.
pub fn start(endpoint: &str) -> Result<Started, String> {
    let dir = state_dir().ok_or("no state directory (set HOME or XDG_STATE_HOME)")?;
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let failed = dir.join("corefarmd.failed");
    let log = dir.join("corefarmd.log");
    if age(&failed).is_some_and(|a| a < RETRY_AFTER) {
        return Err(format!("auto-start failed less than a minute ago, see {}", log.display()));
    }
    let lock = dir.join("corefarmd.start.lock");
    let Some(_guard) = Lock::take(&lock) else {
        // Someone else is starting it.
        return wait_for(endpoint, None).map(|()| Started::Elsewhere).map_err(|_| {
            format!("another process is starting corefarmd, which isn't listening yet (log: {})", log.display())
        });
    };
    // It may have come up while we waited for the lock.
    if ipc::connect(endpoint).is_ok() {
        return Ok(Started::Elsewhere);
    }
    let result = spawn(endpoint, &log).and_then(|mut child| wait_for(endpoint, Some(&mut child)));
    match result {
        Ok(()) => {
            let _ = fs::remove_file(&failed);
            eprintln!("corefarm: started corefarmd in the background (log: {})", log.display());
            Ok(Started::Here)
        }
        Err(why) => {
            let why = match last_line(&log) {
                Some(line) => format!("{why}: {line}"),
                None => why,
            };
            let _ = fs::write(&failed, &why);
            Err(format!("auto-start failed: {why} (log: {})", log.display()))
        }
    }
}

/// The last non-empty line of the daemon's log: usually why it stopped.
fn last_line(log: &Path) -> Option<String> {
    let text = fs::read_to_string(log).ok()?;
    text.lines().rev().map(str::trim).find(|l| !l.is_empty()).map(|l| l.chars().take(200).collect())
}

/// Age of a file by its modification time.
fn age(path: &Path) -> Option<Duration> {
    let m = fs::metadata(path).ok()?.modified().ok()?;
    Some(SystemTime::now().duration_since(m).unwrap_or_default())
}

/// A lock file, removed when dropped.
struct Lock(PathBuf);

impl Lock {
    fn take(path: &Path) -> Option<Lock> {
        for _ in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(_) => return Some(Lock(path.to_owned())),
                Err(_) if age(path).is_some_and(|a| a > STALE_LOCK) => {
                    let _ = fs::remove_file(path);
                }
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// `corefarmd` next to this executable, else in `PATH`.
pub fn daemon_binary() -> Option<PathBuf> {
    let name = format!("corefarmd{}", std::env::consts::EXE_SUFFIX);
    let sibling = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(&name)));
    sibling.filter(|p| p.is_file()).or_else(|| crate::resolve_program(&name))
}

fn open_log(log: &Path) -> Result<File, String> {
    if fs::metadata(log).is_ok_and(|m| m.len() > MAX_LOG) {
        let _ = fs::rename(log, log.with_extension("log.1"));
    }
    OpenOptions::new().create(true).append(true).open(log).map_err(|e| format!("open {}: {e}", log.display()))
}

fn spawn(endpoint: &str, log: &Path) -> Result<Child, String> {
    let bin = daemon_binary().ok_or("corefarmd not found next to corefarm or in PATH")?;
    let out = open_log(log)?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(&bin);
    cmd.args(["--socket", endpoint]).stdin(Stdio::null()).stdout(out).stderr(err);
    // Nothing of the build: no preload shim, no wrapper state.
    for (k, _) in std::env::vars_os() {
        let k = k.to_string_lossy();
        let keep =
            matches!(k.as_ref(), "COREFARM_SOCKET" | "COREFARM_CONFIG" | "COREFARM_CONFIGS" | "COREFARM_LOCAL_SLOTS");
        if k == "LD_PRELOAD" || (k.starts_with("COREFARM_") && !keep) {
            cmd.env_remove(k.as_ref());
        }
    }
    // The daemon runs in another directory.
    let files = corefarm_proto::config::Config::additional();
    let files = files.iter().map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone()));
    if let Some(list) = std::env::join_paths(files).ok().filter(|l| !l.is_empty()) {
        cmd.env("COREFARM_CONFIGS", list);
    }
    cmd.current_dir(std::env::temp_dir());
    detach(&mut cmd);
    cmd.spawn().map_err(|e| format!("run {}: {e}", bin.display()))
}

/// New session without a terminal; descriptors the build left open (pipes
/// of the caller, jobserver) are not inherited, so they don't stay open for
/// the daemon's lifetime.
#[cfg(unix)]
fn detach(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            for fd in 3..1024 {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            Ok(())
        });
    }
}

/// The daemon must not keep the caller's pipes open here either: who reads the
/// output of this program would wait for the end of the daemon.
#[cfg(windows)]
fn detach(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    // Handles are small multiples of 4. Other values are refused. The standard
    // library makes the handles that a child process needs inheritable again.
    for handle in (4..0x1_0000_usize).step_by(4) {
        // SAFETY: only changes whether child processes inherit the handle.
        unsafe { SetHandleInformation(std::ptr::without_provenance_mut(handle), HANDLE_FLAG_INHERIT, 0) };
    }
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
}

#[cfg(not(any(unix, windows)))]
fn detach(_: &mut Command) {}

/// Waits until `endpoint` accepts connections. With `child`, gives up as
/// soon as it exits.
fn wait_for(endpoint: &str, mut child: Option<&mut Child>) -> Result<(), String> {
    let deadline = Instant::now() + WAIT_FOR_SOCKET;
    while Instant::now() < deadline {
        if ipc::connect(endpoint).is_ok() {
            return Ok(());
        }
        if let Some(c) = child.as_deref_mut() {
            if let Ok(Some(status)) = c.try_wait() {
                return Err(format!("corefarmd exited ({status})"));
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("corefarmd did not listen on {endpoint} within {} s", WAIT_FOR_SOCKET.as_secs()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_is_exclusive_and_released() {
        let dir = std::env::temp_dir().join(format!("cf-lock-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("l");
        let a = Lock::take(&path).expect("first lock");
        assert!(Lock::take(&path).is_none());
        drop(a);
        assert!(Lock::take(&path).is_some());
        let _ = fs::remove_dir_all(&dir);
    }
}
