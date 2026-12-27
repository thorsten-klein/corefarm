//! Slot scheduling: local slots first, then the helper with the most free
//! slots that can run the job in some mode.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use corefarm_proto::{HelperInfo, Mode, Modes, Platform};

pub const HELPER_DOWN_FOR: Duration = Duration::from_secs(30);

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
    pub free: usize,
    pub down_until: Option<Instant>,
    /// Capabilities from the last successful `Hello`; `None` until then.
    pub info: Option<HelperInfo>,
}

impl Helper {
    pub fn new(addr: String, slots: usize) -> Self {
        Helper { addr, free: slots, down_until: None, info: None }
    }

    fn is_up(&self, now: Instant) -> bool {
        self.info.is_some() && self.down_until.is_none_or(|t| t <= now)
    }

    /// The mode this helper would run a job in, if any.
    pub fn mode_for(&self, modes: Modes, local: &Platform, now: Instant) -> Option<Mode> {
        if !self.is_up(now) {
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
            state: Mutex::new(State { local_free: local_slots, helpers }),
            cv: Condvar::new(),
        }
    }

    pub fn acquire(&self, modes: Modes) -> Slot {
        let mut st = self.state.lock().unwrap();
        loop {
            let now = Instant::now();
            if st.local_free > 0 {
                st.local_free -= 1;
                return Slot::Local;
            }
            let best = st
                .helpers
                .iter()
                .enumerate()
                .filter(|(_, h)| h.free > 0)
                .filter_map(|(i, h)| h.mode_for(modes, &self.platform, now).map(|m| (i, m, h.free)))
                .max_by_key(|&(_, _, free)| free);
            if let Some((i, mode, _)) = best {
                st.helpers[i].free -= 1;
                return Slot::Remote(i, mode);
            }
            let any_capable = st.helpers.iter().any(|h| h.mode_for(modes, &self.platform, now).is_some());
            if self.local_total == 0 && !any_capable {
                return Slot::Unmetered;
            }
            // Timeout so that helpers coming back from "down" are noticed.
            st = self.cv.wait_timeout(st, Duration::from_millis(500)).unwrap().0;
        }
    }

    pub fn release(&self, slot: Slot) {
        let mut st = self.state.lock().unwrap();
        match slot {
            Slot::Local => st.local_free += 1,
            Slot::Remote(i, _) => st.helpers[i].free += 1,
            Slot::Unmetered => return,
        }
        drop(st);
        self.cv.notify_all();
    }

    pub fn mark_down(&self, i: usize) {
        self.state.lock().unwrap().helpers[i].down_until = Some(Instant::now() + HELPER_DOWN_FOR);
    }

    pub fn set_info(&self, i: usize, info: HelperInfo) {
        let mut st = self.state.lock().unwrap();
        st.helpers[i].info = Some(info);
        st.helpers[i].down_until = None;
        drop(st);
        self.cv.notify_all();
    }

    pub fn helper_addr(&self, i: usize) -> String {
        self.state.lock().unwrap().helpers[i].addr.clone()
    }

    pub fn helper_count(&self) -> usize {
        self.state.lock().unwrap().helpers.len()
    }

    /// Helpers due for a `Hello`: never probed or currently down.
    pub fn needs_probe(&self, i: usize) -> bool {
        let st = self.state.lock().unwrap();
        let h = &st.helpers[i];
        h.info.is_none() || h.down_until.is_some_and(|t| t > Instant::now())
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

    fn linux() -> Platform {
        Platform { os: "linux".into(), arch: "x86_64".into() }
    }

    fn info(sandbox: bool, platform: Platform) -> HelperInfo {
        HelperInfo { version: 2, platform, sandbox, slots: 2 }
    }

    fn helper(slots: usize, i: Option<HelperInfo>) -> Helper {
        let mut h = Helper::new("h:1".into(), slots);
        h.info = i;
        h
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
        // Most free slots first; ties go to the last one with equal free count
        // (max_by_key), so drain and check each assignment's mode.
        let mut got = vec![s.acquire(BOTH), s.acquire(BOTH), s.acquire(BOTH)];
        got.sort_by_key(|slot| match slot {
            Slot::Remote(i, _) => *i,
            _ => 99,
        });
        assert_eq!(
            got,
            vec![Slot::Remote(0, Mode::Exec), Slot::Remote(1, Mode::Compile), Slot::Remote(2, Mode::Compile)]
        );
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
}
