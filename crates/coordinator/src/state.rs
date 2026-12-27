//! The coordinator's view of the farm: helpers and their settings,
//! initiators, builds and recent jobs.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

use corefarm_proto::{HelperEntry, HelperInfo, HelperStatus, JobOutcome, JobRecord, Mode};
use serde::{Deserialize, Serialize};

/// A helper that hasn't reported for this long counts as offline.
pub const OFFLINE_AFTER: Duration = Duration::from_secs(15);
/// Jobs of one initiator more than this far apart belong to different builds.
pub const BUILD_GAP_SECS: u64 = 30;
const MAX_JOBS: usize = 500;
const MAX_BUILDS: usize = 200;

/// Per-helper settings made in the coordinator.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct HelperSettings {
    pub enabled: bool,
    /// Overrides the helper's own slot count.
    pub slots: Option<u32>,
}

impl Default for HelperSettings {
    fn default() -> Self {
        HelperSettings { enabled: true, slots: None }
    }
}

/// Farm-wide settings.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// Most remote jobs one initiator may run at once.
    #[serde(alias = "max_cores_per_build")]
    pub max_remote_per_initiator: Option<u32>,
    /// Helpers whose load per CPU (without their own jobs) is above this
    /// aren't offered to initiators.
    pub max_load: Option<f64>,
    /// Helpers with less available memory aren't offered.
    pub min_free_mem_mb: Option<u64>,
}

/// What survives a restart.
#[derive(Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Persisted {
    pub settings: Settings,
    pub helpers: BTreeMap<String, HelperSettings>,
}

struct Helper {
    addr: String,
    info: HelperInfo,
    status: Option<HelperStatus>,
    last_seen: Instant,
    connected: bool,
    jobs_done: u64,
}

struct Initiator {
    last_seen: Instant,
    connected: bool,
    jobs: u64,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Build {
    pub id: u64,
    pub initiator: String,
    pub started: u64,
    pub last: u64,
    pub local: u32,
    pub remote: u32,
    pub cached: u32,
    pub fallback: u32,
    /// Sum of job durations.
    pub job_millis: u64,
    pub served_bytes: u64,
}

#[derive(Serialize, Debug, Clone)]
pub struct JobView {
    pub initiator: String,
    pub label: String,
    pub outcome: String,
    pub detail: String,
    pub millis: u64,
    pub served_bytes: u64,
    pub finished: u64,
}

#[derive(Serialize, Debug)]
pub struct HelperView {
    pub name: String,
    pub addr: String,
    pub online: bool,
    pub platform: String,
    pub sandbox: bool,
    pub own_slots: u32,
    pub slots: u32,
    pub running: u32,
    pub load: f64,
    pub free_mem_mb: Option<u64>,
    pub accepting: bool,
    pub offered: bool,
    pub status: String,
    pub settings: HelperSettings,
    pub jobs_done: u64,
}

#[derive(Serialize, Debug)]
pub struct InitiatorView {
    pub name: String,
    pub online: bool,
    pub jobs: u64,
}

#[derive(Serialize, Debug)]
pub struct Totals {
    pub helpers_online: usize,
    pub slots_offered: u32,
    pub running: u32,
    pub jobs: u64,
    pub cached: u64,
    pub remote: u64,
}

#[derive(Serialize, Debug)]
pub struct Snapshot {
    pub version: &'static str,
    pub totals: Totals,
    pub settings: Settings,
    pub helpers: Vec<HelperView>,
    pub initiators: Vec<InitiatorView>,
    pub builds: Vec<Build>,
    pub jobs: Vec<JobView>,
}

#[derive(Default)]
pub struct State {
    pub persisted: Persisted,
    helpers: BTreeMap<String, Helper>,
    initiators: BTreeMap<String, Initiator>,
    builds: VecDeque<Build>,
    jobs: VecDeque<JobView>,
    next_build: u64,
    totals_jobs: u64,
    totals_cached: u64,
    totals_remote: u64,
}

impl State {
    pub fn new(persisted: Persisted) -> State {
        State { persisted, next_build: 1, ..State::default() }
    }

    pub fn helper_connected(&mut self, name: &str, addr: String, info: HelperInfo) {
        let now = Instant::now();
        let jobs_done = self.helpers.get(name).map(|h| h.jobs_done).unwrap_or(0);
        self.helpers
            .insert(name.to_owned(), Helper { addr, info, status: None, last_seen: now, connected: true, jobs_done });
    }

    /// The address of another online helper already registered as `name`.
    pub fn name_taken(&self, name: &str, addr: &str) -> Option<String> {
        let h = self.helpers.get(name)?;
        (h.addr != addr && Self::online(h, Instant::now())).then(|| h.addr.clone())
    }

    pub fn helper_disconnected(&mut self, name: &str) {
        if let Some(h) = self.helpers.get_mut(name) {
            h.connected = false;
        }
    }

    /// Records a helper's status; returns the settings it should apply.
    pub fn helper_status(&mut self, name: &str, status: HelperStatus) -> HelperSettings {
        if let Some(h) = self.helpers.get_mut(name) {
            h.status = Some(status);
            h.last_seen = Instant::now();
        }
        self.helper_settings(name)
    }

    pub fn helper_settings(&self, name: &str) -> HelperSettings {
        self.persisted.helpers.get(name).cloned().unwrap_or_default()
    }

    pub fn set_helper_settings(&mut self, name: &str, settings: HelperSettings) {
        if settings == HelperSettings::default() {
            self.persisted.helpers.remove(name);
        } else {
            self.persisted.helpers.insert(name.to_owned(), settings);
        }
    }

    pub fn has_helper(&self, name: &str) -> bool {
        self.helpers.contains_key(name) || self.persisted.helpers.contains_key(name)
    }

    fn online(h: &Helper, now: Instant) -> bool {
        h.connected && now.duration_since(h.last_seen) < OFFLINE_AFTER
    }

    /// Why a helper isn't offered to initiators, or `None` if it is.
    fn exclusion(&self, name: &str, h: &Helper, now: Instant) -> Option<String> {
        if !Self::online(h, now) {
            return Some("offline".into());
        }
        let Some(st) = &h.status else { return Some("starting".into()) };
        if !self.helper_settings(name).enabled {
            return Some("disabled".into());
        }
        if !st.accepting {
            return Some(format!("paused: {}", st.paused_reason.as_deref().unwrap_or("?")));
        }
        if st.slots == 0 {
            return Some("no slots".into());
        }
        let s = &self.persisted.settings;
        if let Some(max) = s.max_load {
            if st.load > max {
                return Some(format!("busy (load {:.2} > {max})", st.load));
            }
        }
        if let (Some(min), Some(free)) = (s.min_free_mem_mb, st.free_mem_mb) {
            if free < min {
                return Some(format!("low memory ({free} MB < {min} MB)"));
            }
        }
        None
    }

    /// Helpers initiators may use right now.
    pub fn offered(&self) -> Vec<HelperEntry> {
        let now = Instant::now();
        self.helpers
            .iter()
            .filter(|(name, h)| self.exclusion(name, h, now).is_none())
            .map(|(name, h)| HelperEntry {
                name: name.clone(),
                addr: h.addr.clone(),
                slots: h.status.as_ref().map(|s| s.slots).unwrap_or(0),
                info: h.info.clone(),
            })
            .collect()
    }

    pub fn initiator_connected(&mut self, name: &str) {
        let e = self.initiators.entry(name.to_owned()).or_insert(Initiator {
            last_seen: Instant::now(),
            connected: true,
            jobs: 0,
        });
        e.connected = true;
        e.last_seen = Instant::now();
    }

    pub fn initiator_disconnected(&mut self, name: &str) {
        if let Some(i) = self.initiators.get_mut(name) {
            i.connected = false;
        }
    }

    pub fn initiator_seen(&mut self, name: &str) {
        if let Some(i) = self.initiators.get_mut(name) {
            i.last_seen = Instant::now();
        }
    }

    /// Adds finished jobs of one initiator to its current build.
    pub fn record(&mut self, initiator: &str, reports: Vec<JobRecord>) {
        for r in reports {
            self.totals_jobs += 1;
            if let Some(i) = self.initiators.get_mut(initiator) {
                i.jobs += 1;
            }
            let current = self
                .builds
                .iter_mut()
                .rev()
                .find(|b| b.initiator == initiator)
                .filter(|b| r.finished.saturating_sub(b.last) <= BUILD_GAP_SECS);
            let build = match current {
                Some(b) => b,
                None => {
                    let started = r.finished.saturating_sub(r.millis / 1000);
                    self.builds.push_back(Build {
                        id: self.next_build,
                        initiator: initiator.to_owned(),
                        started,
                        last: started,
                        local: 0,
                        remote: 0,
                        cached: 0,
                        fallback: 0,
                        job_millis: 0,
                        served_bytes: 0,
                    });
                    self.next_build += 1;
                    if self.builds.len() > MAX_BUILDS {
                        self.builds.pop_front();
                    }
                    self.builds.back_mut().expect("just pushed")
                }
            };
            build.last = build.last.max(r.finished);
            build.job_millis += r.millis;
            build.served_bytes += r.served_bytes;
            let (outcome, detail) = match &r.outcome {
                JobOutcome::Local => {
                    build.local += 1;
                    ("local", String::new())
                }
                JobOutcome::Cached => {
                    build.cached += 1;
                    self.totals_cached += 1;
                    ("cached", String::new())
                }
                JobOutcome::Fallback(why) => {
                    build.fallback += 1;
                    ("fallback", why.clone())
                }
                JobOutcome::Remote { helper, mode } => {
                    build.remote += 1;
                    self.totals_remote += 1;
                    let name = match self.helpers.iter_mut().find(|(_, h)| h.addr == *helper) {
                        Some((name, h)) => {
                            h.jobs_done += 1;
                            name.clone()
                        }
                        None => helper.clone(),
                    };
                    let mode = match mode {
                        Mode::Exec => "exec",
                        Mode::Compile => "compile",
                    };
                    ("remote", format!("{name} ({mode})"))
                }
            };
            self.jobs.push_back(JobView {
                initiator: initiator.to_owned(),
                label: r.label,
                outcome: outcome.into(),
                detail,
                millis: r.millis,
                served_bytes: r.served_bytes,
                finished: r.finished,
            });
            if self.jobs.len() > MAX_JOBS {
                self.jobs.pop_front();
            }
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let now = Instant::now();
        let mut helpers: Vec<HelperView> = self
            .helpers
            .iter()
            .map(|(name, h)| {
                let excl = self.exclusion(name, h, now);
                let st = h.status.as_ref();
                HelperView {
                    name: name.clone(),
                    addr: h.addr.clone(),
                    online: Self::online(h, now),
                    platform: format!("{}/{}", h.info.platform.os, h.info.platform.arch),
                    sandbox: h.info.sandbox,
                    own_slots: h.info.slots,
                    slots: st.map(|s| s.slots).unwrap_or(0),
                    running: st.map(|s| s.running).unwrap_or(0),
                    load: st.map(|s| s.load).unwrap_or(0.0),
                    free_mem_mb: st.and_then(|s| s.free_mem_mb),
                    accepting: st.is_some_and(|s| s.accepting),
                    offered: excl.is_none(),
                    status: excl.unwrap_or_else(|| "available".into()),
                    settings: self.helper_settings(name),
                    jobs_done: h.jobs_done,
                }
            })
            .collect();
        // Settings for helpers that aren't connected now.
        for (name, s) in &self.persisted.helpers {
            if !self.helpers.contains_key(name) {
                helpers.push(HelperView {
                    name: name.clone(),
                    addr: String::new(),
                    online: false,
                    platform: String::new(),
                    sandbox: false,
                    own_slots: 0,
                    slots: 0,
                    running: 0,
                    load: 0.0,
                    free_mem_mb: None,
                    accepting: false,
                    offered: false,
                    status: "never seen since start".into(),
                    settings: s.clone(),
                    jobs_done: 0,
                });
            }
        }
        let offered: Vec<&HelperView> = helpers.iter().filter(|h| h.offered).collect();
        let totals = Totals {
            helpers_online: helpers.iter().filter(|h| h.online).count(),
            slots_offered: offered.iter().map(|h| h.slots).sum(),
            running: helpers.iter().map(|h| h.running).sum(),
            jobs: self.totals_jobs,
            cached: self.totals_cached,
            remote: self.totals_remote,
        };
        Snapshot {
            version: env!("CARGO_PKG_VERSION"),
            totals,
            settings: self.persisted.settings.clone(),
            helpers,
            initiators: self
                .initiators
                .iter()
                .map(|(name, i)| InitiatorView {
                    name: name.clone(),
                    online: i.connected && now.duration_since(i.last_seen) < OFFLINE_AFTER,
                    jobs: i.jobs,
                })
                .collect(),
            builds: self.builds.iter().rev().cloned().collect(),
            jobs: self.jobs.iter().rev().take(100).cloned().collect(),
        }
    }
}

pub fn load_persisted(path: &Path) -> anyhow::Result<Persisted> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Persisted::default()),
        Err(e) => Err(anyhow::anyhow!("read {}: {e}", path.display())),
    }
}

pub fn save_persisted(path: &Path, p: &Persisted) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(p)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use corefarm_proto::Platform;

    fn info() -> HelperInfo {
        HelperInfo { version: 3, platform: Platform::current(), sandbox: true, slots: 8, toolchains: Vec::new() }
    }

    fn status(slots: u32, load: f64) -> HelperStatus {
        HelperStatus { running: 0, slots, load, free_mem_mb: Some(4096), accepting: true, paused_reason: None }
    }

    #[test]
    fn helpers_are_offered_when_healthy() {
        let mut s = State::new(Persisted::default());
        s.helper_connected("a", "10.0.0.1:7700".into(), info());
        assert!(s.offered().is_empty(), "no status yet");
        s.helper_status("a", status(8, 0.1));
        let o = s.offered();
        assert_eq!(o.len(), 1);
        assert_eq!((o[0].addr.as_str(), o[0].slots), ("10.0.0.1:7700", 8));

        s.persisted.settings.max_load = Some(0.5);
        s.helper_status("a", status(8, 0.9));
        assert!(s.offered().is_empty());
        assert!(s.snapshot().helpers[0].status.contains("busy"));

        s.persisted.settings.max_load = None;
        s.persisted.settings.min_free_mem_mb = Some(8192);
        assert!(s.offered().is_empty());
        s.persisted.settings.min_free_mem_mb = None;
        assert_eq!(s.offered().len(), 1);

        s.helper_disconnected("a");
        assert!(s.offered().is_empty());
    }

    #[test]
    fn helper_settings_are_returned_and_persisted() {
        let mut s = State::new(Persisted::default());
        s.helper_connected("a", "x:1".into(), info());
        assert_eq!(s.helper_status("a", status(8, 0.0)), HelperSettings::default());
        s.set_helper_settings("a", HelperSettings { enabled: false, slots: Some(2) });
        assert_eq!(s.helper_status("a", status(2, 0.0)), HelperSettings { enabled: false, slots: Some(2) });
        assert!(s.offered().is_empty());
        // Back to defaults: nothing left to persist.
        s.set_helper_settings("a", HelperSettings::default());
        assert!(s.persisted.helpers.is_empty());

        let dir = std::env::temp_dir().join(format!("corefarm-coord-{}", std::process::id()));
        let path = dir.join("state.json");
        s.set_helper_settings("b", HelperSettings { enabled: true, slots: Some(1) });
        s.persisted.settings.max_remote_per_initiator = Some(64);
        save_persisted(&path, &s.persisted).unwrap();
        assert_eq!(load_persisted(&path).unwrap(), s.persisted);
        assert_eq!(load_persisted(&dir.join("missing.json")).unwrap(), Persisted::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn job(outcome: JobOutcome, finished: u64) -> JobRecord {
        JobRecord { label: "a.c".into(), outcome, millis: 500, served_bytes: 10, finished }
    }

    #[test]
    fn jobs_group_into_builds() {
        let mut s = State::new(Persisted::default());
        s.helper_connected("h", "10.0.0.1:7700".into(), info());
        s.initiator_connected("me@box");
        let remote = JobOutcome::Remote { helper: "10.0.0.1:7700".into(), mode: Mode::Exec };
        s.record(
            "me@box",
            vec![job(JobOutcome::Local, 1000), job(remote.clone(), 1005), job(JobOutcome::Cached, 1010)],
        );
        s.record("me@box", vec![job(JobOutcome::Fallback("x".into()), 1100)]);
        let snap = s.snapshot();
        assert_eq!(snap.builds.len(), 2);
        let first = &snap.builds[1];
        assert_eq!((first.local, first.remote, first.cached, first.fallback), (1, 1, 1, 0));
        assert_eq!(snap.builds[0].fallback, 1);
        assert_eq!(snap.totals.jobs, 4);
        assert_eq!(snap.totals.cached, 1);
        assert_eq!(snap.helpers[0].jobs_done, 1);
        assert_eq!(snap.jobs[0].outcome, "fallback");
        assert_eq!(snap.jobs.iter().find(|j| j.outcome == "remote").unwrap().detail, "h (exec)");
        assert_eq!(snap.initiators[0].jobs, 4);
    }
}
