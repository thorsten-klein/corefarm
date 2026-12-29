//! `corefarmd`'s side of `corefarm doctor`: what it knows about its helpers,
//! the coordinator link and its exports.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use corefarm_proto::status::DaemonStatus;

use crate::exports::{Access, Exports, SYSTEM_ROOTS, normalize};
use crate::sched::Scheduler;

/// Problems worth showing in `corefarm doctor`, kept since they were last seen.
#[derive(Default)]
pub struct Notes {
    /// Last problem per helper address; cleared when it answers again.
    helpers: Mutex<HashMap<String, String>>,
    /// Connected coordinator, or the last connection error.
    coordinator: Mutex<(Option<String>, Option<String>)>,
    /// Whether the coordinator offers the helper on this machine.
    own_helper: AtomicBool,
    /// Whether this initiator is switched off in the coordinator.
    switched_off: AtomicBool,
}

impl Notes {
    pub fn helper_failed(&self, addr: &str, why: String) {
        self.helpers.lock().unwrap().insert(addr.to_owned(), why);
    }

    pub fn own_helper(&self, offered: bool) {
        self.own_helper.store(offered, Ordering::Relaxed);
    }

    pub fn switched_off(&self, off: bool) {
        self.switched_off.store(off, Ordering::Relaxed);
    }

    pub fn helper_ok(&self, addr: &str) {
        self.helpers.lock().unwrap().remove(addr);
    }

    pub fn coordinator_connected(&self, addr: &str) {
        *self.coordinator.lock().unwrap() = (Some(addr.to_owned()), None);
    }

    pub fn coordinator_failed(&self, why: String) {
        *self.coordinator.lock().unwrap() = (None, Some(why));
    }
}

/// Static facts about this daemon, set at startup.
pub struct Facts {
    pub config: Option<PathBuf>,
    pub endpoint: String,
    pub local_slots: usize,
    pub coordinators: Vec<String>,
    pub tls: bool,
    pub exports: Vec<PathBuf>,
}

/// The answer to `StubMsg::Status { cwd, paths }`; `project` is the project
/// root found for `cwd`.
pub fn status(
    facts: &Facts,
    sched: &Scheduler,
    notes: &Notes,
    project: Option<PathBuf>,
    paths: &[String],
) -> DaemonStatus {
    let errors = notes.helpers.lock().unwrap().clone();
    let mut helpers = sched.snapshot();
    for h in &mut helpers {
        h.error = errors.get(&h.addr).cloned();
    }
    let (coordinator, coordinator_error) = notes.coordinator.lock().unwrap().clone();
    DaemonStatus {
        version: corefarm_proto::VERSION.to_owned(),
        pid: std::process::id(),
        config: facts.config.as_ref().map(|p| p.display().to_string()),
        endpoint: facts.endpoint.clone(),
        local_slots: facts.local_slots as u32,
        helpers,
        coordinators: facts.coordinators.clone(),
        coordinator,
        coordinator_error,
        tls: facts.tls,
        exports: facts.exports.iter().map(|p| p.display().to_string()).collect(),
        system_roots: SYSTEM_ROOTS.iter().map(ToString::to_string).collect(),
        project: project.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
        unexported: project.map(|p| unexported(&facts.exports, &p, paths)).unwrap_or_default(),
        own_helper: notes.own_helper.load(Ordering::Relaxed),
        switched_off: notes.switched_off.load(Ordering::Relaxed),
    }
}

/// The paths a sandboxed job of `project` could not read. Paths that don't
/// exist are skipped: the sandbox treats them as missing too.
fn unexported(exports: &[PathBuf], project: &Path, paths: &[String]) -> Vec<String> {
    let roots = SYSTEM_ROOTS.iter().map(PathBuf::from).chain(exports.iter().cloned()).chain([project.to_path_buf()]);
    let ex = Exports::new(roots);
    paths
        .iter()
        .filter(|p| Path::new(p).exists())
        .filter(|p| normalize(p).is_none_or(|n| ex.classify(&n) != Access::Allowed))
        .cloned()
        .collect()
}

// Exports only matter to exec mode, which needs a Linux helper sandbox.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn finds_unexported_paths() {
        let dir = std::env::temp_dir().join(format!("cfd-status-{}", std::process::id()));
        let (proj, other) = (dir.join("proj"), dir.join("other"));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let paths: Vec<String> =
            [proj.join("a.h"), other.clone(), dir.join("missing")].iter().map(|p| p.display().to_string()).collect();
        std::fs::write(proj.join("a.h"), "").unwrap();
        assert_eq!(unexported(&[], &proj, &paths), [other.display().to_string()]);
        assert!(unexported(std::slice::from_ref(&other), &proj, &paths).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
