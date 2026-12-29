//! Slot scheduling: local slots first, then the helper that fits the job best
//! (see `Helper::rank`).
//!
//! Helpers come from the command line (static) or from a coordinator, which
//! can add, resize and remove them at any time. Removed helpers keep their
//! index (jobs in flight refer to it) but take no new jobs.

use std::collections::HashMap;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use corefarm_proto::gcc::GccNeed;
use corefarm_proto::msvc::{ToolchainKind, ToolchainNeed};
use corefarm_proto::{Demand, HelperEntry, HelperInfo, Mode, Modes, Platform};

pub const HELPER_DOWN_FOR: Duration = Duration::from_secs(30);

/// The toolchain a compile job needs from a helper in compile mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Need {
    Msvc(ToolchainNeed),
    Gcc(GccNeed),
}

impl Need {
    /// Why no helper qualifies, for the initiator's log and summary.
    fn missing(&self) -> String {
        match self {
            Need::Gcc(n) => format!("no helper has {}", n.describe()),
            Need::Msvc(n) => match &n.cl_version {
                Some(v) if !n.clang_cl => format!("no helper has cl.exe {v} for {}", n.target),
                Some(v) => format!("no helper has cl.exe {v} or clang-cl for {}", n.target),
                None => format!("no helper has clang-cl for {}", n.target),
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Local,
    /// Local run that doesn't count against slots: used when there are no
    /// local slots and no helper can take the job, so jobs never wait forever.
    Unmetered,
    Remote(usize, Mode),
}

pub struct Helper {
    pub addr: String,
    pub slots: usize,
    pub running: usize,
    pub down_until: Option<Instant>,
    /// Capabilities from the last successful `Hello` (or the coordinator);
    /// `None` until then.
    pub info: Option<HelperInfo>,
    /// Listed by the coordinator rather than on the command line.
    pub from_coordinator: bool,
    /// No longer listed by the coordinator.
    pub retired: bool,
}

impl Helper {
    pub fn new(addr: String, slots: usize) -> Self {
        Helper { addr, slots, running: 0, down_until: None, info: None, from_coordinator: false, retired: false }
    }

    fn free(&self) -> usize {
        self.slots.saturating_sub(self.running)
    }

    fn is_up(&self, now: Instant) -> bool {
        !self.retired && self.info.is_some() && self.down_until.is_none_or(|t| t <= now)
    }

    /// The MSVC toolchain this helper would compile a job with, if any.
    fn toolchain_for(&self, need: &ToolchainNeed) -> Option<ToolchainKind> {
        need.pick(&self.info.as_ref()?.toolchains)
    }

    /// Like `mode_for`, but MSVC jobs also need a suitable toolchain, and
    /// GCC jobs need one for compile mode (exec mode runs the initiator's).
    fn mode_for_need(&self, modes: Modes, need: Option<&Need>, local: &Platform, now: Instant) -> Option<Mode> {
        match need {
            None => self.mode_for(modes, local, now),
            Some(Need::Msvc(n)) => {
                self.toolchain_for(n)?;
                self.mode_for(modes, local, now)
            }
            Some(Need::Gcc(n)) => {
                let has = self.info.as_ref().is_some_and(|i| n.pick(&i.gcc_toolchains).is_some());
                self.mode_for(Modes { compile: modes.compile && has, ..modes }, local, now)
            }
        }
    }

    /// How well this helper fits a job in `mode`; the highest wins. The
    /// sandbox comes first, then the same system, then the most free slots.
    fn rank(&self, mode: Mode, local: &Platform) -> (bool, bool, usize) {
        let same_system = self.info.as_ref().is_some_and(|i| i.platform == *local);
        (mode == Mode::Exec, same_system, self.free())
    }

    /// The mode this helper would run a job in, if any.
    pub fn mode_for(&self, modes: Modes, local: &Platform, now: Instant) -> Option<Mode> {
        if !self.is_up(now) || self.slots == 0 {
            return None;
        }
        let info = self.info.as_ref()?;
        if modes.exec && info.sandbox && info.platform == *local {
            Some(Mode::Exec)
        } else if modes.compile {
            Some(Mode::Compile)
        } else {
            None
        }
    }
}

struct State {
    local_free: usize,
    helpers: Vec<Helper>,
    /// Limit on jobs running on helpers at once (coordinator setting).
    max_remote: Option<usize>,
    /// Jobs in `acquire` that found no free slot yet.
    waiting: usize,
    /// Jobs running unmetered: they would go to a helper if there was one.
    unmetered: usize,
}

impl State {
    fn remote_running(&self) -> usize {
        self.helpers.iter().map(|h| h.running).sum()
    }
}

pub struct Scheduler {
    local_total: usize,
    platform: Platform,
    state: Mutex<State>,
    cv: Condvar,
}

impl Scheduler {
    pub fn new(local_slots: usize, helpers: Vec<Helper>, platform: Platform) -> Self {
        Scheduler {
            local_total: local_slots,
            platform,
            state: Mutex::new(State { local_free: local_slots, helpers, max_remote: None, waiting: 0, unmetered: 0 }),
            cv: Condvar::new(),
        }
    }

    #[cfg(test)]
    pub fn acquire(&self, modes: Modes) -> Slot {
        self.acquire_with(modes, None)
    }

    /// `acquire` for a job that only helpers meeting `need` can compile.
    pub fn acquire_with(&self, modes: Modes, need: Option<&Need>) -> Slot {
        let mut st = self.state.lock().unwrap();
        st.waiting += 1;
        let slot = loop {
            let now = Instant::now();
            if st.local_free > 0 {
                st.local_free -= 1;
                break Slot::Local;
            }
            let room = st.max_remote.is_none_or(|m| st.remote_running() < m);
            let best = st
                .helpers
                .iter()
                .enumerate()
                .filter(|_| room)
                .filter(|(_, h)| h.free() > 0)
                .filter_map(|(i, h)| {
                    h.mode_for_need(modes, need, &self.platform, now).map(|m| (i, m, h.rank(m, &self.platform)))
                })
                .max_by_key(|&(_, _, rank)| rank);
            if let Some((i, mode, _)) = best {
                st.helpers[i].running += 1;
                break Slot::Remote(i, mode);
            }
            let any_capable = st.helpers.iter().any(|h| h.mode_for_need(modes, need, &self.platform, now).is_some());
            if self.local_total == 0 && !any_capable {
                st.unmetered += 1;
                break Slot::Unmetered;
            }
            // Timeout so that helpers coming back from "down" are noticed.
            st = self.cv.wait_timeout(st, Duration::from_millis(500)).unwrap().0;
        };
        st.waiting -= 1;
        slot
    }

    /// Work that could go to helpers right now, for the coordinator's fair
    /// share and autoscaling. A job waiting for a local slot counts too: it
    /// waits because no helper slot is free.
    pub fn demand(&self) -> Demand {
        let st = self.state.lock().unwrap();
        Demand { remote: st.remote_running() as u32, waiting: (st.waiting + st.unmetered) as u32 }
    }

    /// Jobs holding or waiting for a slot; an update waits for none.
    pub fn busy(&self) -> usize {
        let st = self.state.lock().unwrap();
        (self.local_total - st.local_free) + st.remote_running() + st.waiting + st.unmetered
    }

    pub fn release(&self, slot: Slot) {
        let mut st = self.state.lock().unwrap();
        match slot {
            Slot::Local => st.local_free += 1,
            Slot::Remote(i, _) => st.helpers[i].running -= 1,
            Slot::Unmetered => {
                st.unmetered -= 1;
                return;
            }
        }
        drop(st);
        self.cv.notify_all();
    }

    pub fn mark_down(&self, i: usize) {
        self.state.lock().unwrap().helpers[i].down_until = Some(Instant::now() + HELPER_DOWN_FOR);
    }

    /// Why jobs running on helper `i` might not finish: the coordinator no
    /// longer offers it, or it was marked down (another job on it failed).
    pub fn trouble(&self, i: usize) -> Option<&'static str> {
        let st = self.state.lock().unwrap();
        let h = &st.helpers[i];
        if h.retired {
            Some("no longer offered by the coordinator")
        } else if h.down_until.is_some_and(|t| t > Instant::now()) {
            Some("marked down")
        } else {
            None
        }
    }

    pub fn set_info(&self, i: usize, info: HelperInfo) {
        let mut st = self.state.lock().unwrap();
        st.helpers[i].info = Some(info);
        st.helpers[i].down_until = None;
        drop(st);
        self.cv.notify_all();
    }

    /// Why a job that runs locally could not go to any helper: some helper
    /// would take it, but none has the toolchain it needs. `None` when that
    /// is not the reason (no helpers, or a helper could take it).
    pub fn missing_toolchain(&self, modes: Modes, need: Option<&Need>) -> Option<String> {
        let need = need?;
        let st = self.state.lock().unwrap();
        let now = Instant::now();
        let willing: Vec<&Helper> =
            st.helpers.iter().filter(|h| h.mode_for(modes, &self.platform, now).is_some()).collect();
        let capable = willing.iter().any(|h| h.mode_for_need(modes, Some(need), &self.platform, now).is_some());
        (!willing.is_empty() && !capable).then(|| need.missing())
    }

    /// The MSVC toolchain helper `i` offers for `need`.
    pub fn helper_toolchain(&self, i: usize, need: &ToolchainNeed) -> Option<ToolchainKind> {
        self.state.lock().unwrap().helpers[i].toolchain_for(need)
    }

    pub fn helper_addr(&self, i: usize) -> String {
        self.state.lock().unwrap().helpers[i].addr.clone()
    }

    /// Local slots, and slots of helpers that are up (capped by the
    /// coordinator's limit), for `corefarm run` to size the build's `-j`.
    pub fn capacity(&self) -> (usize, usize) {
        let st = self.state.lock().unwrap();
        let now = Instant::now();
        let remote: usize = st.helpers.iter().filter(|h| h.is_up(now)).map(|h| h.slots).sum();
        (self.local_total, st.max_remote.map_or(remote, |m| remote.min(m)))
    }

    pub fn helper_count(&self) -> usize {
        self.state.lock().unwrap().helpers.len()
    }

    /// Static helpers due for a `Hello`: never probed or currently down.
    /// Coordinator helpers are described by the coordinator instead.
    pub fn needs_probe(&self, i: usize) -> bool {
        let st = self.state.lock().unwrap();
        let h = &st.helpers[i];
        !h.from_coordinator && (h.info.is_none() || h.down_until.is_some_and(|t| t > Instant::now()))
    }

    pub fn is_static(&self, i: usize) -> bool {
        !self.state.lock().unwrap().helpers[i].from_coordinator
    }

    /// Every helper's current state, for `corefarm doctor`. `error` is left
    /// for the caller to fill in.
    pub fn snapshot(&self) -> Vec<corefarm_proto::status::HelperState> {
        let st = self.state.lock().unwrap();
        let now = Instant::now();
        st.helpers
            .iter()
            .map(|h| corefarm_proto::status::HelperState {
                addr: h.addr.clone(),
                slots: h.slots as u32,
                running: h.running as u32,
                info: h.info.clone(),
                down: h.down_until.is_some_and(|t| t > now),
                from_coordinator: h.from_coordinator,
                retired: h.retired,
                error: None,
            })
            .collect()
    }

    /// Applies the coordinator's helper list. Returns log lines for changes.
    pub fn sync_coordinator(&self, entries: &[HelperEntry], max_remote: Option<u32>) -> Vec<String> {
        let mut log = Vec::new();
        let mut st = self.state.lock().unwrap();
        st.max_remote = max_remote.map(|n| n as usize);
        for e in entries {
            match st.helpers.iter_mut().position(|h| h.addr == e.addr) {
                Some(i) => {
                    let h = &mut st.helpers[i];
                    if !h.from_coordinator {
                        // Also given on the command line: that entry wins.
                        continue;
                    }
                    if h.retired || h.slots != e.slots as usize {
                        log.push(format!("helper {} ({}): {} slots", e.name, e.addr, e.slots));
                    }
                    h.slots = e.slots as usize;
                    h.retired = false;
                    h.info = Some(e.info.clone());
                }
                None => {
                    log.push(format!(
                        "helper {} ({}): {}/{}, sandbox: {}, {} slots (from coordinator)",
                        e.name,
                        e.addr,
                        e.info.platform.os,
                        e.info.platform.arch,
                        if e.info.sandbox { "yes" } else { "no" },
                        e.slots
                    ));
                    let mut h = Helper::new(e.addr.clone(), e.slots as usize);
                    h.info = Some(e.info.clone());
                    h.from_coordinator = true;
                    st.helpers.push(h);
                }
            }
        }
        for h in st.helpers.iter_mut().filter(|h| h.from_coordinator && !h.retired) {
            if !entries.iter().any(|e| e.addr == h.addr) {
                log.push(format!("helper {}: no longer offered by the coordinator", h.addr));
                h.retired = true;
            }
        }
        drop(st);
        self.cv.notify_all();
        log
    }
}

/// Numbers the jobs running at once on each machine (0, 1, ...), so the
/// coordinator's timeline can draw one lane per slot.
#[derive(Default)]
pub struct Lanes {
    busy: Mutex<HashMap<String, Vec<bool>>>,
}

impl Lanes {
    /// The lowest free lane of `machine` (`""` for this machine).
    pub fn take(&self, machine: &str) -> u32 {
        let mut busy = self.busy.lock().unwrap();
        let lanes = busy.entry(machine.to_owned()).or_default();
        let i = lanes.iter().position(|b| !b).unwrap_or_else(|| {
            lanes.push(false);
            lanes.len() - 1
        });
        lanes[i] = true;
        i as u32
    }

    pub fn give(&self, machine: &str, lane: u32) {
        if let Some(l) = self.busy.lock().unwrap().get_mut(machine).and_then(|v| v.get_mut(lane as usize)) {
            *l = false;
        }
    }
}

pub struct LaneGuard<'a> {
    lanes: &'a Lanes,
    machine: String,
    pub lane: u32,
}

impl<'a> LaneGuard<'a> {
    pub fn new(lanes: &'a Lanes, machine: &str) -> Self {
        LaneGuard { lanes, machine: machine.to_owned(), lane: lanes.take(machine) }
    }
}

impl Drop for LaneGuard<'_> {
    fn drop(&mut self) {
        self.lanes.give(&self.machine, self.lane);
    }
}

pub struct SlotGuard<'a> {
    pub sched: &'a Scheduler,
    pub slot: Slot,
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.sched.release(self.slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corefarm_proto::gcc::GccToolchain;

    fn linux() -> Platform {
        Platform { os: "linux".into(), arch: "x86_64".into() }
    }

    fn info(sandbox: bool, platform: Platform) -> HelperInfo {
        HelperInfo { version: 2, platform, sandbox, slots: 2, toolchains: Vec::new(), gcc_toolchains: Vec::new() }
    }

    fn helper(slots: usize, i: Option<HelperInfo>) -> Helper {
        let mut h = Helper::new("h:1".into(), slots);
        h.info = i;
        h
    }

    #[test]
    fn busy_counts_held_slots() {
        let s = Scheduler::new(1, vec![helper(1, Some(info(false, linux())))], linux());
        assert_eq!(s.busy(), 0);
        let compile = Modes { compile: true, exec: false };
        let local = s.acquire(compile);
        let remote = s.acquire(compile);
        assert_eq!(s.busy(), 2);
        s.release(local);
        s.release(remote);
        assert_eq!(s.busy(), 0);
    }

    const BOTH: Modes = Modes { compile: true, exec: true };
    const EXEC_ONLY: Modes = Modes { compile: false, exec: true };
    const COMPILE_ONLY: Modes = Modes { compile: true, exec: false };

    #[test]
    fn local_slots_first() {
        let s = Scheduler::new(1, vec![helper(4, Some(info(true, linux())))], linux());
        assert_eq!(s.acquire(BOTH), Slot::Local);
        assert_eq!(s.acquire(BOTH), Slot::Remote(0, Mode::Exec));
        s.release(Slot::Local);
        assert_eq!(s.acquire(BOTH), Slot::Local);
    }

    #[test]
    fn mode_selection() {
        let mac = Platform { os: "macos".into(), arch: "aarch64".into() };
        let s = Scheduler::new(
            0,
            vec![
                helper(1, Some(info(true, linux()))),
                helper(1, Some(info(false, linux()))),
                helper(1, Some(info(true, mac))),
            ],
            linux(),
        );
        // Sandbox first, then the same system, then the others.
        assert_eq!(
            [s.acquire(BOTH), s.acquire(BOTH), s.acquire(BOTH)],
            [Slot::Remote(0, Mode::Exec), Slot::Remote(1, Mode::Compile), Slot::Remote(2, Mode::Compile)]
        );
    }

    #[test]
    fn same_system_wins_over_more_free_slots() {
        let windows = Platform { os: "windows".into(), arch: "x86_64".into() };
        let s = Scheduler::new(
            0,
            vec![
                helper(8, Some(info(false, windows))),
                helper(1, Some(info(false, linux()))),
                helper(2, Some(info(false, linux()))),
            ],
            linux(),
        );
        // Linux helpers by free slots, Windows only once they are full.
        assert_eq!(s.acquire(COMPILE_ONLY), Slot::Remote(2, Mode::Compile));
        let mut next = [s.acquire(COMPILE_ONLY), s.acquire(COMPILE_ONLY)];
        next.sort_by_key(|slot| matches!(slot, Slot::Remote(2, _)));
        assert_eq!(next, [Slot::Remote(1, Mode::Compile), Slot::Remote(2, Mode::Compile)]);
        assert_eq!(s.acquire(COMPILE_ONLY), Slot::Remote(0, Mode::Compile));
        // A Linux slot is free again: back to it.
        s.release(Slot::Remote(1, Mode::Compile));
        assert_eq!(s.acquire(COMPILE_ONLY), Slot::Remote(1, Mode::Compile));
    }

    #[test]
    fn exec_only_jobs_skip_incapable_helpers() {
        let s = Scheduler::new(0, vec![helper(4, Some(info(false, linux())))], linux());
        // No helper can run it and no local slots: run locally, don't wait.
        assert_eq!(s.acquire(EXEC_ONLY), Slot::Unmetered);
        assert_eq!(s.acquire(COMPILE_ONLY), Slot::Remote(0, Mode::Compile));
    }

    #[test]
    fn unprobed_or_down_helpers_are_not_used() {
        let s = Scheduler::new(0, vec![helper(4, None)], linux());
        assert_eq!(s.acquire(BOTH), Slot::Unmetered);
        s.set_info(0, info(true, linux()));
        assert_eq!(s.acquire(BOTH), Slot::Remote(0, Mode::Exec));
        s.mark_down(0);
        assert!(s.needs_probe(0));
        assert_eq!(s.acquire(BOTH), Slot::Unmetered);
    }

    #[test]
    fn waits_for_a_free_slot() {
        let s = std::sync::Arc::new(Scheduler::new(0, vec![helper(1, Some(info(true, linux())))], linux()));
        let first = s.acquire(BOTH);
        let s2 = std::sync::Arc::clone(&s);
        let t = std::thread::spawn(move || s2.acquire(BOTH));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!t.is_finished(), "second job must wait");
        s.release(first);
        assert_eq!(t.join().unwrap(), Slot::Remote(0, Mode::Exec));
    }

    fn entry(addr: &str, slots: u32) -> HelperEntry {
        HelperEntry { name: addr.into(), addr: addr.into(), slots, info: info(true, linux()) }
    }

    #[test]
    fn coordinator_adds_resizes_and_retires_helpers() {
        let s = Scheduler::new(0, vec![], linux());
        let log = s.sync_coordinator(&[entry("a:1", 1)], None);
        assert_eq!(log.len(), 1);
        assert_eq!(s.acquire(BOTH), Slot::Remote(0, Mode::Exec));
        // Grows while a job runs.
        s.sync_coordinator(&[entry("a:1", 2)], None);
        assert_eq!(s.acquire(BOTH), Slot::Remote(0, Mode::Exec));
        // Shrinks below what runs: no new jobs until enough finish.
        s.sync_coordinator(&[entry("a:1", 1)], None);
        s.release(Slot::Remote(0, Mode::Exec));
        let s = std::sync::Arc::new(s);
        let s2 = std::sync::Arc::clone(&s);
        let t = std::thread::spawn(move || s2.acquire(BOTH));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!t.is_finished());
        s.release(Slot::Remote(0, Mode::Exec));
        assert_eq!(t.join().unwrap(), Slot::Remote(0, Mode::Exec));
        // Gone from the list: retired, and jobs run locally instead of waiting.
        s.sync_coordinator(&[], None);
        assert_eq!(s.acquire(BOTH), Slot::Unmetered);
        assert!(!s.needs_probe(0), "coordinator helpers are never probed");
    }

    #[test]
    fn trouble_names_dropped_and_down_helpers() {
        let s = Scheduler::new(0, vec![helper(1, Some(info(true, linux())))], linux());
        s.sync_coordinator(&[entry("c:1", 1)], None);
        assert_eq!(s.trouble(0), None);
        assert_eq!(s.trouble(1), None);
        s.mark_down(0);
        assert_eq!(s.trouble(0), Some("marked down"));
        s.sync_coordinator(&[], None);
        assert_eq!(s.trouble(1), Some("no longer offered by the coordinator"));
    }

    #[test]
    fn max_remote_limits_jobs_across_helpers() {
        let s = std::sync::Arc::new(Scheduler::new(0, vec![], linux()));
        s.sync_coordinator(&[entry("a:1", 4), entry("b:1", 4)], Some(1));
        let first = s.acquire(BOTH);
        let s2 = std::sync::Arc::clone(&s);
        let t = std::thread::spawn(move || s2.acquire(BOTH));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!t.is_finished(), "limit reached");
        s.release(first);
        assert!(matches!(t.join().unwrap(), Slot::Remote(_, _)));
    }

    #[test]
    fn msvc_jobs_need_a_toolchain() {
        use corefarm_proto::msvc::Toolchain;
        let mut with_clang_cl = info(false, linux());
        with_clang_cl.toolchains =
            vec![Toolchain { kind: ToolchainKind::ClangCl, version: "17.0.6".into(), target: String::new() }];
        let s = Scheduler::new(0, vec![helper(1, Some(info(true, linux()))), helper(1, Some(with_clang_cl))], linux());
        let need = ToolchainNeed {
            target: "x86_64-pc-windows-msvc19.38.33135".into(),
            cl_version: Some("19.38.33135".into()),
            clang_cl: true,
        };
        assert_eq!(s.acquire_with(COMPILE_ONLY, Some(&Need::Msvc(need.clone()))), Slot::Remote(1, Mode::Compile));
        assert_eq!(s.helper_toolchain(1, &need), Some(ToolchainKind::ClangCl));
        assert_eq!(s.helper_toolchain(0, &need), None);
        // No helper has a matching cl.exe: run locally instead of waiting.
        let strict = ToolchainNeed { clang_cl: false, ..need };
        let strict = Need::Msvc(strict);
        assert_eq!(s.acquire_with(COMPILE_ONLY, Some(&strict)), Slot::Unmetered, "nobody has cl.exe");
        let why = s.missing_toolchain(COMPILE_ONLY, Some(&strict));
        assert_eq!(why.as_deref(), Some("no helper has cl.exe 19.38.33135 for x86_64-pc-windows-msvc19.38.33135"));
    }

    fn arm_gcc(banner: &str) -> GccToolchain {
        GccToolchain {
            target: "arm-none-eabi".into(),
            version: "12.2.0".into(),
            banner: banner.into(),
            fingerprint: "f".into(),
            cxx: true,
            drivers: vec!["arm-none-eabi-gcc".into()],
        }
    }

    #[test]
    fn gcc_compile_jobs_need_a_matching_toolchain() {
        let mut sdk10 = info(false, linux());
        sdk10.gcc_toolchains = vec![arm_gcc("(SDK 1.0) 12.2.0")];
        let s = Scheduler::new(0, vec![helper(1, Some(info(false, linux()))), helper(1, Some(sdk10))], linux());
        let need = |banner: &str| {
            Need::Gcc(GccNeed { fingerprint: None, ..GccNeed::new("arm-none-eabi-gcc", &arm_gcc(banner), false) })
        };
        let v10 = need("(SDK 1.0) 12.2.0");
        assert_eq!(s.missing_toolchain(COMPILE_ONLY, Some(&v10)), None);
        assert_eq!(s.acquire_with(COMPILE_ONLY, Some(&v10)), Slot::Remote(1, Mode::Compile));
        let v11 = need("(SDK 1.1) 12.2.0");
        assert_eq!(s.acquire_with(COMPILE_ONLY, Some(&v11)), Slot::Unmetered, "nobody has SDK 1.1");
        let why = s.missing_toolchain(COMPILE_ONLY, Some(&v11));
        assert_eq!(why.as_deref(), Some("no helper has arm-none-eabi-gcc 12.2.0 for arm-none-eabi"));
        assert_eq!(s.missing_toolchain(COMPILE_ONLY, None), None);
    }

    #[test]
    fn gcc_jobs_need_no_toolchain_in_exec_mode() {
        let s = Scheduler::new(0, vec![helper(1, Some(info(true, linux())))], linux());
        let need = Need::Gcc(GccNeed::new("gcc", &arm_gcc("x"), false));
        assert_eq!(s.acquire_with(BOTH, Some(&need)), Slot::Remote(0, Mode::Exec));
        assert_eq!(s.missing_toolchain(BOTH, Some(&need)), None);
        // No helper at all: nothing to blame on toolchains.
        let empty = Scheduler::new(0, vec![], linux());
        assert_eq!(empty.missing_toolchain(COMPILE_ONLY, Some(&need)), None);
    }

    #[test]
    fn demand_counts_waiting_and_unmetered_jobs() {
        let s = std::sync::Arc::new(Scheduler::new(0, vec![helper(1, Some(info(true, linux())))], linux()));
        let first = s.acquire(BOTH);
        assert_eq!(s.demand(), Demand { remote: 1, waiting: 0 });
        let s2 = std::sync::Arc::clone(&s);
        let t = std::thread::spawn(move || s2.acquire(BOTH));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(s.demand(), Demand { remote: 1, waiting: 1 });
        s.release(first);
        let second = t.join().unwrap();
        assert_eq!(s.demand(), Demand { remote: 1, waiting: 0 });
        s.release(second);
        // No helper at all: runs unmetered, still demand for a helper.
        let s3 = Scheduler::new(0, vec![], linux());
        let u3 = s3.acquire(BOTH);
        assert_eq!(s3.demand(), Demand { remote: 0, waiting: 1 });
        s3.release(u3);
        assert_eq!(s3.demand().total(), 0);
    }

    #[test]
    fn lanes_reuse_the_lowest_free_index() {
        let l = Lanes::default();
        assert_eq!((l.take(""), l.take(""), l.take("h:1")), (0, 1, 0));
        l.give("", 0);
        assert_eq!(l.take(""), 0);
        {
            let g = LaneGuard::new(&l, "");
            assert_eq!(g.lane, 2);
        }
        assert_eq!(l.take(""), 2);
    }

    #[test]
    fn static_helpers_win_over_coordinator_entries() {
        let s = Scheduler::new(0, vec![helper(1, Some(info(true, linux())))], linux());
        s.sync_coordinator(&[entry("h:1", 8)], None);
        assert_eq!(s.helper_count(), 1);
        assert!(s.is_static(0));
        s.sync_coordinator(&[], None);
        assert_eq!(s.acquire(BOTH), Slot::Remote(0, Mode::Exec));
    }
}
