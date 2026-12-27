//! Speculative local run of a late remote job.
//!
//! When `corefarmd` says a remote job is late (`DaemonMsg::Speculate`), the
//! wrapper starts the same command locally and keeps whichever result comes
//! first:
//!
//! - local first: its output is used; the daemon is told (`LocalDone`) and
//!   drops the remote attempt, whose result is never applied;
//! - remote first and successful: the local run is killed (its whole process
//!   group, then waiting until it is gone) before the remote outputs are
//!   written, so a late local process can't overwrite them;
//! - remote failed, or the daemon gave up on it: the local run decides.
//!
//! The local run gets no stdin (remote jobs don't either) and its output is
//! held back until it wins, so only one result ever reaches the terminal.

use std::ffi::OsString;
use std::io::Read;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use corefarm_proto::ipc::LocalStream;
use corefarm_proto::{DaemonMsg, exit_code, read_frame};

/// Fallback reason when the local run simply finished first.
pub const LOCAL_FIRST: &str = "slow or unresponsive helper, local run finished first";

pub enum Winner {
    /// The remote result, to apply as usual.
    Remote(DaemonMsg),
    /// The local run: exit code, stdout and stderr, and why it was used.
    Local { code: i32, stdout: Vec<u8>, stderr: Vec<u8>, reason: String },
}

/// Runs `argv` locally while waiting for the daemon's answer on `sock`.
pub fn race(sock: &LocalStream, argv: &[OsString]) -> std::io::Result<Winner> {
    let mut local = match Local::spawn(argv) {
        Ok(l) => l,
        // Can't run it here: the remote attempt is all there is.
        Err(_) => return Ok(Winner::Remote(read_frame(&mut &*sock).map_err(std::io::Error::other)?)),
    };
    let daemon = daemon_answer(sock)?;
    let mut reason = LOCAL_FIRST.to_owned();
    loop {
        if let Some(status) = local.child.try_wait()? {
            return Ok(local.finish(status, reason));
        }
        match daemon.recv_timeout(POLL) {
            Ok(Ok(DaemonMsg::Done(r))) if r.exit_code == 0 => return Ok(local.lose(DaemonMsg::Done(r))),
            Ok(Ok(DaemonMsg::ExecDone(r))) if r.exit_code == 0 => return Ok(local.lose(DaemonMsg::ExecDone(r))),
            Ok(Ok(DaemonMsg::Fallback(why))) => reason = why,
            Ok(Ok(DaemonMsg::Done(_) | DaemonMsg::ExecDone(_))) => reason = "remote failed, local retry".into(),
            // Daemon gone or confused: the local run is the result.
            Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
        }
        // Nothing more will come from the daemon.
        let status = local.child.wait()?;
        return Ok(local.finish(status, reason));
    }
}

const POLL: Duration = Duration::from_millis(20);

/// The daemon's next message, read on its own thread.
fn daemon_answer(sock: &LocalStream) -> std::io::Result<mpsc::Receiver<anyhow::Result<DaemonMsg>>> {
    let mut reader = sock.try_clone()?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(read_frame::<_, DaemonMsg>(&mut reader));
    });
    Ok(rx)
}

struct Local {
    child: Child,
    stdout: JoinHandle<Vec<u8>>,
    stderr: JoinHandle<Vec<u8>>,
}

impl Local {
    fn spawn(argv: &[OsString]) -> std::io::Result<Local> {
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd.spawn()?;
        #[cfg(unix)]
        signals::forward_to(child.id() as i32);
        let stdout = collect(child.stdout.take());
        let stderr = collect(child.stderr.take());
        Ok(Local { child, stdout, stderr })
    }

    fn finish(self, status: ExitStatus, reason: String) -> Winner {
        let stdout = self.stdout.join().unwrap_or_default();
        let stderr = self.stderr.join().unwrap_or_default();
        Winner::Local { code: exit_code(status), stdout, stderr, reason }
    }

    /// The remote result won: stop the local run for good before it is applied.
    fn lose(mut self, remote: DaemonMsg) -> Winner {
        kill(&mut self.child);
        Winner::Remote(remote)
    }
}

fn collect<R: Read + Send + 'static>(pipe: Option<R>) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    })
}

#[cfg(unix)]
fn kill(child: &mut Child) {
    let group = child.id() as i32;
    // SAFETY: plain syscalls on a process group this process created.
    unsafe { libc::killpg(group, libc::SIGKILL) };
    let _ = child.wait();
    // Compiler drivers run helpers (cc1, as) in the same group; wait until
    // the last one is gone, so none writes an output after this returns.
    for _ in 0..100 {
        if unsafe { libc::killpg(group, 0) } != 0 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(not(unix))]
fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// The local run has its own process group (so it can be killed as a
/// whole), which also keeps terminal signals from reaching it. While it
/// runs, Ctrl-C and friends are passed on to it before the wrapper exits.
#[cfg(unix)]
mod signals {
    use std::sync::atomic::{AtomicI32, Ordering};

    static GROUP: AtomicI32 = AtomicI32::new(0);

    extern "C" fn pass_on(sig: libc::c_int) {
        let group = GROUP.load(Ordering::Relaxed);
        // SAFETY: async-signal-safe calls only.
        unsafe {
            if group > 0 {
                libc::killpg(group, sig);
            }
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }

    pub fn forward_to(group: i32) {
        GROUP.store(group, Ordering::Relaxed);
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
            // SAFETY: installs a handler that only uses async-signal-safe calls.
            unsafe { libc::signal(sig, pass_on as extern "C" fn(libc::c_int) as libc::sighandler_t) };
        }
    }
}
