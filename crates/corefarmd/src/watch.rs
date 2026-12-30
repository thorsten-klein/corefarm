//! Keeping remote jobs from holding up the build.
//!
//! - Heartbeats: helpers send `Working` every [`corefarm_proto::HEARTBEAT`];
//!   a job connection that stays silent for [`Policy::stall`] counts as a
//!   stopped helper, and the job falls back to a local run.
//! - Speculation: a remote job that is late — its helper was dropped by the
//!   coordinator or marked down, or it runs far longer than comparable jobs
//!   did ([`late_after`]) — is started locally as well, and the first result
//!   wins (see `race.rs` in the wrapper).
//! - Local retry: a job that failed remotely runs once more locally, so a
//!   problem only the helper has never fails the build.
//! - [`Policy::timeout`] caps a remote attempt as a last resort.

use std::collections::{HashMap, VecDeque};
use std::net::{Shutdown, TcpStream};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use corefarm_proto::Mode;
use corefarm_proto::config::DaemonConfig;

/// Defaults of the settings below, also documented in `doc/`.
pub const DEFAULT_TIMEOUT_SECS: u64 = 300;
pub const DEFAULT_STRAGGLER_SECS: u64 = 30;
pub const DEFAULT_STALL_SECS: u64 = 10;
/// A job is late after this many times the median of comparable jobs.
pub const LATE_FACTOR: u32 = 4;
/// Durations kept per kind of job.
const SAMPLES: usize = 64;
/// Fewer samples than this: no median yet, see [`late_after`].
const MIN_SAMPLES: usize = 3;

/// Reason given when a failed remote job is retried locally.
pub const RETRY_REASON: &str = "remote failed, local retry";

#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    /// Upper bound for one remote attempt.
    pub timeout: Duration,
    /// Silence on a job connection after which the helper counts as stopped.
    pub stall: Duration,
    pub speculate: bool,
    /// Least time before a running job counts as late.
    pub straggler: Duration,
    pub retry_failed_locally: bool,
}

impl Policy {
    /// Defaults, overridden by the config file, overridden by
    /// `COREFARM_SPECULATE` and `COREFARM_RETRY_FAILED_LOCALLY` (`0` or `1`).
    /// Command line options are applied by the caller.
    pub fn new(file: &DaemonConfig) -> Policy {
        Policy {
            timeout: Duration::from_secs(file.timeout.unwrap_or(DEFAULT_TIMEOUT_SECS)),
            stall: Duration::from_secs(file.stall_timeout.unwrap_or(DEFAULT_STALL_SECS).max(3)),
            speculate: env_flag("COREFARM_SPECULATE").or(file.speculate).unwrap_or(true),
            straggler: Duration::from_secs(file.straggler_secs.unwrap_or(DEFAULT_STRAGGLER_SECS)),
            retry_failed_locally: env_flag("COREFARM_RETRY_FAILED_LOCALLY")
                .or(file.retry_failed_locally)
                .unwrap_or(true),
        }
    }
}

/// `0`/`false`/`no`/`off` or `1`/`true`/`yes`/`on`; anything else is unset.
fn env_flag(name: &str) -> Option<bool> {
    parse_flag(&std::env::var(name).ok()?)
}

/// A number from the environment; anything else is unset.
pub fn env_number(name: &str) -> Option<usize> {
    let value = std::env::var(name).ok().filter(|v| !v.trim().is_empty())?;
    let number = parse_number(&value);
    if number.is_none() {
        eprintln!("[corefarmd] {name}={value} is not a number, ignoring it");
    }
    number
}

fn parse_number(v: &str) -> Option<usize> {
    v.trim().parse().ok()
}

fn parse_flag(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "no" | "off" => Some(false),
        "1" | "true" | "yes" | "on" => Some(true),
        _ => None,
    }
}

/// When a remote job counts as late: `max(min, 4 x median)` of `samples`,
/// or `2 x min` while there are too few samples for a median.
pub fn late_after(samples: &[Duration], min: Duration) -> Duration {
    if samples.len() < MIN_SAMPLES {
        return min * 2;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    (sorted[sorted.len() / 2] * LATE_FACTOR).max(min)
}

/// What makes jobs comparable: mode and program (`Compile:gcc`, `Exec:protoc`).
pub fn job_key(mode: Mode, program: &str) -> String {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    format!("{mode:?}:{name}")
}

/// Durations of recent successful remote jobs, by [`job_key`].
#[derive(Default)]
pub struct History {
    jobs: Mutex<HashMap<String, VecDeque<Duration>>>,
}

impl History {
    pub fn record(&self, key: &str, took: Duration) {
        let mut jobs = self.jobs.lock().unwrap();
        let q = jobs.entry(key.to_owned()).or_default();
        if q.len() == SAMPLES {
            q.pop_front();
        }
        q.push_back(took);
    }

    pub fn late_after(&self, key: &str, min: Duration) -> Duration {
        let jobs = self.jobs.lock().unwrap();
        let samples: Vec<Duration> = jobs.get(key).map(|q| q.iter().copied().collect()).unwrap_or_default();
        late_after(&samples, min)
    }
}

/// Lets the thread watching a remote job abort it: shuts its helper
/// connection down, which ends any read or write on it at once.
#[derive(Default)]
pub struct Cancel {
    conn: Mutex<Option<TcpStream>>,
    cancelled: AtomicBool,
}

impl Cancel {
    /// Registers the job's connection (a clone of its socket).
    pub fn attach(&self, s: &TcpStream) {
        if let Ok(c) = s.try_clone() {
            *self.conn.lock().unwrap() = Some(c);
        }
        if self.is_cancelled() {
            self.cancel();
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(c) = self.conn.lock().unwrap().as_ref() {
            let _ = c.shutdown(Shutdown::Both);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Whether `e` is a read or write that timed out: no heartbeat in time.
pub fn is_timeout(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<std::io::Error>())
        .any(|io| matches!(io.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(parse_number(" 4 "), Some(4));
        assert_eq!(parse_number("0"), Some(0));
        for bad in ["", "-1", "4.5", "many"] {
            assert_eq!(parse_number(bad), None, "{bad}");
        }
    }

    fn secs(v: &[u64]) -> Vec<Duration> {
        v.iter().map(|s| Duration::from_secs(*s)).collect()
    }

    #[test]
    fn late_needs_a_median_and_a_minimum() {
        let min = Duration::from_secs(30);
        // No history yet: twice the minimum.
        assert_eq!(late_after(&[], min), Duration::from_secs(60));
        assert_eq!(late_after(&secs(&[1, 1]), min), Duration::from_secs(60));
        // Fast jobs: the minimum wins.
        assert_eq!(late_after(&secs(&[1, 2, 3]), min), min);
        // Slow jobs: four times the median, outliers don't move it.
        assert_eq!(late_after(&secs(&[20, 10, 600, 10, 12]), min), Duration::from_secs(48));
    }

    #[test]
    fn history_is_per_kind_and_bounded() {
        let h = History::default();
        let min = Duration::from_secs(1);
        for _ in 0..SAMPLES {
            h.record("Compile:gcc", Duration::from_secs(100));
        }
        for _ in 0..SAMPLES {
            h.record("Compile:gcc", Duration::from_secs(2));
        }
        // The old slow samples have rotated out.
        assert_eq!(h.late_after("Compile:gcc", min), Duration::from_secs(8));
        assert_eq!(h.late_after("Exec:protoc", min), Duration::from_secs(2));
    }

    #[test]
    fn keys_use_the_program_name() {
        assert_eq!(job_key(Mode::Exec, "/usr/bin/gcc"), "Exec:gcc");
        assert_eq!(job_key(Mode::Compile, "arm-none-eabi-gcc"), "Compile:arm-none-eabi-gcc");
        assert_eq!(job_key(Mode::Compile, r"C:\vs\cl.exe"), "Compile:cl.exe");
    }

    #[test]
    fn flags() {
        assert_eq!(parse_flag("0"), Some(false));
        assert_eq!(parse_flag(" Off "), Some(false));
        assert_eq!(parse_flag("yes"), Some(true));
        assert_eq!(parse_flag(""), None);
        assert_eq!(parse_flag("maybe"), None);
    }

    #[test]
    fn policy_defaults_and_file() {
        let p = Policy::new(&DaemonConfig::default());
        assert_eq!(p.timeout, Duration::from_secs(DEFAULT_TIMEOUT_SECS));
        assert_eq!(p.stall, Duration::from_secs(DEFAULT_STALL_SECS));
        assert_eq!(p.straggler, Duration::from_secs(DEFAULT_STRAGGLER_SECS));
        let file = DaemonConfig { stall_timeout: Some(1), straggler_secs: Some(5), ..Default::default() };
        let p = Policy::new(&file);
        // Below a few heartbeats would flag healthy helpers.
        assert_eq!(p.stall, Duration::from_secs(3));
        assert_eq!(p.straggler, Duration::from_secs(5));
    }

    #[test]
    fn cancel_shuts_the_connection() {
        use std::io::Read;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let s = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let _peer = l.accept().unwrap();
        let c = Cancel::default();
        c.attach(&s);
        assert!(!c.is_cancelled());
        c.cancel();
        assert!(c.is_cancelled());
        let mut r = &s;
        assert_eq!(r.read(&mut [0u8; 1]).unwrap_or(0), 0, "reads end after cancel");
    }
}
