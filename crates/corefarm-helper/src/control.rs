//! Runtime control of what a helper offers: slot count, schedule windows,
//! auto-yield under local load, a local pause (`corefarm-helper pause`), and
//! settings pushed by a coordinator.

use std::collections::BTreeMap;
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use corefarm_proto::failover::{self, RECHECK_PRIMARY};
use corefarm_proto::{
    Conn, CoordReply, CoordRequest, HelperInfo, HelperStatus, PROTOCOL_VERSION, RunningJob, read_frame,
    read_frame_with, write_frame_with,
};

/// How often the helper re-evaluates its state and reports to the coordinator.
pub const TICK: Duration = Duration::from_secs(2);

// ---------------------------------------------------------------------------
// Slots
// ---------------------------------------------------------------------------

struct SlotState {
    total: usize,
    running: usize,
}

/// A counting semaphore whose size can change while jobs run.
pub struct Slots {
    state: Mutex<SlotState>,
    cv: Condvar,
}

pub struct SlotGuard<'a>(&'a Slots);

impl Slots {
    pub fn new(total: usize) -> Slots {
        Slots { state: Mutex::new(SlotState { total, running: 0 }), cv: Condvar::new() }
    }

    pub fn acquire(&self) -> SlotGuard<'_> {
        let mut st = self.state.lock().unwrap();
        while st.running >= st.total {
            st = self.cv.wait(st).unwrap();
        }
        st.running += 1;
        SlotGuard(self)
    }

    /// Changes the number of slots. Running jobs above a lower limit finish;
    /// no new ones start until the count is below it.
    pub fn set_total(&self, total: usize) {
        self.state.lock().unwrap().total = total;
        self.cv.notify_all();
    }

    pub fn total(&self) -> usize {
        self.state.lock().unwrap().total
    }

    pub fn running(&self) -> usize {
        self.state.lock().unwrap().running
    }
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().running -= 1;
        self.0.cv.notify_all();
    }
}

// ---------------------------------------------------------------------------
// Schedule
// ---------------------------------------------------------------------------

/// A daily time window in minutes since midnight; `start > end` wraps
/// around midnight (`18:00-08:00`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    start: u32,
    end: u32,
}

impl Window {
    pub fn parse(s: &str) -> Result<Window> {
        let (a, b) = s.split_once('-').with_context(|| format!("schedule {s:?}: expected HH:MM-HH:MM"))?;
        let minutes = |t: &str| -> Result<u32> {
            let (h, m) = t.trim().split_once(':').with_context(|| format!("schedule {s:?}: bad time {t:?}"))?;
            let (h, m): (u32, u32) = (h.parse()?, m.parse()?);
            if h > 24 || m > 59 || (h == 24 && m > 0) {
                bail!("schedule {s:?}: bad time {t:?}");
            }
            Ok(h * 60 + m)
        };
        Ok(Window { start: minutes(a)?, end: minutes(b)? })
    }

    pub fn contains(&self, minute: u32) -> bool {
        if self.start <= self.end {
            (self.start..self.end).contains(&minute)
        } else {
            minute >= self.start || minute < self.end
        }
    }
}

/// Minutes since local midnight.
#[cfg(unix)]
fn local_minute() -> u32 {
    // SAFETY: localtime_r writes only into `tm`.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        (tm.tm_hour * 60 + tm.tm_min) as u32
    }
}

/// Minutes since midnight, UTC (no time zone support on this platform yet).
#[cfg(not(unix))]
fn local_minute() -> u32 {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    ((secs / 60) % (24 * 60)) as u32
}

// ---------------------------------------------------------------------------
// Machine state
// ---------------------------------------------------------------------------

fn cpus() -> f64 {
    thread::available_parallelism().map(std::num::NonZero::get).unwrap_or(1) as f64
}

/// One-minute load average per CPU, if the platform reports it.
#[cfg(unix)]
fn load_per_cpu() -> Option<f64> {
    let mut avg = [0f64; 3];
    // SAFETY: writes at most 1 value into `avg`.
    let n = unsafe { libc::getloadavg(avg.as_mut_ptr(), 1) };
    (n == 1).then(|| avg[0] / cpus())
}

#[cfg(not(unix))]
fn load_per_cpu() -> Option<f64> {
    None
}

/// Available memory in MB (Linux).
fn free_mem_mb() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text.lines().find(|l| l.starts_with("MemAvailable:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024)
}

pub fn host_name() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: gethostname writes at most buf.len() bytes.
        if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(s) = std::str::from_utf8(&buf[..end]) {
                if !s.is_empty() {
                    return s.to_owned();
                }
            }
        }
    }
    std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "helper".into())
}

// ---------------------------------------------------------------------------
// Control
// ---------------------------------------------------------------------------

/// Local policy from the command line or config file.
#[derive(Debug, Clone, Default)]
pub struct Policy {
    pub slots: usize,
    pub schedule: Vec<Window>,
    pub max_load: Option<f64>,
}

/// Settings pushed by the coordinator.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Remote {
    enabled: bool,
    slots: Option<u32>,
}

/// A pause requested on this machine. `until: None` lasts until `resume`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalPause {
    pub until: Option<Instant>,
}

impl LocalPause {
    /// Why the helper is paused at `now`, or `None` once the pause is over.
    pub fn reason(&self, now: Instant) -> Option<String> {
        match self.until {
            None => Some("local pause until resumed".into()),
            Some(until) if until > now => Some(format!("local pause ({} left)", format_duration(until - now))),
            Some(_) => None,
        }
    }
}

/// `1h05m`, `12m30s`, `45s`: short enough for a status line.
pub fn format_duration(d: Duration) -> String {
    // Round up: "for 0s" while still paused would be confusing.
    let secs = d.as_secs() + u64::from(d.subsec_nanos() > 0);
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    match (h, m) {
        (0, 0) => format!("{s}s"),
        (0, _) => format!("{m}m{s:02}s"),
        _ => format!("{h}h{m:02}m"),
    }
}

/// Why a canceled job has no result.
pub const CANCELED: &str = "canceled in the coordinator";

/// A canceled job that is still there after this time waits for its initiator.
const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// What it takes to cancel a running job.
#[derive(Debug, Default)]
pub struct Cancel(Mutex<CancelState>);

#[derive(Debug, Default)]
struct CancelState {
    asked: bool,
    program: Option<u32>,
    conn: Option<TcpStream>,
}

impl Cancel {
    pub fn asked(&self) -> bool {
        self.0.lock().unwrap().asked
    }

    /// The connection to the initiator of this job. Only Linux runs jobs that
    /// can wait for it.
    #[cfg(target_os = "linux")]
    pub fn connection(&self, conn: TcpStream) {
        self.0.lock().unwrap().conn = Some(conn);
    }

    /// The job's program runs now, until [`Cancel::ended`].
    pub fn started(&self, pid: u32) {
        let mut s = self.0.lock().unwrap();
        s.program = Some(pid);
        if s.asked {
            kill_programs(pid);
        }
    }

    pub fn ended(&self) {
        self.0.lock().unwrap().program = None;
    }

    /// Like [`Command::output`], but the program can be canceled.
    pub fn output(&self, cmd: &mut Command) -> std::io::Result<Output> {
        let child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        self.started(child.id());
        let out = child.wait_with_output();
        self.ended();
        out
    }

    fn kill(&self) {
        let mut s = self.0.lock().unwrap();
        s.asked = true;
        if let Some(pid) = s.program {
            kill_programs(pid);
        }
    }

    fn disconnect(&self) {
        if let Some(conn) = &self.0.lock().unwrap().conn {
            let _ = conn.shutdown(Shutdown::Both);
        }
    }
}

#[cfg(target_os = "linux")]
fn kill_programs(pid: u32) {
    crate::proxy::kill_job(pid as i32);
}

#[cfg(all(unix, not(target_os = "linux")))]
fn kill_programs(pid: u32) {
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
}

#[cfg(windows)]
fn kill_programs(pid: u32) {
    let _ = Command::new("taskkill").args(["/F", "/T", "/PID", &pid.to_string()]).output();
}

/// One job running on this helper, for `corefarm-helper status` and the web UI.
#[derive(Debug, Clone)]
pub struct JobInfo {
    pub peer: String,
    pub label: String,
    pub started: Instant,
    cancel: Arc<Cancel>,
}

/// Removes a job from the list of running jobs when dropped.
pub struct JobGuard<'a> {
    control: &'a Control,
    id: u64,
    pub cancel: Arc<Cancel>,
}

impl Drop for JobGuard<'_> {
    fn drop(&mut self) {
        self.control.jobs.lock().unwrap().remove(&self.id);
        // Closes the connection with the job, even if a cancel still waits.
        self.cancel.0.lock().unwrap().conn = None;
    }
}

/// State of the connection to the coordinator, for `corefarm-helper status`.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkState {
    pub addr: String,
    pub connected: bool,
    pub error: Option<String>,
}

pub struct Control {
    pub slots: Slots,
    policy: Policy,
    remote: Mutex<Remote>,
    accepting: AtomicBool,
    reason: Mutex<Option<String>>,
    local_pause: Mutex<Option<LocalPause>>,
    /// Set while an update waits for running jobs; wins over everything.
    draining: Mutex<Option<String>>,
    jobs: Mutex<BTreeMap<u64, JobInfo>>,
    next_job: AtomicU64,
    link: Mutex<Option<LinkState>>,
}

/// Decides whether to take jobs, given the policy and current readings.
/// `load` excludes the helper's own jobs.
pub fn decide(policy: &Policy, enabled: bool, minute: u32, load: Option<f64>) -> Result<(), String> {
    if !enabled {
        return Err("disabled in the coordinator".into());
    }
    if !policy.schedule.is_empty() && !policy.schedule.iter().any(|w| w.contains(minute)) {
        return Err("outside the schedule".into());
    }
    if let (Some(max), Some(load)) = (policy.max_load, load) {
        if load > max {
            return Err(format!("machine busy (load {load:.2} per CPU > {max})"));
        }
    }
    Ok(())
}

impl Control {
    pub fn new(policy: Policy) -> Arc<Control> {
        Arc::new(Control {
            slots: Slots::new(policy.slots),
            policy,
            remote: Mutex::new(Remote { enabled: true, slots: None }),
            accepting: AtomicBool::new(true),
            reason: Mutex::new(None),
            local_pause: Mutex::new(None),
            draining: Mutex::new(None),
            jobs: Mutex::new(BTreeMap::new()),
            // Ids differ after a restart, so a late cancel can't hit another job.
            next_job: AtomicU64::new(SystemTime::UNIX_EPOCH.elapsed().map_or(0, |t| t.as_millis() as u64)),
            link: Mutex::new(None),
        })
    }

    /// Stops taking new jobs, for `duration` or until [`Control::resume`].
    /// Running jobs finish. Takes effect immediately.
    pub fn pause(&self, duration: Option<Duration>) {
        *self.local_pause.lock().unwrap() = Some(LocalPause { until: duration.map(|d| Instant::now() + d) });
        self.tick();
    }

    /// Ends a local pause. Other reasons to pause (schedule, load,
    /// coordinator) still apply.
    pub fn resume(&self) {
        *self.local_pause.lock().unwrap() = None;
        self.tick();
    }

    pub fn local_pause(&self) -> Option<LocalPause> {
        *self.local_pause.lock().unwrap()
    }

    /// The local pause's reason, clearing the pause once it has expired.
    fn local_pause_reason(&self, now: Instant) -> Option<String> {
        let mut pause = self.local_pause.lock().unwrap();
        let reason = pause.as_ref().and_then(|p| p.reason(now));
        if reason.is_none() && pause.take().is_some() {
            eprintln!("[corefarm-helper] local pause ended");
        }
        reason
    }

    /// Registers a running job until the guard is dropped.
    pub fn track(&self, peer: &str, label: &str) -> JobGuard<'_> {
        let id = self.next_job.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(Cancel::default());
        let info = JobInfo {
            peer: peer.to_owned(),
            label: label.to_owned(),
            started: Instant::now(),
            cancel: Arc::clone(&cancel),
        };
        self.jobs.lock().unwrap().insert(id, info);
        JobGuard { control: self, id, cancel }
    }

    /// Stops a running job. Its initiator then runs it itself.
    pub fn cancel(&self, id: u64) {
        let Some(job) = self.jobs.lock().unwrap().get(&id).cloned() else { return };
        if job.cancel.asked() {
            return;
        }
        eprintln!("[corefarm-helper] {} {} {CANCELED}", job.peer, job.label);
        thread::spawn(move || {
            job.cancel.kill();
            thread::sleep(CANCEL_GRACE);
            job.cancel.disconnect();
        });
    }

    fn running_jobs(&self) -> Vec<RunningJob> {
        let jobs = self.jobs.lock().unwrap();
        jobs.iter()
            .map(|(id, j)| RunningJob {
                id: *id,
                label: j.label.clone(),
                peer: j.peer.clone(),
                millis: j.started.elapsed().as_millis() as u64,
            })
            .collect()
    }

    /// Running jobs, oldest first.
    pub fn jobs(&self) -> Vec<JobInfo> {
        self.jobs.lock().unwrap().values().cloned().collect()
    }

    pub fn link(&self) -> Option<LinkState> {
        self.link.lock().unwrap().clone()
    }

    fn set_link(&self, addr: &str, connected: bool, error: Option<String>) {
        *self.link.lock().unwrap() = Some(LinkState { addr: addr.to_owned(), connected, error });
    }

    /// `Err(reason)` while the helper doesn't take new jobs.
    pub fn check(&self) -> Result<(), String> {
        if self.accepting.load(Ordering::Relaxed) {
            Ok(())
        } else {
            Err(self.reason.lock().unwrap().clone().unwrap_or_else(|| "paused".into()))
        }
    }

    fn own_load(&self) -> f64 {
        self.slots.running() as f64 / cpus()
    }

    /// Re-evaluates schedule, load and coordinator settings.
    pub fn tick(&self) -> HelperStatus {
        let remote = *self.remote.lock().unwrap();
        let slots = remote.slots.map(|n| n as usize).unwrap_or(self.policy.slots);
        if self.slots.total() != slots {
            self.slots.set_total(slots);
        }
        let load = load_per_cpu().map(|l| (l - self.own_load()).max(0.0));
        // A local pause wins: the person at this machine asked for it.
        let paused = self.draining.lock().unwrap().clone().or_else(|| self.local_pause_reason(Instant::now()));
        let verdict = match paused {
            Some(why) => Err(why),
            None => decide(&self.policy, remote.enabled && slots > 0, local_minute(), load),
        };
        let was = self.accepting.swap(verdict.is_ok(), Ordering::Relaxed);
        let reason = verdict.err();
        if was != reason.is_none() {
            match &reason {
                Some(r) => eprintln!("[corefarm-helper] paused: {r}"),
                None => eprintln!("[corefarm-helper] accepting jobs again"),
            }
        }
        *self.reason.lock().unwrap() = reason.clone();
        HelperStatus {
            running: self.slots.running() as u32,
            slots: slots as u32,
            load: load.unwrap_or(0.0),
            free_mem_mb: free_mem_mb(),
            accepting: reason.is_none(),
            paused_reason: reason,
        }
    }

    fn apply(&self, enabled: bool, slots: Option<u32>) {
        let new = Remote { enabled, slots };
        let mut r = self.remote.lock().unwrap();
        if *r != new {
            eprintln!(
                "[corefarm-helper] coordinator: {}, slots: {}",
                if enabled { "enabled" } else { "disabled" },
                slots.map(|n| n.to_string()).unwrap_or_else(|| format!("{} (own setting)", self.policy.slots))
            );
            *r = new;
        }
    }
}

/// Updates stop new jobs and wait for running ones (see `corefarm_proto::updater`).
impl corefarm_proto::updater::Drain for Control {
    fn drain(&self, reason: Option<String>) {
        *self.draining.lock().unwrap() = reason;
        self.tick();
    }

    fn busy(&self) -> usize {
        self.slots.running().max(self.jobs.lock().unwrap().len())
    }
}

/// Re-evaluates the state every [`TICK`] (when there is no coordinator).
pub fn spawn_monitor(control: Arc<Control>) {
    thread::spawn(move || {
        loop {
            control.tick();
            thread::sleep(TICK);
        }
    });
}

/// How to reach and register with the coordinator.
pub struct CoordinatorLink {
    /// Tried in order; see [`failover`].
    pub addrs: Vec<String>,
    pub pool: Option<String>,
    pub name: String,
    pub port: u16,
    pub advertise: Option<String>,
    pub info: HelperInfo,
    pub tls: Option<Arc<rustls::ClientConfig>>,
}

/// Keeps a connection to the first coordinator that answers, reporting
/// status every [`TICK`] and applying the settings it sends back.
/// Reconnects on errors; while none answers, the last settings stay.
pub fn spawn_coordinator(control: Arc<Control>, link: CoordinatorLink) {
    control.set_link(&link.addrs.join(","), false, None);
    thread::spawn(move || {
        let mut logged = false;
        loop {
            match session(&control, &link, &mut logged) {
                // Back from a standby: try the first coordinator right away.
                Ok(()) => continue,
                Err(e) => {
                    control.set_link(&link.addrs.join(","), false, Some(format!("{e:#}")));
                    if !logged {
                        eprintln!("[corefarm-helper] coordinator: {e:#}");
                        logged = true;
                    }
                    control.tick();
                }
            }
            thread::sleep(Duration::from_secs(5));
        }
    });
}

fn connect(addr: &str, tls: &Option<Arc<rustls::ClientConfig>>) -> Result<Box<dyn Conn>> {
    let sa = addr.to_socket_addrs()?.next().with_context(|| format!("cannot resolve {addr}"))?;
    let s = TcpStream::connect_timeout(&sa, Duration::from_secs(5))?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    Ok(match tls {
        Some(cfg) => Box::new(corefarm_proto::tls::connect(cfg, s)?),
        None => Box::new(s),
    })
}

fn register(addr: &str, link: &CoordinatorLink) -> Result<Box<dyn Conn>> {
    let mut c = connect(addr, &link.tls)?;
    write_frame_with(
        &mut c,
        &CoordRequest::HelperRegister {
            version: PROTOCOL_VERSION,
            name: link.name.clone(),
            port: link.port,
            advertise: link.advertise.clone(),
            info: link.info.clone(),
            pool: link.pool.clone(),
        },
        &corefarm_proto::machine::info(),
    )?;
    match read_frame(&mut c)? {
        CoordReply::Welcome => Ok(c),
        CoordReply::Rejected(why) => bail!("rejected: {why}"),
        other => bail!("unexpected reply {other:?}"),
    }
}

/// Returns `Ok` after [`RECHECK_PRIMARY`] on a standby coordinator.
fn session(control: &Control, link: &CoordinatorLink, logged: &mut bool) -> Result<()> {
    let (idx, mut c) = failover::first_reachable(&link.addrs, |a| register(a, link))?;
    let standby = if idx > 0 { " (standby)" } else { "" };
    eprintln!("[corefarm-helper] registered with coordinator {}{standby} as {}", link.addrs[idx], link.name);
    control.set_link(&link.addrs[idx], true, None);
    corefarm_proto::updater::check_soon();
    *logged = false;
    let since = Instant::now();
    loop {
        if idx > 0 && since.elapsed() >= RECHECK_PRIMARY {
            return Ok(());
        }
        write_frame_with(&mut c, &CoordRequest::HelperStatus(control.tick()), &control.running_jobs())?;
        let (reply, cancel): (_, Vec<u64>) = read_frame_with(&mut c)?;
        for id in cancel {
            control.cancel(id);
        }
        match reply {
            CoordReply::HelperSettings { enabled, slots } => {
                control.apply(enabled, slots);
                control.tick();
            }
            CoordReply::UpdateNow => corefarm_proto::updater::install_now(),
            other => bail!("unexpected reply {other:?}"),
        }
        thread::sleep(TICK);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows() {
        let night = Window::parse("18:00-08:00").unwrap();
        assert!(night.contains(23 * 60));
        assert!(night.contains(7 * 60 + 59));
        assert!(!night.contains(8 * 60));
        assert!(!night.contains(12 * 60));
        let day = Window::parse("09:30-17:00").unwrap();
        assert!(day.contains(9 * 60 + 30));
        assert!(!day.contains(17 * 60));
        assert!(Window::parse("25:00-01:00").is_err());
        assert!(Window::parse("0900-1000").is_err());
        assert!(Window::parse("00:00-24:00").unwrap().contains(23 * 60 + 59));
    }

    #[test]
    fn decisions() {
        let p = Policy { slots: 4, schedule: vec![Window::parse("18:00-08:00").unwrap()], max_load: Some(0.5) };
        assert!(decide(&p, true, 20 * 60, Some(0.1)).is_ok());
        assert!(decide(&p, true, 12 * 60, Some(0.1)).unwrap_err().contains("schedule"));
        assert!(decide(&p, true, 20 * 60, Some(0.9)).unwrap_err().contains("busy"));
        assert!(decide(&p, false, 20 * 60, Some(0.1)).unwrap_err().contains("disabled"));
        // Unknown load never blocks.
        assert!(decide(&p, true, 20 * 60, None).is_ok());
        assert!(decide(&Policy::default(), true, 0, Some(5.0)).is_ok());
    }

    #[test]
    fn slots_resize_while_busy() {
        let s = Arc::new(Slots::new(1));
        let g = s.acquire();
        s.set_total(2);
        let g2 = s.acquire();
        assert_eq!(s.running(), 2);
        s.set_total(1);
        drop(g);
        // Still at the new limit: a third acquire would block.
        assert_eq!(s.running(), 1);
        let s2 = Arc::clone(&s);
        let t = thread::spawn(move || {
            let _g = s2.acquire();
        });
        thread::sleep(Duration::from_millis(50));
        assert!(!t.is_finished());
        drop(g2);
        t.join().unwrap();
    }

    #[test]
    fn coordinator_settings_apply() {
        let c = Control::new(Policy { slots: 4, ..Policy::default() });
        assert_eq!(c.tick().slots, 4);
        c.apply(true, Some(2));
        assert_eq!(c.tick().slots, 2);
        assert_eq!(c.slots.total(), 2);
        c.apply(false, None);
        let st = c.tick();
        assert!(!st.accepting);
        assert!(c.check().unwrap_err().contains("disabled"));
        c.apply(true, Some(0));
        assert!(!c.tick().accepting, "zero slots means paused");
    }

    #[test]
    fn local_pause_expires() {
        let now = Instant::now();
        assert_eq!(LocalPause { until: None }.reason(now).unwrap(), "local pause until resumed");
        let p = LocalPause { until: Some(now + Duration::from_secs(7200)) };
        assert_eq!(p.reason(now).unwrap(), "local pause (2h00m left)");
        assert_eq!(p.reason(now + Duration::from_secs(7199)).unwrap(), "local pause (1s left)");
        assert!(p.reason(now + Duration::from_secs(7200)).is_none());
    }

    #[test]
    fn durations_format() {
        assert_eq!(format_duration(Duration::from_secs(45)), "45s");
        assert_eq!(format_duration(Duration::from_millis(500)), "1s");
        assert_eq!(format_duration(Duration::from_secs(750)), "12m30s");
        assert_eq!(format_duration(Duration::from_secs(3900)), "1h05m");
    }

    #[test]
    fn pause_and_resume() {
        let c = Control::new(Policy { slots: 2, ..Policy::default() });
        c.pause(None);
        assert!(c.check().unwrap_err().contains("local pause"));
        assert!(!c.tick().accepting);
        c.resume();
        assert!(c.check().is_ok());
        // A timed pause ends by itself at the next tick after it expires.
        c.pause(Some(Duration::from_millis(100)));
        assert!(c.check().is_err());
        thread::sleep(Duration::from_millis(150));
        assert!(c.tick().accepting);
        assert!(c.local_pause().is_none());
        // Resuming doesn't override the coordinator.
        c.apply(false, None);
        c.pause(None);
        c.resume();
        assert!(c.check().unwrap_err().contains("disabled"));
    }

    #[test]
    fn drains_for_updates() {
        use corefarm_proto::updater::Drain;
        let c = Control::new(Policy { slots: 2, ..Policy::default() });
        let job = c.track("1.2.3.4:5", "compile a.c");
        assert_eq!(c.busy(), 1);
        c.drain(Some("updating to 9.9.9".into()));
        assert_eq!(c.check().unwrap_err(), "updating to 9.9.9");
        c.resume();
        assert!(c.check().is_err(), "resume doesn't end a drain");
        drop(job);
        assert_eq!(c.busy(), 0);
        c.drain(None);
        assert!(c.check().is_ok());
    }

    #[test]
    fn tracks_jobs() {
        let c = Control::new(Policy { slots: 2, ..Policy::default() });
        let a = c.track("1.2.3.4:5", "compile a.c");
        {
            let _b = c.track("1.2.3.4:6", "exec b.c");
            assert_eq!(c.jobs().iter().map(|j| j.label.as_str()).collect::<Vec<_>>(), ["compile a.c", "exec b.c"]);
        }
        assert_eq!(c.jobs().len(), 1);
        drop(a);
        assert!(c.jobs().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn cancels_a_job() {
        let c = Control::new(Policy { slots: 2, ..Policy::default() });
        let (job, other) = (c.track("1.2.3.4:5", "exec a"), c.track("1.2.3.4:6", "exec b"));
        let id = c.running_jobs()[0].id;
        c.cancel(id);
        // Also when it is canceled before its program starts.
        let out = job.cancel.output(Command::new("sleep").arg("60")).unwrap();
        assert!(!out.status.success());
        assert!(job.cancel.asked() && !other.cancel.asked());
        drop(job);
        c.cancel(id);
        assert_eq!(c.running_jobs().len(), 1);
    }
}
