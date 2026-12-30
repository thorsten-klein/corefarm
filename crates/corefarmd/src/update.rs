//! Updates of `corefarmd` through the coordinator: when an admin asks for it, or
//! on its own with `[daemon] auto_update = true`. See `corefarm_proto::updater`.

use std::sync::Arc;

use corefarm_proto::updater::{self, Agent, Drain, Policy};

use crate::Daemon;

/// The daemon can't refuse jobs (stubs would just run them locally), so an
/// update waits until no job holds or waits for a slot.
struct Idle(Arc<Daemon>);

impl Drain for Idle {
    fn drain(&self, reason: Option<String>) {
        if let Some(why) = reason {
            eprintln!("[corefarmd] {why} once no job is running");
        }
    }

    fn busy(&self) -> usize {
        self.0.sched.busy()
    }
}

pub fn spawn(daemon: &Arc<Daemon>, coordinators: Vec<String>, policy: Policy) {
    let agent = Agent {
        program: corefarm_proto::update::DAEMON,
        name: crate::initiator_name(),
        coordinators,
        tls: daemon.tls.clone(),
        policy,
        staging: updater::default_staging_dir(),
        max_wait: None,
    };
    updater::spawn(agent, Arc::new(Idle(Arc::clone(daemon))));
}
