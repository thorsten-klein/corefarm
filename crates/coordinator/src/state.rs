//! The coordinator's view of the farm: helpers and their settings,
//! initiators, builds, jobs, utilization and the audit log.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

use corefarm_proto::machine::MachineInfo;
use corefarm_proto::status::BuildTag;
use corefarm_proto::{
    Demand, HelperEntry, HelperInfo, HelperStatus, JobOutcome, JobRecord, JobReport, Mode, RunningJob, update,
};
use serde::{Deserialize, Serialize};

use crate::autoscale::{HelperIdle, PoolLoad};
use crate::fairshare::{self, Claim, Group};
use crate::history::{self, Jsonl};
use crate::pools;

/// A helper that hasn't reported for this long counts as offline.
pub const OFFLINE_AFTER: Duration = Duration::from_secs(15);
/// Checks of a helper's port: how often, how often after a failure, and how
/// many failures in a row count as "not reachable".
const REACH_RECHECK: Duration = Duration::from_secs(300);
const REACH_RETRY: Duration = Duration::from_secs(5);
const REACH_FAILURES: u32 = 2;
/// Jobs of one initiator more than this far apart belong to different builds.
pub const BUILD_GAP_MS: u64 = 30_000;
pub const DEFAULT_POOL: &str = "default";
pub const DEFAULT_HISTORY_JOBS: usize = 50_000;
const MAX_BUILDS: usize = 2_000;
const COMMANDS_KEEP_BYTES: usize = 64 << 20;
/// Utilization samples kept in memory: a day at one per 10 s.
const UTIL_KEEP: usize = 8_640;
/// How far the charts of a helper or initiator go back.
const MACHINE_KEEP_SECS: u64 = 3600;
/// On disk: a week.
const UTIL_FILE_CAP: usize = 60_480;
const AUDIT_KEEP: usize = 500;
const AUDIT_FILE_CAP: usize = 10_000;
const RECENT_JOBS: usize = 100;

/// Per-helper settings made in the coordinator.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct HelperSettings {
    pub enabled: bool,
    /// Overrides the helper's own slot count.
    pub slots: Option<u32>,
    /// Overrides the helper's own pools. Several have commas between them.
    pub pool: Option<String>,
    /// Instead of the farm's [`Settings::max_load`].
    pub max_load: Option<f64>,
    /// Instead of the farm's [`Settings::min_free_mem_mb`].
    pub min_free_mem_mb: Option<u64>,
    /// Free text, only shown in the web UI.
    pub comment: Option<String>,
}

impl Default for HelperSettings {
    fn default() -> Self {
        HelperSettings { enabled: true, slots: None, pool: None, max_load: None, min_free_mem_mb: None, comment: None }
    }
}

/// Per-initiator settings made in the coordinator.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct InitiatorSettings {
    /// Off: it gets no helpers, so it runs all jobs itself.
    pub enabled: bool,
    /// Instead of the farm's [`Settings::max_remote_per_initiator`].
    pub max_remote: Option<u32>,
    /// Overrides the initiator's own `--pool`.
    pub pool: Option<String>,
    /// Overrides the initiator's own `--priority`.
    pub priority: Option<u32>,
    /// Free text, only shown in the web UI.
    pub comment: Option<String>,
}

impl Default for InitiatorSettings {
    fn default() -> Self {
        InitiatorSettings { enabled: true, max_remote: None, pool: None, priority: None, comment: None }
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

/// Machines that were removed. They can't connect.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
#[serde(default)]
pub struct Removed {
    pub helpers: BTreeSet<String>,
    pub initiators: BTreeSet<String>,
}

/// What survives a restart.
#[derive(Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Persisted {
    pub settings: Settings,
    pub helpers: BTreeMap<String, HelperSettings>,
    pub initiators: BTreeMap<String, InitiatorSettings>,
    /// Helpers and initiators that joined with a code. They stay in the list
    /// while they are offline.
    pub joined_helpers: BTreeSet<String>,
    pub joined_initiators: BTreeSet<String>,
    pub removed: Removed,
    /// Pools made in the web UI. They stay in the list while nobody uses them.
    pub pools: BTreeSet<String>,
    /// The web UI counts the reasons of fallbacks that ended after this time
    /// (seconds since the Unix epoch).
    pub reasons_since: u64,
}

struct Helper {
    addr: String,
    info: HelperInfo,
    status: Option<HelperStatus>,
    /// Its running jobs, and the ids of those an admin canceled.
    jobs: Vec<RunningJob>,
    cancel: BTreeSet<u64>,
    last_seen: Instant,
    connected: bool,
    /// Which connection is current; a stale connection's end must not mark
    /// a reconnected helper offline.
    conn: u64,
    jobs_done: u64,
    /// The helper's own `--pool`: one or more, with commas.
    pool: String,
    idle_since: Option<Instant>,
    reach: Reach,
}

/// Whether the coordinator can connect to a helper's port (see `reach.rs`).
struct Reach {
    next_check: Instant,
    /// Failed checks in a row, and the last error.
    failures: u32,
    error: String,
}

struct Initiator {
    last_seen: Instant,
    connected: bool,
    conn: u64,
    jobs: u64,
    pool: String,
    priority: u32,
    local_slots: u32,
    demand: Demand,
}

/// How an initiator registers.
pub struct InitiatorHello {
    pub pool: Option<String>,
    pub priority: Option<u32>,
    pub local_slots: u32,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Build {
    pub id: u64,
    pub initiator: String,
    /// Seconds since the Unix epoch.
    pub started: u64,
    pub last: u64,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub wall_ms: u64,
    pub local: u32,
    pub remote: u32,
    pub cached: u32,
    pub fallback: u32,
    /// Jobs that ran but exited with an error.
    pub failed: u32,
    /// Sum of job durations.
    pub job_millis: u64,
    pub served_bytes: u64,
    /// The initiator's local slots, for the time saved estimate.
    pub local_slots: u32,
    /// See [`Build::saved_ms`].
    pub saved_ms: u64,
    /// `project: command` of a `corefarm run` build; empty for other jobs.
    pub label: String,
    /// Project directory name, working directory and command of the build.
    pub project: String,
    pub cwd: String,
    pub command: String,
    /// Identifies the `corefarm run` that started it.
    #[serde(skip)]
    tag_id: String,
}

impl Build {
    fn new(j: &JobView) -> Build {
        Build {
            id: j.build,
            initiator: j.initiator.clone(),
            started: j.started_ms / 1000,
            last: j.started_ms / 1000,
            started_ms: j.started_ms,
            ended_ms: j.started_ms,
            wall_ms: 0,
            local: 0,
            remote: 0,
            cached: 0,
            fallback: 0,
            failed: 0,
            job_millis: 0,
            served_bytes: 0,
            local_slots: j.initiator_slots,
            saved_ms: 0,
            label: j.tag.as_ref().map(BuildTag::label).unwrap_or_default(),
            project: j.tag.as_ref().map(|t| t.project.clone()).unwrap_or_default(),
            cwd: j.tag.as_ref().map(|t| t.cwd.clone()).unwrap_or_default(),
            command: j.tag.as_ref().map(|t| t.command.clone()).unwrap_or_default(),
            tag_id: j.tag.as_ref().map(|t| t.id.clone()).unwrap_or_default(),
        }
    }

    /// Estimated time saved: how long the same jobs would have taken on the
    /// initiator's local slots alone (their summed time divided by the slot
    /// count, at least 1), minus the build's actual wall time. Cache hits
    /// count as 0 ms, so their savings aren't included.
    pub fn saved_ms(&self) -> u64 {
        (self.job_millis / u64::from(self.local_slots.max(1))).saturating_sub(self.wall_ms)
    }

    fn add(&mut self, j: &JobView) {
        self.started_ms = self.started_ms.min(j.started_ms);
        self.ended_ms = self.ended_ms.max(j.started_ms + j.millis);
        self.wall_ms = self.ended_ms - self.started_ms;
        self.started = self.started_ms / 1000;
        self.last = self.ended_ms / 1000;
        self.job_millis += j.millis;
        self.served_bytes += j.served_bytes;
        match j.outcome.as_str() {
            "local" => self.local += 1,
            "remote" => self.remote += 1,
            "cached" => self.cached += 1,
            _ => self.fallback += 1,
        }
        self.failed += u32::from(!j.success);
        self.saved_ms = self.saved_ms();
    }
}

/// A build with its jobs, for the download.
#[derive(Serialize, Debug)]
pub struct BuildExport {
    pub build: Build,
    pub jobs: Vec<JobView>,
}

/// A finished job, as shown in the UI and kept in the history file.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct JobView {
    pub build: u64,
    pub initiator: String,
    pub label: String,
    /// `local`, `remote`, `cached` or `fallback`.
    pub outcome: String,
    /// Helper and mode, or why the job fell back.
    pub detail: String,
    /// Helper name the job ran on (or tried, for fallbacks); empty: the initiator.
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub lane: Option<u32>,
    #[serde(default)]
    pub started_ms: u64,
    pub millis: u64,
    pub served_bytes: u64,
    /// Seconds since the Unix epoch.
    pub finished: u64,
    #[serde(default = "yes")]
    pub success: bool,
    #[serde(default)]
    pub initiator_slots: u32,
    /// The `corefarm run` build the job came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<BuildTag>,
    /// Its command, see [`State::command`]. Not kept over a restart.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub command: Option<u64>,
}

/// Commands of the newest distributed jobs. Only in memory: they are big and
/// may hold secrets.
#[derive(Default)]
struct Commands {
    list: VecDeque<(u64, String)>,
    bytes: usize,
    last_id: u64,
}

impl Commands {
    fn add(&mut self, command: String) -> u64 {
        self.last_id += 1;
        self.bytes += command.len();
        self.list.push_back((self.last_id, command));
        while self.bytes > COMMANDS_KEEP_BYTES {
            let Some((_, old)) = self.list.pop_front() else { break };
            self.bytes -= old.len();
        }
        self.last_id
    }

    fn get(&self, id: u64) -> Option<&str> {
        let i = self.list.binary_search_by_key(&id, |(i, _)| *i).ok()?;
        Some(&self.list[i].1)
    }
}

fn yes() -> bool {
    true
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct UtilSample {
    /// Seconds since the Unix epoch.
    pub t: u64,
    /// Jobs running on online helpers.
    pub busy: u32,
    /// Slots offered to initiators.
    pub offered: u32,
    /// Remote jobs initiators could run (running plus waiting).
    pub demand: u32,
}

/// One point in the charts of a helper or initiator.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct MachineSample {
    /// Seconds since the Unix epoch.
    pub t: u64,
    /// Jobs running on this helper, or on helpers for this initiator.
    pub running: u32,
    /// Helpers: slots offered.
    pub slots: Option<u32>,
    /// Helpers: load per CPU without the farm's jobs.
    pub load: Option<f64>,
    pub free_mem_mb: Option<u64>,
    /// Initiators: jobs that wait for a helper.
    pub waiting: Option<u32>,
}

/// Helpers and initiators can have the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Helper,
    Initiator,
}

impl Kind {
    fn program(self) -> &'static str {
        match self {
            Kind::Helper => update::HELPER,
            Kind::Initiator => update::DAEMON,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct AuditEntry {
    /// Seconds since the Unix epoch.
    pub time: u64,
    pub user: String,
    pub action: String,
    pub detail: String,
}

/// A job that runs on a helper.
#[derive(Serialize, Debug)]
pub struct RunningJobView {
    #[serde(flatten)]
    pub job: RunningJob,
    /// An admin canceled it; it ends within seconds.
    pub canceled: bool,
}

#[derive(Serialize, Debug)]
pub struct HelperView {
    /// Why the coordinator can't connect to the helper's port; `None`: it can,
    /// or it isn't known yet.
    pub unreachable: Option<String>,
    pub name: String,
    pub addr: String,
    pub online: bool,
    pub platform: String,
    pub sandbox: bool,
    pub own_slots: u32,
    pub slots: u32,
    pub running: u32,
    /// Fewer than `running` for helpers that are too old to list them.
    pub running_jobs: Vec<RunningJobView>,
    pub load: f64,
    pub free_mem_mb: Option<u64>,
    pub accepting: bool,
    pub offered: bool,
    pub status: String,
    pub settings: HelperSettings,
    pub jobs_done: u64,
    /// Effective pools, and the helper's own `--pool`, with commas.
    pub pool: String,
    pub own_pool: String,
    /// Its hardware and system, see [`corefarm_proto::machine`].
    pub machine: MachineInfo,
    #[serde(flatten)]
    pub agent: AgentView,
}

/// What a helper or initiator daemon last said about its build (see `update.rs`).
#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct AgentView {
    pub version: Option<String>,
    pub target: Option<String>,
    /// Version offered to it that it should install.
    pub update: Option<String>,
    /// The version that the coordinator has for it, also if it is not newer.
    #[serde(skip)]
    pub available: Option<String>,
    /// `auto_update = false` is set on the machine. Older versions don't tell.
    #[serde(skip)]
    pub updates_off: bool,
    /// Why it can't be upgraded now; `None`: it can.
    pub not_upgradable: Option<String>,
    /// An admin asked for the upgrade, and it is not done yet.
    pub upgrading: bool,
    /// The version that its own config asks for.
    #[serde(skip)]
    pub want: Option<String>,
}

/// An upgrade that an admin asked for.
struct Upgrade {
    asked: Instant,
    /// The agent got the message.
    sent: bool,
}

/// After this time without a new version, the web UI offers the upgrade again.
const UPGRADE_WAIT: Duration = Duration::from_secs(10 * 60);

#[derive(Serialize, Debug)]
pub struct InitiatorView {
    pub name: String,
    pub online: bool,
    pub jobs: u64,
    pub pool: String,
    pub own_pool: String,
    pub priority: u32,
    pub own_priority: u32,
    pub local_slots: u32,
    pub demand: Demand,
    /// Current remote job limit (fair share and cap); `None`: unlimited.
    pub max_remote: Option<u32>,
    pub settings: InitiatorSettings,
    /// Its hardware and system, see [`corefarm_proto::machine`].
    pub machine: MachineInfo,
    #[serde(flatten)]
    pub agent: AgentView,
}

#[derive(Serialize, Debug)]
pub struct Totals {
    pub helpers_online: usize,
    pub slots_offered: u32,
    pub running: u32,
    pub jobs: u64,
    pub cached: u64,
    pub remote: u64,
    pub demand: u32,
}

#[derive(Serialize, Debug)]
pub struct Snapshot {
    pub version: String,
    pub totals: Totals,
    pub settings: Settings,
    pub helpers: Vec<HelperView>,
    pub initiators: Vec<InitiatorView>,
    pub pools: Vec<String>,
    pub removed: Removed,
    pub builds: Vec<Build>,
    pub jobs: Vec<JobView>,
}

#[derive(Serialize, Debug, Default, Clone, PartialEq)]
pub struct Tally {
    pub name: String,
    pub builds: u64,
    pub jobs: u64,
    pub remote: u64,
    pub local: u64,
    pub cached: u64,
    pub fallback: u64,
    pub failed: u64,
    pub job_millis: u64,
    pub saved_ms: u64,
}

impl Tally {
    fn add(&mut self, b: &Build) {
        self.builds += 1;
        self.jobs += u64::from(b.remote + b.local + b.cached + b.fallback);
        self.remote += u64::from(b.remote);
        self.local += u64::from(b.local);
        self.cached += u64::from(b.cached);
        self.fallback += u64::from(b.fallback);
        self.failed += u64::from(b.failed);
        self.job_millis += b.job_millis;
        self.saved_ms += b.saved_ms;
    }
}

#[derive(Serialize, Debug)]
pub struct Reason {
    pub reason: String,
    pub count: u64,
}

#[derive(Serialize, Debug)]
pub struct Stats {
    /// Over the builds in the history.
    pub totals: Tally,
    pub initiators: Vec<Tally>,
    pub utilization: Vec<UtilSample>,
    pub fallback_reasons: Vec<Reason>,
}

/// History files; `None` in tests.
struct Files {
    jobs: Jsonl,
    util: Jsonl,
    audit: Jsonl,
}

pub struct State {
    pub persisted: Persisted,
    helpers: BTreeMap<String, Helper>,
    initiators: BTreeMap<String, Initiator>,
    builds: VecDeque<Build>,
    jobs: VecDeque<JobView>,
    commands: Commands,
    util: VecDeque<UtilSample>,
    /// The last hour of each machine. Not saved.
    machines: BTreeMap<(Kind, String), VecDeque<MachineSample>>,
    audit: VecDeque<AuditEntry>,
    next_build: u64,
    next_conn: u64,
    totals_jobs: u64,
    totals_cached: u64,
    totals_remote: u64,
    history_jobs: usize,
    files: Option<Files>,
    /// Builds reported by update checks, by (program, name).
    agents: BTreeMap<(String, String), AgentView>,
    machine_infos: BTreeMap<(Kind, String), MachineInfo>,
    upgrades: BTreeMap<(Kind, String), Upgrade>,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Exec => "exec",
        Mode::Compile => "compile",
    }
}

/// Protocol 3 job records, for `DaemonPoll`.
pub fn from_record(r: JobRecord) -> JobReport {
    JobReport {
        label: r.label,
        outcome: r.outcome,
        started_ms: (r.finished * 1000).saturating_sub(r.millis),
        millis: r.millis,
        served_bytes: r.served_bytes,
        lane: None,
        success: true,
        build: None,
    }
}

fn log_err(what: &str, r: anyhow::Result<()>) {
    if let Err(e) = r {
        eprintln!("[coordinator] cannot write {what}: {e:#}");
    }
}

impl State {
    pub fn new(persisted: Persisted) -> State {
        State {
            persisted,
            helpers: BTreeMap::new(),
            initiators: BTreeMap::new(),
            builds: VecDeque::new(),
            jobs: VecDeque::new(),
            commands: Commands::default(),
            util: VecDeque::new(),
            machines: BTreeMap::new(),
            audit: VecDeque::new(),
            next_build: 1,
            next_conn: 1,
            totals_jobs: 0,
            totals_cached: 0,
            totals_remote: 0,
            history_jobs: DEFAULT_HISTORY_JOBS,
            files: None,
            agents: BTreeMap::new(),
            machine_infos: BTreeMap::new(),
            upgrades: BTreeMap::new(),
        }
    }

    /// Loads the history kept next to `state_file` and keeps adding to it.
    pub fn with_history(persisted: Persisted, state_file: &Path, history_jobs: usize) -> State {
        let mut s = State::new(persisted);
        s.history_jobs = history_jobs.max(1);
        let [jobs, util, audit] = ["jobs", "util", "audit"].map(|w| history::sibling(state_file, w));
        for j in Jsonl::load::<JobView>(&jobs, s.history_jobs) {
            s.next_build = s.next_build.max(j.build + 1);
            s.add_job(j);
        }
        s.util = Jsonl::load(&util, UTIL_KEEP).into();
        s.audit = Jsonl::load(&audit, AUDIT_KEEP).into();
        s.files = Some(Files {
            jobs: Jsonl::open(jobs, s.history_jobs),
            util: Jsonl::open(util, UTIL_FILE_CAP),
            audit: Jsonl::open(audit, AUDIT_FILE_CAP),
        });
        s
    }

    fn conn_id(&mut self) -> u64 {
        self.next_conn += 1;
        self.next_conn
    }

    // -- helpers -----------------------------------------------------------

    /// Returns the connection id to pass to [`State::helper_disconnected`].
    pub fn helper_connected(&mut self, name: &str, addr: String, info: HelperInfo, pool: Option<String>) -> u64 {
        let now = Instant::now();
        let conn = self.conn_id();
        let jobs_done = self.helpers.get(name).map(|h| h.jobs_done).unwrap_or(0);
        let pool = pools::clean(&pool.unwrap_or_default());
        let h = Helper {
            addr,
            info,
            status: None,
            jobs: Vec::new(),
            cancel: BTreeSet::new(),
            last_seen: now,
            connected: true,
            conn,
            jobs_done,
            pool,
            idle_since: Some(now),
            reach: Reach { next_check: now, failures: 0, error: String::new() },
        };
        self.helpers.insert(name.to_owned(), h);
        conn
    }

    /// Online helpers whose port should be checked now: name, connection, address.
    pub fn reach_due(&self) -> Vec<(String, u64, String)> {
        let now = Instant::now();
        let due = self.helpers.iter().filter(|(_, h)| Self::online(h, now) && h.reach.next_check <= now);
        due.map(|(n, h)| (n.clone(), h.conn, h.addr.clone())).collect()
    }

    /// Records a check of a helper's port. Returns the error when it is new.
    pub fn reach_checked(&mut self, name: &str, conn: u64, error: Option<String>) -> Option<String> {
        let r = &mut self.helpers.get_mut(name).filter(|h| h.conn == conn)?.reach;
        r.next_check = Instant::now() + if error.is_some() { REACH_RETRY } else { REACH_RECHECK };
        r.failures = if error.is_some() { r.failures.saturating_add(1) } else { 0 };
        r.error = error.unwrap_or_default();
        (r.failures == REACH_FAILURES).then(|| r.error.clone())
    }

    /// The address of another online helper already registered as `name`.
    pub fn name_taken(&self, name: &str, addr: &str) -> Option<String> {
        let h = self.helpers.get(name)?;
        (h.addr != addr && Self::online(h, Instant::now())).then(|| h.addr.clone())
    }

    pub fn helper_disconnected(&mut self, name: &str, conn: u64) {
        if let Some(h) = self.helpers.get_mut(name).filter(|h| h.conn == conn) {
            h.connected = false;
        }
    }

    /// Records a helper's status; returns the settings it should apply.
    pub fn helper_status(&mut self, name: &str, status: HelperStatus) -> HelperSettings {
        if let Some(h) = self.helpers.get_mut(name) {
            let now = Instant::now();
            h.idle_since = if status.running > 0 { None } else { h.idle_since.or(Some(now)) };
            h.status = Some(status);
            h.last_seen = now;
        }
        self.helper_settings(name)
    }

    /// Records the jobs a helper runs. Returns the ids of those it should cancel.
    pub fn helper_jobs(&mut self, name: &str, jobs: Vec<RunningJob>) -> Vec<u64> {
        let Some(h) = self.helpers.get_mut(name) else { return Vec::new() };
        h.cancel.retain(|id| jobs.iter().any(|j| j.id == *id));
        h.jobs = jobs;
        h.cancel.iter().copied().collect()
    }

    /// Cancels a job with the next status of its helper. Returns the job's name.
    pub fn cancel_job(&mut self, name: &str, id: u64) -> Option<String> {
        let h = self.helpers.get_mut(name).filter(|h| Self::online(h, Instant::now()))?;
        let label = h.jobs.iter().find(|j| j.id == id)?.label.clone();
        h.cancel.insert(id);
        Some(label)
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
        self.helpers.contains_key(name)
            || self.persisted.helpers.contains_key(name)
            || self.persisted.joined_helpers.contains(name)
    }

    fn helper_pool(&self, name: &str, h: &Helper) -> String {
        self.persisted.helpers.get(name).and_then(|s| s.pool.clone()).unwrap_or_else(|| h.pool.clone())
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
        let own = self.helper_settings(name);
        if !own.enabled {
            return Some("disabled".into());
        }
        if !st.accepting {
            return Some(format!("paused: {}", st.paused_reason.as_deref().unwrap_or("?")));
        }
        if st.slots == 0 {
            return Some("no slots".into());
        }
        let s = &self.persisted.settings;
        if let Some(max) = own.max_load.or(s.max_load).filter(|max| *max > 0.0 && st.load > *max) {
            return Some(format!("busy (load {:.2} > {max})", st.load));
        }
        match (own.min_free_mem_mb.or(s.min_free_mem_mb), st.free_mem_mb) {
            (Some(min), Some(free)) if free < min => Some(format!("low memory ({free} MB < {min} MB)")),
            _ => None,
        }
    }

    /// Helpers of `pool` (any pool: `None`) initiators may use right now.
    pub fn offered(&self, pool: Option<&str>) -> Vec<HelperEntry> {
        let now = Instant::now();
        self.helpers
            .iter()
            .filter(|(name, h)| pool.is_none_or(|p| pools::contains(&self.helper_pool(name, h), p)))
            .filter(|(name, h)| self.exclusion(name, h, now).is_none())
            .map(|(name, h)| HelperEntry {
                name: name.clone(),
                addr: h.addr.clone(),
                slots: h.status.as_ref().map(|s| s.slots).unwrap_or(0),
                info: h.info.clone(),
            })
            .collect()
    }

    fn offered_slots(&self, pool: &str) -> u32 {
        self.offered(Some(pool)).iter().map(|h| h.slots).sum()
    }

    /// The offered slots, grouped by who can use them. `users` are the pools of the initiators.
    fn slot_groups(&self, users: &[String]) -> Vec<Group> {
        let mut groups: BTreeMap<Vec<usize>, u32> = BTreeMap::new();
        for entry in self.offered(None) {
            let Some(h) = self.helpers.get(&entry.name) else { continue };
            let list = self.helper_pool(&entry.name, h);
            let who = (0..users.len()).filter(|&i| pools::contains(&list, &users[i])).collect();
            *groups.entry(who).or_default() += entry.slots;
        }
        groups.into_iter().map(|(users, slots)| Group { slots, users }).collect()
    }

    // -- pools ---------------------------------------------------------------

    pub fn add_pool(&mut self, name: &str) {
        self.persisted.pools.insert(name.to_owned());
    }

    /// Removes a pool that nobody uses. If not possible, returns why.
    pub fn remove_pool(&mut self, name: &str) -> Result<(), String> {
        if name == DEFAULT_POOL {
            return Err(format!("the pool {DEFAULT_POOL} can't be removed"));
        }
        let now = self.snapshot();
        let helpers = now.helpers.iter().filter(|h| pools::contains(&h.pool, name)).map(|h| h.name.as_str());
        let initiators = now.initiators.iter().filter(|i| i.pool == name).map(|i| i.name.as_str());
        let users: Vec<&str> = helpers.chain(initiators).collect();
        if !users.is_empty() {
            return Err(format!("the pool {name} is used by {}", users.join(", ")));
        }
        if self.persisted.pools.remove(name) { Ok(()) } else { Err(format!("no pool named {name}")) }
    }

    /// Gives a pool a new name. All its machines stay in it, also those that
    /// have it from their own `--pool`. If not possible, returns why.
    pub fn rename_pool(&mut self, old: &str, new: &str) -> Result<(), String> {
        if old == DEFAULT_POOL {
            return Err(format!("the pool {DEFAULT_POOL} can't be renamed"));
        }
        let now = self.snapshot();
        if !now.pools.iter().any(|p| p == old) {
            return Err(format!("no pool named {old}"));
        }
        if now.pools.iter().any(|p| p == new) {
            return Err(format!("there is already a pool named {new}"));
        }
        for h in now.helpers.iter().filter(|h| pools::contains(&h.pool, old)) {
            let list: Vec<&str> = pools::names(&h.pool).map(|p| if p == old { new } else { p }).collect();
            let settings = HelperSettings { pool: Some(list.join(",")), ..h.settings.clone() };
            self.set_helper_settings(&h.name, settings);
        }
        for i in now.initiators.iter().filter(|i| i.pool == old) {
            let settings = InitiatorSettings { pool: Some(new.to_owned()), ..i.settings.clone() };
            self.set_initiator_settings(&i.name, settings);
        }
        self.persisted.pools.remove(old);
        self.add_pool(new);
        Ok(())
    }

    // -- initiators ----------------------------------------------------------

    pub fn initiator_connected(&mut self, name: &str, hello: InitiatorHello) -> u64 {
        let conn = self.conn_id();
        let i = Initiator {
            last_seen: Instant::now(),
            connected: true,
            conn,
            jobs: self.initiators.get(name).map_or(0, |i| i.jobs),
            pool: hello.pool.filter(|p| !p.is_empty()).unwrap_or_else(|| DEFAULT_POOL.into()),
            priority: hello.priority.unwrap_or(1).max(1),
            local_slots: hello.local_slots,
            demand: Demand::default(),
        };
        self.initiators.insert(name.to_owned(), i);
        conn
    }

    pub fn initiator_disconnected(&mut self, name: &str, conn: u64) {
        if let Some(i) = self.initiators.get_mut(name).filter(|i| i.conn == conn) {
            i.connected = false;
            i.demand = Demand::default();
        }
    }

    pub fn initiator_seen(&mut self, name: &str, demand: Demand) {
        if let Some(i) = self.initiators.get_mut(name) {
            i.last_seen = Instant::now();
            i.demand = demand;
        }
    }

    pub fn initiator_settings(&self, name: &str) -> InitiatorSettings {
        self.persisted.initiators.get(name).cloned().unwrap_or_default()
    }

    pub fn set_initiator_settings(&mut self, name: &str, settings: InitiatorSettings) {
        if settings == InitiatorSettings::default() {
            self.persisted.initiators.remove(name);
        } else {
            self.persisted.initiators.insert(name.to_owned(), settings);
        }
    }

    pub fn has_initiator(&self, name: &str) -> bool {
        self.initiators.contains_key(name)
            || self.persisted.initiators.contains_key(name)
            || self.persisted.joined_initiators.contains(name)
    }

    /// A machine joined with a code. A known one keeps its settings, a
    /// removed one may connect again.
    pub fn joined(&mut self, kind: Kind, name: &str) {
        self.allow(kind, name);
        let names = match kind {
            Kind::Helper => &mut self.persisted.joined_helpers,
            Kind::Initiator => &mut self.persisted.joined_initiators,
        };
        names.insert(name.to_owned());
    }

    /// Removes a helper or initiator and its settings from the farm, also while
    /// it is connected. It can't connect until it is allowed again.
    /// Returns whether it was known.
    pub fn remove_machine(&mut self, kind: Kind, name: &str) -> bool {
        let known = match kind {
            Kind::Helper => self.has_helper(name),
            Kind::Initiator => self.has_initiator(name),
        };
        match kind {
            Kind::Helper => {
                self.helpers.remove(name);
                self.persisted.helpers.remove(name);
                self.persisted.joined_helpers.remove(name);
            }
            Kind::Initiator => {
                self.initiators.remove(name);
                self.persisted.initiators.remove(name);
                self.persisted.joined_initiators.remove(name);
            }
        }
        self.machines.remove(&(kind, name.to_owned()));
        self.machine_infos.remove(&(kind, name.to_owned()));
        if known {
            self.removed_mut(kind).insert(name.to_owned());
        }
        known
    }

    /// Lets a removed machine connect again. Returns whether it was removed.
    pub fn allow(&mut self, kind: Kind, name: &str) -> bool {
        self.removed_mut(kind).remove(name)
    }

    pub fn is_removed(&self, kind: Kind, name: &str) -> bool {
        match kind {
            Kind::Helper => self.persisted.removed.helpers.contains(name),
            Kind::Initiator => self.persisted.removed.initiators.contains(name),
        }
    }

    fn removed_mut(&mut self, kind: Kind) -> &mut BTreeSet<String> {
        match kind {
            Kind::Helper => &mut self.persisted.removed.helpers,
            Kind::Initiator => &mut self.persisted.removed.initiators,
        }
    }

    /// Whether the machine is still in the list. If not, its connection has to end.
    pub fn is_registered(&self, kind: Kind, name: &str) -> bool {
        match kind {
            Kind::Helper => self.helpers.contains_key(name),
            Kind::Initiator => self.initiators.contains_key(name),
        }
    }

    fn initiator_online(i: &Initiator, now: Instant) -> bool {
        i.connected && now.duration_since(i.last_seen) < OFFLINE_AFTER
    }

    /// Effective pool and priority.
    fn initiator_policy(&self, name: &str) -> (String, u32) {
        let s = self.persisted.initiators.get(name);
        let own = self.initiators.get(name);
        let pool = s.and_then(|s| s.pool.clone()).or_else(|| own.map(|i| i.pool.clone()));
        let prio = s.and_then(|s| s.priority).or_else(|| own.map(|i| i.priority));
        (pool.unwrap_or_else(|| DEFAULT_POOL.into()), prio.unwrap_or(1).max(1))
    }

    /// Whether the initiator may use helpers.
    fn initiator_enabled(&self, name: &str) -> bool {
        self.persisted.initiators.get(name).is_none_or(|s| s.enabled)
    }

    /// Most remote jobs it may run, whatever the others do. 0 is no limit.
    fn remote_cap(&self, name: &str) -> Option<u32> {
        let own = self.persisted.initiators.get(name).and_then(|s| s.max_remote);
        own.or(self.persisted.settings.max_remote_per_initiator).filter(|n| *n > 0)
    }

    /// Initiators that may use helpers now, and how many jobs they have for them.
    fn demands(&self, now: Instant) -> impl Iterator<Item = (&String, u32)> {
        let active = move |(n, i): &(&String, &Initiator)| Self::initiator_online(i, now) && self.initiator_enabled(n);
        self.initiators.iter().filter(active).map(|(n, i)| (n, i.demand.total()))
    }

    /// The helpers offered to one initiator: those of its pool.
    pub fn offered_to(&self, initiator: &str) -> Vec<HelperEntry> {
        if !self.initiator_enabled(initiator) {
            return Vec::new();
        }
        self.offered(Some(&self.initiator_policy(initiator).0))
    }

    /// The initiator's limit on remote jobs: its fair share while others that
    /// can use the same helpers have work, bounded by its own limit or the
    /// farm's `max_remote_per_initiator`.
    pub fn max_remote_for(&self, initiator: &str) -> Option<u32> {
        if !self.initiator_enabled(initiator) {
            return Some(0);
        }
        let cap = self.remote_cap(initiator);
        let bounded = |name: &str, want: u32| self.remote_cap(name).map_or(want, |cap| want.min(cap));
        let want = self.initiators.get(initiator).map_or(0, |i| i.demand.total()).max(1);
        let others = self.demands(Instant::now()).filter(|(n, want)| n.as_str() != initiator && *want > 0);
        let (users, claims): (Vec<String>, Vec<Claim>) = std::iter::once((initiator, want))
            .chain(others.map(|(n, want)| (n.as_str(), want)))
            .map(|(n, want)| {
                let (pool, weight) = self.initiator_policy(n);
                (pool, Claim { weight, want: bounded(n, want) })
            })
            .unzip();
        let groups = self.slot_groups(&users);
        // It is the first claim. Without others on its helpers, there is nothing to share.
        if !groups.iter().any(|g| g.slots > 0 && g.users.contains(&0) && g.users.len() > 1) {
            return cap;
        }
        let share = fairshare::shares(&groups, &claims).first()?.limit;
        Some(bounded(initiator, share))
    }

    // -- jobs and builds -------------------------------------------------------

    /// Adds finished jobs of one initiator to its current build. `commands`
    /// belong to the reports; old initiators send none.
    pub fn record(&mut self, initiator: &str, reports: Vec<JobReport>, commands: Vec<Option<String>>) {
        let slots = self.initiators.get(initiator).map_or(0, |i| i.local_slots);
        let commands = commands.into_iter().chain(std::iter::repeat_with(|| None));
        for (r, command) in reports.into_iter().zip(commands) {
            if let Some(i) = self.initiators.get_mut(initiator) {
                i.jobs += 1;
            }
            let mut job = self.job_view(initiator, slots, r);
            if let Some(f) = &mut self.files {
                log_err("job history", f.jobs.append(&job));
            }
            job.command = command.map(|c| self.commands.add(c));
            self.add_job(job);
        }
    }

    /// Deletes all builds and their jobs, also from the disk.
    pub fn clear_builds(&mut self) -> std::io::Result<()> {
        if let Some(f) = &mut self.files {
            f.jobs.clear()?;
        }
        self.builds.clear();
        self.jobs.clear();
        self.commands = Commands { last_id: self.commands.last_id, ..Commands::default() };
        (self.totals_jobs, self.totals_cached, self.totals_remote) = (0, 0, 0);
        self.helpers.values_mut().for_each(|h| h.jobs_done = 0);
        self.initiators.values_mut().for_each(|i| i.jobs = 0);
        Ok(())
    }

    /// The full command of a job, if it is still known.
    pub fn command(&self, id: u64) -> Option<&str> {
        self.commands.get(id)
    }

    /// The build a job belongs to. Jobs of a `corefarm run` build (`tag`)
    /// share that build. Other jobs go to the initiator's latest untagged
    /// build, unless the job starts long after it ended.
    fn build_for(&mut self, initiator: &str, started_ms: u64, tag: Option<&BuildTag>) -> u64 {
        let id = tag.map_or("", |t| t.id.as_str());
        let current = self
            .builds
            .iter()
            .rev()
            .find(|b| b.initiator == initiator && b.tag_id == id)
            .filter(|b| tag.is_some() || started_ms <= b.ended_ms + BUILD_GAP_MS);
        match current {
            Some(b) => b.id,
            None => {
                self.next_build += 1;
                self.next_build - 1
            }
        }
    }

    fn helper_name(&mut self, addr: &str, count: bool) -> String {
        match self.helpers.iter_mut().find(|(_, h)| h.addr == addr) {
            Some((name, h)) => {
                h.jobs_done += u64::from(count);
                name.clone()
            }
            None => addr.to_owned(),
        }
    }

    fn job_view(&mut self, initiator: &str, slots: u32, r: JobReport) -> JobView {
        let (outcome, detail, host) = match &r.outcome {
            JobOutcome::Local => ("local", String::new(), String::new()),
            JobOutcome::Cached => ("cached", String::new(), String::new()),
            JobOutcome::Fallback(why) => ("fallback", why.clone(), String::new()),
            JobOutcome::FallbackFrom { helper, reason } => {
                ("fallback", reason.clone(), self.helper_name(helper, false))
            }
            JobOutcome::Remote { helper, mode } => {
                let name = self.helper_name(helper, true);
                ("remote", format!("{name} ({})", mode_name(*mode)), name)
            }
        };
        JobView {
            build: self.build_for(initiator, r.started_ms, r.build.as_ref()),
            initiator: initiator.to_owned(),
            outcome: outcome.into(),
            detail,
            host,
            lane: r.lane,
            started_ms: r.started_ms,
            millis: r.millis,
            served_bytes: r.served_bytes,
            finished: r.finished(),
            success: r.success,
            initiator_slots: slots,
            label: r.label,
            tag: r.build,
            command: None,
        }
    }

    /// Adds a job to the in-memory history and its build's totals.
    fn add_job(&mut self, j: JobView) {
        self.totals_jobs += 1;
        self.totals_cached += u64::from(j.outcome == "cached");
        self.totals_remote += u64::from(j.outcome == "remote");
        match self.builds.iter_mut().rev().find(|b| b.id == j.build) {
            Some(b) => b.add(&j),
            None => {
                let mut b = Build::new(&j);
                b.add(&j);
                self.builds.push_back(b);
                if self.builds.len() > MAX_BUILDS {
                    self.builds.pop_front();
                }
            }
        }
        self.jobs.push_back(j);
        if self.jobs.len() > self.history_jobs {
            self.jobs.pop_front();
        }
    }

    /// One build and its jobs (those still in the history), oldest first.
    pub fn build(&self, id: u64) -> Option<(Build, Vec<JobView>)> {
        let b = self.builds.iter().find(|b| b.id == id)?.clone();
        let known = |j: &JobView| j.command.filter(|c| self.command(*c).is_some());
        let jobs = self.jobs.iter().filter(|j| j.build == id);
        Some((b, jobs.map(|j| JobView { command: known(j), ..j.clone() }).collect()))
    }

    // -- analytics ---------------------------------------------------------

    pub fn sample_utilization(&mut self) -> UtilSample {
        let now = Instant::now();
        let busy = self.helpers.values().filter(|h| Self::online(h, now)).filter_map(|h| h.status.as_ref());
        let sample = UtilSample {
            t: now_secs(),
            busy: busy.map(|s| s.running).sum(),
            offered: self.offered(None).iter().map(|h| h.slots).sum(),
            demand: self.demand_total(now),
        };
        self.util.push_back(sample);
        if self.util.len() > UTIL_KEEP {
            self.util.pop_front();
        }
        if let Some(f) = &mut self.files {
            log_err("utilization history", f.util.append(&sample));
        }
        sample
    }

    /// Adds a point for each machine that is online, and forgets old ones.
    pub fn sample_machines(&mut self) {
        let (now, t) = (Instant::now(), now_secs());
        let helpers = self.helpers.iter().filter(|(_, h)| Self::online(h, now)).filter_map(|(name, h)| {
            let s = h.status.as_ref()?;
            let sample = MachineSample {
                t,
                running: s.running,
                slots: Some(s.slots),
                load: Some(s.load),
                free_mem_mb: s.free_mem_mb,
                waiting: None,
            };
            Some(((Kind::Helper, name.clone()), sample))
        });
        let initiators = self.initiators.iter().filter(|(_, i)| Self::initiator_online(i, now)).map(|(name, i)| {
            let sample = MachineSample {
                t,
                running: i.demand.remote,
                slots: None,
                load: None,
                free_mem_mb: None,
                waiting: Some(i.demand.waiting),
            };
            ((Kind::Initiator, name.clone()), sample)
        });
        for (key, sample) in helpers.chain(initiators).collect::<Vec<_>>() {
            self.machines.entry(key).or_default().push_back(sample);
        }
        self.machines.retain(|_, samples| {
            while samples.front().is_some_and(|s| s.t + MACHINE_KEEP_SECS < t) {
                samples.pop_front();
            }
            !samples.is_empty()
        });
    }

    /// The last hour of a machine, oldest first.
    pub fn machine_history(&self, kind: Kind, name: &str) -> Vec<MachineSample> {
        self.machines.get(&(kind, name.to_owned())).map(|s| s.iter().cloned().collect()).unwrap_or_default()
    }

    fn demand_total(&self, now: Instant) -> u32 {
        self.demands(now).map(|(_, want)| want).sum()
    }

    fn fallback_reasons(&self) -> Vec<Reason> {
        let mut reasons: HashMap<&str, u64> = HashMap::new();
        let since = self.persisted.reasons_since;
        for j in self.jobs.iter().filter(|j| j.outcome == "fallback" && j.finished > since) {
            *reasons.entry(&j.detail).or_default() += 1;
        }
        let mut out: Vec<Reason> =
            reasons.into_iter().map(|(r, n)| Reason { reason: r.to_owned(), count: n }).collect();
        out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.reason.cmp(&b.reason)));
        out.truncate(10);
        out
    }

    /// Starts to count the reasons again. The jobs stay in the history.
    pub fn clear_reasons(&mut self) {
        self.persisted.reasons_since = now_secs();
    }

    pub fn stats(&self, max_points: usize) -> Stats {
        let mut totals = Tally { name: "all".into(), ..Tally::default() };
        let mut per: BTreeMap<&str, Tally> = BTreeMap::new();
        for b in &self.builds {
            totals.add(b);
            per.entry(&b.initiator).or_insert_with(|| Tally { name: b.initiator.clone(), ..Tally::default() }).add(b);
        }
        let samples: Vec<UtilSample> = self.util.iter().copied().collect();
        Stats {
            totals,
            initiators: per.into_values().collect(),
            utilization: history::downsample(&samples, max_points, average),
            fallback_reasons: self.fallback_reasons(),
        }
    }

    /// All builds in the history with their jobs, oldest first.
    pub fn export(&self) -> Vec<BuildExport> {
        let mut jobs: HashMap<u64, Vec<JobView>> = HashMap::new();
        for j in &self.jobs {
            let command = j.command.filter(|c| self.command(*c).is_some());
            // The build has the same tag, so the jobs don't need it.
            jobs.entry(j.build).or_default().push(JobView { command, tag: None, ..j.clone() });
        }
        let mut with_jobs = |b: &Build| BuildExport { build: b.clone(), jobs: jobs.remove(&b.id).unwrap_or_default() };
        self.builds.iter().map(&mut with_jobs).collect()
    }

    // -- audit -------------------------------------------------------------

    pub fn audit(&mut self, user: &str, action: &str, detail: String) {
        let e = AuditEntry { time: now_secs(), user: user.to_owned(), action: action.to_owned(), detail };
        if let Some(f) = &mut self.files {
            log_err("audit log", f.audit.append(&e));
        }
        self.audit.push_back(e);
        if self.audit.len() > AUDIT_KEEP {
            self.audit.pop_front();
        }
    }

    /// Newest first.
    pub fn audit_log(&self) -> Vec<AuditEntry> {
        self.audit.iter().rev().cloned().collect()
    }

    // -- autoscaling --------------------------------------------------------

    pub fn pool_loads(&self) -> Vec<PoolLoad> {
        let now = Instant::now();
        let (users, claims): (Vec<String>, Vec<Claim>) = self
            .demands(now)
            .map(|(name, want)| {
                let (pool, weight) = self.initiator_policy(name);
                (pool, Claim { weight, want })
            })
            .unzip();
        let shares = fairshare::shares(&self.slot_groups(&users), &claims);
        // By pool: the jobs, and those without a slot.
        let mut loads: BTreeMap<String, (u32, u32)> = BTreeMap::new();
        for ((pool, claim), share) in users.into_iter().zip(&claims).zip(&shares) {
            let load = loads.entry(pool).or_default();
            load.0 += claim.want;
            load.1 += claim.want - share.slots;
        }
        let load = |(pool, (want, missing)): (String, (u32, u32))| {
            let offered = self.offered_slots(&pool);
            // Others may use slots of this pool, so count what is really missing.
            let demand = if missing > 0 { offered + missing } else { want.min(offered) };
            PoolLoad { pool, demand, offered }
        };
        loads.into_iter().map(load).collect()
    }

    pub fn idle_helpers(&self) -> Vec<HelperIdle> {
        let now = Instant::now();
        self.helpers
            .iter()
            .filter(|(_, h)| Self::online(h, now))
            .map(|(name, h)| HelperIdle {
                name: name.clone(),
                addr: h.addr.clone(),
                pool: self.helper_pool(name, h),
                idle_since: h.idle_since,
            })
            .collect()
    }

    // -- snapshot ------------------------------------------------------------

    fn helper_view(&self, name: &str, h: &Helper, now: Instant) -> HelperView {
        let excl = self.exclusion(name, h, now);
        let st = h.status.as_ref();
        HelperView {
            unreachable: (Self::online(h, now) && h.reach.failures >= REACH_FAILURES).then(|| h.reach.error.clone()),
            name: name.to_owned(),
            addr: h.addr.clone(),
            online: Self::online(h, now),
            platform: format!("{}/{}", h.info.platform.os, h.info.platform.arch),
            sandbox: h.info.sandbox,
            own_slots: h.info.slots,
            slots: st.map(|s| s.slots).unwrap_or(0),
            running: st.map(|s| s.running).unwrap_or(0),
            running_jobs: h
                .jobs
                .iter()
                .map(|j| RunningJobView { job: j.clone(), canceled: h.cancel.contains(&j.id) })
                .collect(),
            load: st.map(|s| s.load).unwrap_or(0.0),
            free_mem_mb: st.and_then(|s| s.free_mem_mb),
            accepting: st.is_some_and(|s| s.accepting),
            offered: excl.is_none(),
            status: excl.unwrap_or_else(|| "available".into()),
            settings: self.helper_settings(name),
            jobs_done: h.jobs_done,
            pool: self.helper_pool(name, h),
            own_pool: h.pool.clone(),
            machine: self.machine_info(Kind::Helper, name),
            agent: self.agent_view(Kind::Helper, name),
        }
    }

    /// Records an update check: the agent's build and the version it should install.
    pub fn agent_seen(&mut self, build: &update::AgentBuild, about: AgentView) {
        let view = AgentView { version: Some(build.version.clone()), target: Some(build.target.clone()), ..about };
        let old = self.agents.insert((build.program.clone(), build.name.clone()), view);
        if old.is_some_and(|o| o.version.as_ref() != Some(&build.version)) {
            let kind = if build.program == update::HELPER { Kind::Helper } else { Kind::Initiator };
            self.upgrades.remove(&(kind, build.name.clone()));
        }
    }

    pub fn agents(&self) -> BTreeMap<(String, String), AgentView> {
        self.agents.clone()
    }

    /// What there is now for an agent that still runs `version`.
    pub fn agent_offer(
        &mut self,
        (program, name): (&str, &str),
        version: &str,
        available: Option<String>,
        update: Option<String>,
    ) {
        let agent = self.agents.get_mut(&(program.to_owned(), name.to_owned()));
        if let Some(a) = agent.filter(|a| a.version.as_deref() == Some(version)) {
            a.update = update;
            a.available = available;
        }
    }

    /// Asks a machine to upgrade. Returns the new version, or why not.
    pub fn ask_upgrade(&mut self, kind: Kind, name: &str) -> Result<String, String> {
        let agent = self.agent_view(kind, name);
        let version = match agent {
            AgentView { not_upgradable: Some(why), .. } => return Err(format!("{name}: {why}")),
            AgentView { update, .. } => update.unwrap_or_default(),
        };
        self.upgrades.insert((kind, name.to_owned()), Upgrade { asked: Instant::now(), sent: false });
        Ok(version)
    }

    fn not_upgradable(&self, kind: Kind, name: &str, a: &AgentView) -> Option<String> {
        let now = Instant::now();
        let online = match kind {
            Kind::Helper => self.helpers.get(name).is_some_and(|h| Self::online(h, now)),
            Kind::Initiator => self.initiators.get(name).is_some_and(|i| Self::initiator_online(i, now)),
        };
        if !online {
            return Some("The machine is offline.".into());
        }
        let Some(version) = &a.version else {
            return Some("It has not told its version yet. Older versions only do that every 10 minutes.".into());
        };
        if a.updates_off {
            return Some("auto_update = false is set on the machine. Run corefarm upgrade there.".into());
        }
        if a.update.is_some() {
            return None;
        }
        Some(match (&a.want, &a.available) {
            (Some(want), None) => {
                format!("Its own config asks for version {want} (update_version), which the coordinator doesn't have.")
            }
            (Some(want), Some(_)) => format!("Its own config keeps it at version {want} (update_version)."),
            (None, None) => "The coordinator has no newer version for this machine.".into(),
            (None, Some(v)) if v == version => "It already has the version that the coordinator offers.".into(),
            (None, Some(v)) => format!("The coordinator only has version {v}, which is not newer."),
        })
    }

    /// Whether to tell this machine to upgrade. Only true once.
    pub fn take_upgrade(&mut self, kind: Kind, name: &str) -> bool {
        let upgrade = self.upgrades.get_mut(&(kind, name.to_owned()));
        upgrade.is_some_and(|u| !std::mem::replace(&mut u.sent, true))
    }

    /// What a helper or initiator said about its machine. Older versions say nothing.
    pub fn set_machine_info(&mut self, kind: Kind, name: &str, info: MachineInfo) {
        self.machine_infos.insert((kind, name.to_owned()), corefarm_proto::machine::limited(info));
    }

    fn machine_info(&self, kind: Kind, name: &str) -> MachineInfo {
        self.machine_infos.get(&(kind, name.to_owned())).cloned().unwrap_or_default()
    }

    fn agent_view(&self, kind: Kind, name: &str) -> AgentView {
        let upgrade = self.upgrades.get(&(kind, name.to_owned()));
        let agent = self.agent(kind.program(), name);
        let upgrading = agent.update.is_some() && upgrade.is_some_and(|u| u.asked.elapsed() < UPGRADE_WAIT);
        AgentView { upgrading, not_upgradable: self.not_upgradable(kind, name, &agent), ..agent }
    }

    /// The last update check of `program` named `name`.
    pub fn agent(&self, program: &str, name: &str) -> AgentView {
        self.agents.get(&(program.to_owned(), name.to_owned())).cloned().unwrap_or_default()
    }

    /// Settings stored for a helper that hasn't connected since the start.
    fn absent_helper_view(name: &str, s: &HelperSettings) -> HelperView {
        HelperView {
            unreachable: None,
            name: name.to_owned(),
            addr: String::new(),
            online: false,
            platform: String::new(),
            sandbox: false,
            own_slots: 0,
            slots: 0,
            running: 0,
            running_jobs: Vec::new(),
            load: 0.0,
            free_mem_mb: None,
            accepting: false,
            offered: false,
            status: "never seen since start".into(),
            machine: MachineInfo::new(),
            agent: AgentView::default(),
            settings: s.clone(),
            jobs_done: 0,
            pool: s.pool.clone().unwrap_or_else(|| DEFAULT_POOL.into()),
            own_pool: String::new(),
        }
    }

    fn initiator_view(&self, name: &str, now: Instant) -> InitiatorView {
        let i = self.initiators.get(name);
        let (pool, priority) = self.initiator_policy(name);
        let online = i.is_some_and(|i| Self::initiator_online(i, now));
        InitiatorView {
            name: name.to_owned(),
            online,
            jobs: i.map_or(0, |i| i.jobs),
            pool,
            own_pool: i.map(|i| i.pool.clone()).unwrap_or_default(),
            priority,
            own_priority: i.map_or(1, |i| i.priority),
            local_slots: i.map_or(0, |i| i.local_slots),
            demand: i.filter(|_| online).map(|i| i.demand).unwrap_or_default(),
            max_remote: if online { self.max_remote_for(name) } else { None },
            settings: self.initiator_settings(name),
            machine: self.machine_info(Kind::Initiator, name),
            agent: self.agent_view(Kind::Initiator, name),
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let now = Instant::now();
        let mut helpers: Vec<HelperView> = self.helpers.iter().map(|(n, h)| self.helper_view(n, h, now)).collect();
        let absent: BTreeSet<&String> = self.persisted.helpers.keys().chain(&self.persisted.joined_helpers).collect();
        for name in absent.into_iter().filter(|n| !self.helpers.contains_key(*n)) {
            helpers.push(Self::absent_helper_view(name, &self.helper_settings(name)));
        }
        let kept = self.persisted.initiators.keys().chain(&self.persisted.joined_initiators);
        let names: BTreeSet<&String> = self.initiators.keys().chain(kept).collect();
        let initiators: Vec<InitiatorView> = names.into_iter().map(|n| self.initiator_view(n, now)).collect();
        let pools: BTreeSet<String> = std::iter::once(DEFAULT_POOL.to_owned())
            .chain(self.persisted.pools.iter().cloned())
            .chain(helpers.iter().flat_map(|h| pools::names(&h.pool)).map(String::from))
            .chain(initiators.iter().map(|i| i.pool.clone()))
            .collect();
        let totals = Totals {
            helpers_online: helpers.iter().filter(|h| h.online).count(),
            slots_offered: helpers.iter().filter(|h| h.offered).map(|h| h.slots).sum(),
            running: helpers.iter().filter(|h| h.online).map(|h| h.running).sum(),
            jobs: self.totals_jobs,
            cached: self.totals_cached,
            remote: self.totals_remote,
            demand: self.demand_total(now),
        };
        Snapshot {
            version: corefarm_proto::update::agent_version(),
            totals,
            settings: self.persisted.settings.clone(),
            helpers,
            initiators,
            pools: pools.into_iter().collect(),
            removed: self.persisted.removed.clone(),
            builds: self.builds.iter().rev().take(200).cloned().collect(),
            jobs: self.jobs.iter().rev().take(RECENT_JOBS).cloned().collect(),
        }
    }
}

fn average(chunk: &[UtilSample]) -> UtilSample {
    let n = chunk.len().max(1) as u64;
    let avg = |f: fn(&UtilSample) -> u32| (chunk.iter().map(|s| u64::from(f(s))).sum::<u64>() / n) as u32;
    UtilSample {
        t: chunk.last().map_or(0, |s| s.t),
        busy: avg(|s| s.busy),
        offered: avg(|s| s.offered),
        demand: avg(|s| s.demand),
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
        HelperInfo {
            version: 4,
            platform: Platform::current(),
            sandbox: true,
            slots: 8,
            toolchains: Vec::new(),
            gcc_toolchains: Vec::new(),
        }
    }

    fn status(slots: u32, load: f64) -> HelperStatus {
        HelperStatus { running: 0, slots, load, free_mem_mb: Some(4096), accepting: true, paused_reason: None }
    }

    fn hello(pool: Option<&str>, priority: Option<u32>) -> InitiatorHello {
        InitiatorHello { pool: pool.map(String::from), priority, local_slots: 2 }
    }

    #[test]
    fn unreachable_helpers_get_a_warning() {
        let mut s = State::new(Persisted::default());
        let conn = s.helper_connected("a", "10.0.0.1:7700".into(), info(), None);
        s.helper_status("a", status(8, 0.1));
        assert_eq!(s.reach_due(), [("a".to_owned(), conn, "10.0.0.1:7700".to_owned())]);
        assert_eq!(s.reach_checked("a", conn, Some("timeout".into())), None, "one failure may be bad luck");
        assert!(s.reach_due().is_empty());
        assert_eq!(s.snapshot().helpers[0].unreachable, None);
        assert_eq!(s.reach_checked("a", conn, Some("timeout".into())).as_deref(), Some("timeout"));
        assert_eq!(s.reach_checked("a", conn, Some("timeout".into())), None, "only logged once");
        assert_eq!(s.snapshot().helpers[0].unreachable.as_deref(), Some("timeout"));
        // Only a warning: initiators in another network may still reach it.
        assert_eq!(s.offered(None).len(), 1);
        s.reach_checked("a", conn + 1, None);
        assert!(s.snapshot().helpers[0].unreachable.is_some(), "result of another connection");
        s.reach_checked("a", conn, None);
        assert_eq!(s.snapshot().helpers[0].unreachable, None);
    }

    #[test]
    fn jobs_are_canceled_once() {
        let job = |id| RunningJob { id, label: format!("exec {id}"), peer: "10.0.0.2:5".into(), millis: 7 };
        let mut s = State::new(Persisted::default());
        s.helper_connected("a", "10.0.0.1:7700".into(), info(), None);
        s.helper_status("a", status(8, 0.1));
        assert!(s.helper_jobs("a", vec![job(1), job(2)]).is_empty());
        assert_eq!(s.cancel_job("a", 3), None, "no such job");
        assert_eq!(s.cancel_job("b", 1), None, "no such helper");
        assert_eq!(s.cancel_job("a", 2).as_deref(), Some("exec 2"));
        let canceled = |s: &State| s.snapshot().helpers[0].running_jobs.iter().map(|j| j.canceled).collect::<Vec<_>>();
        assert_eq!(canceled(&s), [false, true]);
        assert_eq!(s.helper_jobs("a", vec![job(1), job(2)]), [2]);
        assert!(s.helper_jobs("a", vec![job(1)]).is_empty(), "it has ended");
        assert_eq!(canceled(&s), [false]);
    }

    #[test]
    fn helpers_are_offered_when_healthy() {
        let mut s = State::new(Persisted::default());
        let conn = s.helper_connected("a", "10.0.0.1:7700".into(), info(), None);
        assert!(s.offered(None).is_empty(), "no status yet");
        s.helper_status("a", status(8, 0.1));
        let o = s.offered(None);
        assert_eq!(o.len(), 1);
        assert_eq!((o[0].addr.as_str(), o[0].slots), ("10.0.0.1:7700", 8));

        s.persisted.settings.max_load = Some(0.5);
        s.helper_status("a", status(8, 0.9));
        assert!(s.offered(None).is_empty());
        assert!(s.snapshot().helpers[0].status.contains("busy"));

        s.persisted.settings.max_load = None;
        s.persisted.settings.min_free_mem_mb = Some(8192);
        assert!(s.offered(None).is_empty());
        s.persisted.settings.min_free_mem_mb = None;
        assert_eq!(s.offered(None).len(), 1);

        // The end of an older connection doesn't take the new one offline.
        let newer = s.helper_connected("a", "10.0.0.1:7700".into(), info(), None);
        s.helper_status("a", status(8, 0.1));
        s.helper_disconnected("a", conn);
        assert_eq!(s.offered(None).len(), 1);
        s.helper_disconnected("a", newer);
        assert!(s.offered(None).is_empty());
    }

    #[test]
    fn helper_settings_are_returned_and_persisted() {
        let mut s = State::new(Persisted::default());
        s.helper_connected("a", "x:1".into(), info(), None);
        assert_eq!(s.helper_status("a", status(8, 0.0)), HelperSettings::default());
        let off = HelperSettings { enabled: false, slots: Some(2), ..HelperSettings::default() };
        s.set_helper_settings("a", off.clone());
        assert_eq!(s.helper_status("a", status(2, 0.0)), off);
        assert!(s.offered(None).is_empty());
        // Back to defaults: nothing left to persist.
        s.set_helper_settings("a", HelperSettings::default());
        assert!(s.persisted.helpers.is_empty());

        let dir = std::env::temp_dir().join(format!("corefarm-coord-{}", std::process::id()));
        let path = dir.join("state.json");
        s.set_helper_settings(
            "b",
            HelperSettings {
                slots: Some(1),
                pool: Some("gpu".into()),
                comment: Some("4th floor".into()),
                ..HelperSettings::default()
            },
        );
        s.set_initiator_settings("me@box", InitiatorSettings { priority: Some(3), ..InitiatorSettings::default() });
        s.persisted.settings.max_remote_per_initiator = Some(64);
        save_persisted(&path, &s.persisted).unwrap();
        assert_eq!(load_persisted(&path).unwrap(), s.persisted);
        assert_eq!(load_persisted(&dir.join("missing.json")).unwrap(), Persisted::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn job(outcome: JobOutcome, started_ms: u64) -> JobReport {
        JobReport {
            label: "a.c".into(),
            outcome,
            started_ms,
            millis: 500,
            served_bytes: 10,
            lane: Some(0),
            success: true,
            build: None,
        }
    }

    #[test]
    fn tagged_jobs_form_their_own_builds() {
        let mut s = State::new(Persisted::default());
        s.initiator_connected("me@box", hello(None, None));
        let tag = |id: &str| BuildTag {
            id: id.into(),
            project: "app".into(),
            cwd: "/w/app".into(),
            command: format!("make {id}"),
        };
        let tagged = |id: &str, t| JobReport { build: Some(tag(id)), ..job(JobOutcome::Local, t) };
        // Two builds running at the same time, plus an untagged job, and a
        // tagged job long after the first ones: still the same build.
        s.record(
            "me@box",
            vec![tagged("a", 1_000_000), tagged("b", 1_000_100), job(JobOutcome::Local, 1_000_200)],
            Vec::new(),
        );
        s.record("me@box", vec![tagged("a", 9_000_000)], Vec::new());
        let snap = s.snapshot();
        assert_eq!(snap.builds.len(), 3);
        let a = snap.builds.iter().find(|b| b.command == "make a").unwrap();
        assert_eq!((a.local, a.label.as_str(), a.cwd.as_str()), (2, "app: make a", "/w/app"));
        assert!(snap.builds.iter().any(|b| b.label.is_empty() && b.local == 1));
    }

    #[test]
    fn jobs_group_into_builds() {
        let mut s = State::new(Persisted::default());
        s.helper_connected("h", "10.0.0.1:7700".into(), info(), None);
        s.initiator_connected("me@box", hello(None, None));
        let remote = JobOutcome::Remote { helper: "10.0.0.1:7700".into(), mode: Mode::Exec };
        let failed = JobReport { success: false, ..job(JobOutcome::Local, 1_000_100) };
        s.record(
            "me@box",
            vec![job(JobOutcome::Local, 1_000_000), job(remote, 1_005_000), job(JobOutcome::Cached, 1_010_000), failed],
            Vec::new(),
        );
        let from = JobOutcome::FallbackFrom { helper: "10.0.0.1:7700".into(), reason: "x".into() };
        s.record("me@box", vec![job(from, 1_100_000)], Vec::new());
        let snap = s.snapshot();
        assert_eq!(snap.builds.len(), 2);
        let first = &snap.builds[1];
        assert_eq!((first.local, first.remote, first.cached, first.fallback, first.failed), (2, 1, 1, 0, 1));
        assert_eq!((first.started_ms, first.ended_ms, first.wall_ms), (1_000_000, 1_010_500, 10_500));
        assert_eq!(snap.builds[0].fallback, 1);
        assert_eq!(snap.totals.jobs, 5);
        assert_eq!(snap.totals.cached, 1);
        assert_eq!(snap.helpers[0].jobs_done, 1);
        assert_eq!(snap.jobs[0].outcome, "fallback");
        assert_eq!(snap.jobs[0].host, "h", "fallback attempts sit on the helper's lane");
        assert_eq!(snap.jobs.iter().find(|j| j.outcome == "remote").unwrap().detail, "h (exec)");
        assert_eq!(snap.initiators[0].jobs, 5);
        let (b, jobs) = s.build(first.id).unwrap();
        assert_eq!((b.id, jobs.len()), (first.id, 4));
        assert!(s.build(99).is_none());
        // Protocol 3 reports still convert.
        let legacy =
            JobRecord { label: "x".into(), outcome: JobOutcome::Local, millis: 100, served_bytes: 0, finished: 1_101 };
        assert_eq!(from_record(legacy).started_ms, 1_100_900);
    }

    #[test]
    fn keeps_the_newest_commands() {
        let mut s = State::new(Persisted::default());
        let two = || vec![job(JobOutcome::Local, 1_000_000), job(JobOutcome::Local, 1_000_100)];
        s.record("a", two(), vec![None, Some("gcc -c a.c".into())]);
        let ids = |s: &State| s.build(1).unwrap().1.iter().map(|j| j.command).collect::<Vec<_>>();
        assert_eq!(ids(&s), [None, Some(1)]);
        assert_eq!(s.command(1), Some("gcc -c a.c"));
        s.record("a", two(), vec![Some("x".repeat(COMMANDS_KEEP_BYTES))]);
        assert_eq!(ids(&s), [None, None, Some(2), None], "the old one made room");
        assert_eq!((s.command(1), s.command(3)), (None, None));
    }

    #[test]
    fn saved_time_estimate() {
        let j = JobView {
            build: 1,
            initiator: "i".into(),
            label: "a".into(),
            outcome: "remote".into(),
            detail: String::new(),
            host: String::new(),
            lane: None,
            started_ms: 0,
            millis: 10_000,
            served_bytes: 0,
            finished: 0,
            success: true,
            initiator_slots: 4,
            tag: None,
            command: None,
        };
        let mut b = Build::new(&j);
        b.add(&j);
        b.job_millis = 80_000;
        // 80 s of jobs on 4 local slots: 20 s; it took 10 s.
        assert_eq!(b.saved_ms(), 10_000);
        b.local_slots = 0;
        assert_eq!(b.saved_ms(), 70_000, "no local slots compares with one");
        b.local_slots = 16;
        assert_eq!(b.saved_ms(), 0, "never negative");
    }

    #[test]
    fn joined_machines_are_remembered_until_removed() {
        let mut s = State::new(Persisted::default());
        s.joined(Kind::Helper, "box");
        s.joined(Kind::Initiator, "me@box");
        // After a restart, before they connect.
        let mut s = State::new(std::mem::take(&mut s.persisted));
        assert!(s.snapshot().helpers[0].settings.enabled);
        assert!(s.snapshot().initiators[0].settings.enabled);

        // Joining again doesn't change a known one.
        s.set_helper_settings("box", HelperSettings { enabled: false, ..HelperSettings::default() });
        s.joined(Kind::Helper, "box");
        assert!(!s.helper_settings("box").enabled);

        // Also while it is connected.
        let conn = s.helper_connected("box", "x:1".into(), info(), None);
        assert!(s.is_registered(Kind::Helper, "box"));
        assert!(s.remove_machine(Kind::Helper, "box"));
        assert!(!s.is_registered(Kind::Helper, "box"));
        s.helper_disconnected("box", conn);
        assert!(s.remove_machine(Kind::Initiator, "me@box"));
        assert!(!s.remove_machine(Kind::Initiator, "nobody"));
        assert_eq!((s.snapshot().helpers.len(), s.snapshot().initiators.len()), (0, 0));

        // They stay out over a restart, until they are allowed or join again.
        let mut s = State::new(std::mem::take(&mut s.persisted));
        assert!(s.is_removed(Kind::Helper, "box") && s.is_removed(Kind::Initiator, "me@box"));
        assert!(!s.is_removed(Kind::Initiator, "nobody"));
        assert!(s.allow(Kind::Helper, "box"));
        assert!(!s.allow(Kind::Helper, "box"));
        s.joined(Kind::Initiator, "me@box");
        assert!(!s.is_removed(Kind::Initiator, "me@box"));
        s.persisted.joined_initiators.clear();
        assert_eq!(s.persisted, Persisted::default());
    }

    #[test]
    fn machines_have_their_own_limits() {
        let mut s = State::new(Persisted::default());
        for name in ["a", "b"] {
            s.helper_connected(name, "x:1".into(), info(), None);
            s.helper_status(name, status(4, 0.5));
        }
        s.persisted.settings.max_load = Some(0.4);
        assert!(s.offered(None).is_empty(), "the farm's limit");
        s.set_helper_settings("a", HelperSettings { max_load: Some(0.9), ..HelperSettings::default() });
        assert_eq!(s.offered(None).len(), 1, "its own limit wins");

        s.initiator_connected("me", hello(None, None));
        s.persisted.settings.max_remote_per_initiator = Some(10);
        s.set_initiator_settings("me", InitiatorSettings { max_remote: Some(3), ..InitiatorSettings::default() });
        assert_eq!((s.max_remote_for("me"), s.offered_to("me").len()), (Some(3), 1));
        let info = MachineInfo::from([("cores".to_owned(), "8".to_owned())]);
        s.set_machine_info(Kind::Helper, "a", info.clone());
        assert_eq!(s.snapshot().helpers[0].machine, info);
        assert!(s.snapshot().initiators[0].machine.is_empty());
        // 0: no limit, whatever the farm has.
        s.set_initiator_settings("me", InitiatorSettings { max_remote: Some(0), ..InitiatorSettings::default() });
        assert_eq!(s.max_remote_for("me"), None);
        s.set_helper_settings("a", HelperSettings { max_load: Some(0.0), ..HelperSettings::default() });
        assert_eq!(s.offered_to("me").len(), 1);
        s.initiator_seen("me", Demand { remote: 0, waiting: 5 });
        assert_eq!(s.snapshot().totals.demand, 5);
        s.set_initiator_settings("me", InitiatorSettings { enabled: false, ..InitiatorSettings::default() });
        assert_eq!((s.max_remote_for("me"), s.offered_to("me").len()), (Some(0), 0), "it builds alone");
        assert_eq!(s.snapshot().totals.demand, 0);
        // Settings from an older version have no such field.
        assert!(serde_json::from_str::<InitiatorSettings>("{}").unwrap().enabled);

        s.sample_machines();
        assert_eq!(s.machine_history(Kind::Helper, "a")[0].load, Some(0.5));
        assert_eq!(s.machine_history(Kind::Initiator, "me")[0].waiting, Some(5));
        assert!(s.machine_history(Kind::Helper, "me").is_empty());
    }

    #[test]
    fn history_survives_a_restart_and_stays_bounded() {
        let dir = std::env::temp_dir().join(format!("corefarm-hist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state_file = dir.join("coordinator.json");
        let mut s = State::with_history(Persisted::default(), &state_file, 3);
        s.initiator_connected("me@box", hello(None, None));
        s.record("me@box", (0..5).map(|i| job(JobOutcome::Local, 1_000_000 + i * 1000)).collect(), Vec::new());
        s.record("me@box", vec![job(JobOutcome::Local, 9_000_000)], Vec::new());
        s.audit("ann", "settings", "max_load=0.5".into());
        s.sample_utilization();
        let last_build = s.snapshot().builds[0].id;
        drop(s);

        let mut s = State::with_history(Persisted::default(), &state_file, 3);
        let snap = s.snapshot();
        assert_eq!(snap.jobs.len(), 3, "capped");
        assert_eq!(snap.builds[0].id, last_build, "build ids survive");
        assert_eq!(s.audit_log()[0].user, "ann");
        assert_eq!(s.stats(10).utilization.len(), 1);
        s.initiator_connected("me@box", hello(None, None));
        s.record("me@box", vec![job(JobOutcome::Local, 99_000_000)], Vec::new());
        assert_eq!(s.snapshot().builds[0].id, last_build + 1, "new ids continue after the loaded ones");

        s.clear_builds().unwrap();
        let snap = s.snapshot();
        assert!(snap.builds.is_empty() && snap.jobs.is_empty());
        assert_eq!((snap.totals.jobs, snap.initiators[0].jobs), (0, 0));
        s.record("me@box", vec![job(JobOutcome::Local, 99_000_000)], Vec::new());
        assert_eq!(s.snapshot().builds[0].id, last_build + 2, "no id is used twice");
        s.clear_builds().unwrap();
        drop(s);
        let s = State::with_history(Persisted::default(), &state_file, 3);
        assert!(s.snapshot().builds.is_empty(), "also cleared on the disk");
        assert_eq!(s.audit_log().len(), 1, "the audit log stays");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stats_and_export() {
        let mut s = State::new(Persisted::default());
        s.initiator_connected("a", hello(None, None));
        s.initiator_connected("b", hello(None, None));
        s.record(
            "a",
            vec![job(JobOutcome::Local, 1_000_000), job(JobOutcome::Fallback("why, oh".into()), 1_000_100)],
            Vec::new(),
        );
        s.record("b", vec![job(JobOutcome::Cached, 1_000_000)], Vec::new());
        let st = s.stats(100);
        assert_eq!(st.totals.jobs, 3);
        assert_eq!(st.initiators.len(), 2);
        assert_eq!(st.initiators[0].fallback, 1);
        assert_eq!(st.fallback_reasons[0].reason, "why, oh");
        s.clear_reasons();
        assert!(s.stats(100).fallback_reasons.is_empty());
        assert_eq!(s.stats(100).totals.fallback, 1, "the history stays");
        let later = (now_secs() + 60) * 1000;
        s.record("a", vec![job(JobOutcome::Fallback("new".into()), later)], Vec::new());
        assert_eq!(s.stats(100).fallback_reasons[0].reason, "new");
        let all = s.export();
        assert_eq!(all.iter().map(|b| b.jobs.len()).collect::<Vec<_>>(), [2, 1, 1]);
        assert!(all.iter().all(|b| b.jobs.iter().all(|j| j.build == b.build.id)));
        assert_eq!(all[0].jobs[1].detail, "why, oh");
    }

    #[test]
    fn pools_filter_offered_helpers() {
        let mut s = State::new(Persisted::default());
        s.helper_connected("cpu", "10.0.0.1:1".into(), info(), None);
        s.helper_connected("gpu", "10.0.0.2:1".into(), info(), Some("gpu".into()));
        s.helper_status("cpu", status(4, 0.0));
        s.helper_status("gpu", status(4, 0.0));
        s.initiator_connected("me", hello(None, None));
        s.initiator_connected("ml", hello(Some("gpu"), None));
        let names = |v: Vec<HelperEntry>| v.into_iter().map(|h| h.name).collect::<Vec<_>>();
        assert_eq!(names(s.offered_to("me")), ["cpu"]);
        assert_eq!(names(s.offered_to("ml")), ["gpu"]);
        // Moved in the UI.
        s.set_helper_settings("cpu", HelperSettings { pool: Some("gpu".into()), ..HelperSettings::default() });
        assert!(s.offered_to("me").is_empty());
        assert_eq!(s.offered_to("ml").len(), 2);
        s.set_initiator_settings("me", InitiatorSettings { pool: Some("gpu".into()), ..InitiatorSettings::default() });
        assert_eq!(s.offered_to("me").len(), 2);
        assert_eq!(s.snapshot().pools, ["default", "gpu"]);
    }

    #[test]
    fn fair_share_between_active_initiators() {
        let mut s = State::new(Persisted::default());
        s.helper_connected("h", "10.0.0.1:1".into(), info(), None);
        s.helper_status("h", status(12, 0.0));
        s.initiator_connected("a", hello(None, Some(3)));
        s.initiator_connected("b", hello(None, None));
        // Alone: no limit beyond the cap.
        s.initiator_seen("a", Demand { remote: 0, waiting: 50 });
        assert_eq!(s.max_remote_for("a"), None);
        s.persisted.settings.max_remote_per_initiator = Some(10);
        assert_eq!(s.max_remote_for("a"), Some(10));
        s.persisted.settings.max_remote_per_initiator = None;
        // Both busy: split 3:1.
        s.initiator_seen("b", Demand { remote: 0, waiting: 50 });
        assert_eq!((s.max_remote_for("a"), s.max_remote_for("b")), (Some(9), Some(3)));
        // Priority changed in the UI.
        s.set_initiator_settings("b", InitiatorSettings { priority: Some(3), ..InitiatorSettings::default() });
        assert_eq!((s.max_remote_for("a"), s.max_remote_for("b")), (Some(6), Some(6)));
        // Other pools don't count.
        s.set_initiator_settings("b", InitiatorSettings { pool: Some("other".into()), ..InitiatorSettings::default() });
        assert_eq!(s.max_remote_for("a"), None);
        assert_eq!(s.pool_loads().len(), 2);
    }

    #[test]
    fn a_helper_works_for_all_its_pools() {
        let mut s = State::new(Persisted::default());
        s.helper_connected("both", "10.0.0.1:1".into(), info(), Some("default, gpu".into()));
        s.helper_connected("gpu", "10.0.0.2:1".into(), info(), Some("gpu".into()));
        s.helper_status("both", status(4, 0.0));
        s.helper_status("gpu", status(4, 0.0));
        s.initiator_connected("me", hello(None, None));
        s.initiator_connected("ml", hello(Some("gpu"), None));
        assert_eq!(s.offered_to("me").len(), 1);
        assert_eq!(s.offered_to("ml").len(), 2);
        assert_eq!(s.snapshot().pools, ["default", "gpu"]);
        // `ml` alone has the other helper, so `me` gets all of the shared one.
        s.initiator_seen("me", Demand { remote: 0, waiting: 50 });
        s.initiator_seen("ml", Demand { remote: 0, waiting: 50 });
        assert_eq!((s.max_remote_for("me"), s.max_remote_for("ml")), (Some(4), Some(4)));
        // Both pools are short of the same 92 slots, not more.
        let missing: u32 = s.pool_loads().iter().map(|l| l.demand - l.offered).sum();
        assert_eq!(missing, 92);
    }

    #[test]
    fn machines_stay_in_a_renamed_pool() {
        let mut s = State::new(Persisted::default());
        s.helper_connected("own", "10.0.0.1:1".into(), info(), Some("a,old".into()));
        s.initiator_connected("me", hello(Some("old"), None));
        s.set_helper_settings("absent", HelperSettings { pool: Some("old".into()), ..HelperSettings::default() });
        assert!(s.rename_pool("old", "a").unwrap_err().contains("already"));
        assert!(s.rename_pool("nope", "b").is_err());
        assert!(s.rename_pool("default", "b").is_err());
        assert_eq!(s.rename_pool("old", "new"), Ok(()));
        let now = s.snapshot();
        assert_eq!(now.pools, ["a", "default", "new"]);
        let helpers: Vec<&str> = now.helpers.iter().map(|h| h.pool.as_str()).collect();
        assert_eq!(helpers, ["a,new", "new"]);
        assert_eq!(now.initiators[0].pool, "new");
    }

    #[test]
    fn says_why_there_is_no_upgrade() {
        let mut s = State::new(Persisted::default());
        let hello = || InitiatorHello { pool: None, priority: None, local_slots: 1 };
        let build = |version: &str| update::AgentBuild {
            program: Kind::Initiator.program().into(),
            name: "me".into(),
            version: version.into(),
            target: "t".into(),
        };
        let v = |s: &str| Some(s.to_owned());
        let why = |s: &State| s.agent_view(Kind::Initiator, "me").not_upgradable.unwrap_or_default();
        assert!(why(&s).contains("offline"));
        s.initiator_connected("me", hello());
        assert!(why(&s).contains("not told its version"));
        let cases = [
            (AgentView::default(), "no newer version for this machine"),
            (AgentView { available: v("1.0.0"), ..AgentView::default() }, "already has"),
            (AgentView { available: v("0.9.0"), ..AgentView::default() }, "only has version 0.9.0"),
            (AgentView { want: v("0.8.0"), ..AgentView::default() }, "doesn't have"),
            (
                AgentView { want: v("1.0.0"), available: v("1.0.0"), ..AgentView::default() },
                "keeps it at version 1.0.0",
            ),
            (AgentView { update: v("2.0.0"), updates_off: true, ..AgentView::default() }, "auto_update = false"),
        ];
        for (about, text) in cases {
            s.agent_seen(&build("1.0.0"), about);
            assert!(why(&s).contains(text), "{text}: {}", why(&s));
            assert!(s.ask_upgrade(Kind::Initiator, "me").unwrap_err().contains(text));
        }
        s.agent_seen(&build("1.0.0"), AgentView { update: v("2.0.0"), available: v("2.0.0"), ..AgentView::default() });
        assert_eq!((why(&s), s.ask_upgrade(Kind::Initiator, "me")), (String::new(), Ok("2.0.0".into())));
    }

    #[test]
    fn only_unused_pools_can_be_removed() {
        let mut s = State::new(Persisted::default());
        s.add_pool("release");
        assert_eq!(s.snapshot().pools, ["default", "release"]);
        s.set_helper_settings("h", HelperSettings { pool: Some("a,release".into()), ..HelperSettings::default() });
        assert!(s.remove_pool("release").unwrap_err().contains("used by h"));
        s.set_helper_settings("h", HelperSettings::default());
        assert_eq!(s.remove_pool("release"), Ok(()));
        assert!(s.remove_pool("release").is_err());
        assert!(s.remove_pool("default").is_err());
        assert_eq!(s.snapshot().pools, ["default"]);
    }
}
