//! Autoscale hooks: run a user command when a pool needs more helper slots
//! than it has, and another when a helper has been idle for a while. The
//! commands do the actual work (start a cloud VM, scale a deployment, ...).
//!
//! At most one command runs at a time, and two starts are at least
//! `interval` apart, so a slow cloud API can't be flooded with requests.

use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::pools;

#[derive(Debug, Clone)]
pub struct ScaleConfig {
    pub up: Option<String>,
    pub down: Option<String>,
    /// Demand must exceed the offered slots this long before scaling up.
    pub up_after: Duration,
    /// A helper must be idle this long before scaling it down.
    pub idle_after: Duration,
    /// Least time between the starts of two commands.
    pub interval: Duration,
}

impl ScaleConfig {
    pub fn enabled(&self) -> bool {
        self.up.is_some() || self.down.is_some()
    }
}

/// Demand and offered slots of one pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolLoad {
    pub pool: String,
    pub demand: u32,
    pub offered: u32,
}

/// An online helper and since when it has run nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperIdle {
    pub name: String,
    pub addr: String,
    /// Its pools, with commas.
    pub pool: String,
    pub idle_since: Option<Instant>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Up { pool: String, wanted: u32, demand: u32, offered: u32 },
    Down { helper: String, addr: String, pool: String },
}

impl Action {
    /// The command's environment.
    pub fn env(&self) -> Vec<(&'static str, String)> {
        match self {
            Action::Up { pool, wanted, demand, offered } => vec![
                ("COREFARM_ACTION", "scale_up".into()),
                ("COREFARM_POOL", pool.clone()),
                ("COREFARM_WANTED_SLOTS", wanted.to_string()),
                ("COREFARM_DEMAND", demand.to_string()),
                ("COREFARM_OFFERED", offered.to_string()),
            ],
            Action::Down { helper, addr, pool } => vec![
                ("COREFARM_ACTION", "scale_down".into()),
                ("COREFARM_HELPER", helper.clone()),
                ("COREFARM_HELPER_ADDR", addr.clone()),
                ("COREFARM_POOL", pool.clone()),
            ],
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Action::Up { pool, wanted, demand, offered } => {
                format!("scale_up pool {pool}: {wanted} more slots wanted (demand {demand}, offered {offered})")
            }
            Action::Down { helper, pool, .. } => format!("scale_down helper {helper} (pool {pool}): idle"),
        }
    }
}

pub struct Autoscaler {
    pub cfg: ScaleConfig,
    over_since: HashMap<String, Instant>,
    last_start: Option<Instant>,
    /// Idle helpers already handed to `scale_down`, until they work again.
    scaled_down: HashSet<String>,
    running: Arc<AtomicBool>,
}

impl Autoscaler {
    pub fn new(cfg: ScaleConfig) -> Autoscaler {
        Autoscaler {
            cfg,
            over_since: HashMap::new(),
            last_start: None,
            scaled_down: HashSet::new(),
            running: Arc::new(AtomicBool::new(false)),
        }
    }

    /// What to run now, if anything. Call regularly; the caller runs the
    /// action with [`Autoscaler::spawn`].
    pub fn decide(&mut self, now: Instant, pools: &[PoolLoad], helpers: &[HelperIdle]) -> Option<Action> {
        self.track(now, pools, helpers);
        let busy = self.running.load(Ordering::SeqCst);
        if busy || self.last_start.is_some_and(|t| now.duration_since(t) < self.cfg.interval) {
            return None;
        }
        let action = self.scale_up(now, pools).or_else(|| self.scale_down(now, pools, helpers))?;
        self.last_start = Some(now);
        Some(action)
    }

    fn track(&mut self, now: Instant, pools: &[PoolLoad], helpers: &[HelperIdle]) {
        self.over_since.retain(|p, _| pools.iter().any(|l| &l.pool == p && l.demand > l.offered));
        for l in pools.iter().filter(|l| l.demand > l.offered) {
            self.over_since.entry(l.pool.clone()).or_insert(now);
        }
        self.scaled_down.retain(|h| helpers.iter().any(|x| &x.name == h && x.idle_since.is_some()));
    }

    fn scale_up(&mut self, now: Instant, pools: &[PoolLoad]) -> Option<Action> {
        self.cfg.up.as_ref()?;
        let l = pools.iter().find(|l| {
            self.over_since.get(&l.pool).is_some_and(|since| now.duration_since(*since) >= self.cfg.up_after)
        })?;
        // Demand must stay high for another full period before the next request.
        self.over_since.insert(l.pool.clone(), now);
        Some(Action::Up { pool: l.pool.clone(), wanted: l.demand - l.offered, demand: l.demand, offered: l.offered })
    }

    fn scale_down(&mut self, now: Instant, loads: &[PoolLoad], helpers: &[HelperIdle]) -> Option<Action> {
        self.cfg.down.as_ref()?;
        let starved = |pool: &str| loads.iter().any(|l| l.pool == pool && l.demand > l.offered);
        let h = helpers.iter().find(|h| {
            !self.scaled_down.contains(&h.name)
                && !pools::names(&h.pool).any(starved)
                && h.idle_since.is_some_and(|t| now.duration_since(t) >= self.cfg.idle_after)
        })?;
        self.scaled_down.insert(h.name.clone());
        Some(Action::Down { helper: h.name.clone(), addr: h.addr.clone(), pool: h.pool.clone() })
    }

    /// Runs the action's command in the background; `done` gets the outcome.
    pub fn spawn(&self, action: Action, done: impl FnOnce(&Action, String) + Send + 'static) {
        let cmd = match &action {
            Action::Up { .. } => self.cfg.up.clone(),
            Action::Down { .. } => self.cfg.down.clone(),
        };
        let Some(cmd) = cmd else { return };
        let running = Arc::clone(&self.running);
        running.store(true, Ordering::SeqCst);
        std::thread::spawn(move || {
            let result = run_command(&cmd, &action.env());
            running.store(false, Ordering::SeqCst);
            done(&action, result);
        });
    }
}

/// The shell that runs a scale command.
#[cfg(windows)]
fn shell(cmd: &str) -> Command {
    use std::os::windows::process::CommandExt;
    // cmd.exe doesn't understand the C runtime's \" escaping that `arg`
    // would add around quotes, so hand it the command line as written.
    let mut c = Command::new("cmd");
    c.arg("/C").raw_arg(cmd);
    c
}

/// The shell that runs a scale command.
#[cfg(not(windows))]
fn shell(cmd: &str) -> Command {
    let mut c = Command::new("sh");
    c.arg("-c").arg(cmd);
    c
}

fn run_command(cmd: &str, env: &[(&'static str, String)]) -> String {
    let mut c = shell(cmd);
    c.envs(env.iter().map(|(k, v)| (*k, v.as_str()))).stdin(std::process::Stdio::null());
    match c.output() {
        Ok(out) if out.status.success() => "ok".into(),
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr);
            format!("failed ({}): {}", out.status, err.trim().chars().take(300).collect::<String>())
        }
        Err(e) => format!("cannot run: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ScaleConfig {
        ScaleConfig {
            up: Some("up".into()),
            down: Some("down".into()),
            up_after: Duration::from_secs(30),
            idle_after: Duration::from_secs(600),
            interval: Duration::from_secs(120),
        }
    }

    fn load(demand: u32, offered: u32) -> Vec<PoolLoad> {
        vec![PoolLoad { pool: "default".into(), demand, offered }]
    }

    fn idle(since: Option<Instant>) -> Vec<HelperIdle> {
        vec![HelperIdle { name: "h".into(), addr: "h:1".into(), pool: "default".into(), idle_since: since }]
    }

    #[test]
    fn scales_up_after_sustained_demand() {
        let mut a = Autoscaler::new(cfg());
        let t0 = Instant::now();
        assert_eq!(a.decide(t0, &load(10, 4), &[]), None, "not yet sustained");
        assert_eq!(a.decide(t0 + Duration::from_secs(10), &load(3, 4), &[]), None, "demand dropped: reset");
        assert_eq!(a.decide(t0 + Duration::from_secs(20), &load(10, 4), &[]), None);
        let up = a.decide(t0 + Duration::from_secs(50), &load(10, 4), &[]).unwrap();
        assert_eq!(up, Action::Up { pool: "default".into(), wanted: 6, demand: 10, offered: 4 });
        assert!(up.env().contains(&("COREFARM_WANTED_SLOTS", "6".into())));
    }

    #[test]
    fn rate_limited_and_never_concurrent() {
        let mut a = Autoscaler::new(cfg());
        let t0 = Instant::now();
        a.decide(t0, &load(10, 0), &[]);
        assert!(a.decide(t0 + Duration::from_secs(30), &load(10, 0), &[]).is_some());
        // Still starved, but within the interval since the last start.
        assert_eq!(a.decide(t0 + Duration::from_secs(100), &load(10, 0), &[]), None);
        // A command still running blocks the next one even after the interval.
        a.running.store(true, Ordering::SeqCst);
        assert_eq!(a.decide(t0 + Duration::from_secs(500), &load(10, 0), &[]), None);
        a.running.store(false, Ordering::SeqCst);
        assert!(a.decide(t0 + Duration::from_secs(501), &load(10, 0), &[]).is_some());
    }

    #[test]
    fn scales_down_idle_helpers_once() {
        let mut a = Autoscaler::new(cfg());
        let t0 = Instant::now();
        let h = idle(Some(t0));
        assert_eq!(a.decide(t0 + Duration::from_secs(60), &load(0, 4), &h), None);
        let down = a.decide(t0 + Duration::from_secs(601), &load(0, 4), &h).unwrap();
        assert_eq!(down, Action::Down { helper: "h".into(), addr: "h:1".into(), pool: "default".into() });
        // Not again for the same idle period.
        assert_eq!(a.decide(t0 + Duration::from_secs(2000), &load(0, 4), &h), None);
        // It worked again, then idled again: eligible again.
        a.decide(t0 + Duration::from_secs(2001), &load(0, 4), &idle(None));
        let t1 = t0 + Duration::from_secs(2002);
        assert!(a.decide(t1 + Duration::from_secs(601), &load(0, 4), &idle(Some(t1))).is_some());
    }

    #[test]
    fn no_scale_down_while_the_pool_is_starved() {
        let mut c = cfg();
        c.up = None;
        let mut a = Autoscaler::new(c);
        let t0 = Instant::now();
        assert_eq!(a.decide(t0 + Duration::from_secs(700), &load(9, 4), &idle(Some(t0))), None);
    }

    #[test]
    fn runs_the_command_with_its_environment() {
        let out = std::env::temp_dir().join(format!("corefarm-scale-{}", std::process::id()));
        let mut c = cfg();
        c.up = Some(if cfg!(windows) {
            // Redirect first: "3> file" would redirect handle 3, not stdout.
            format!("> \"{}\" echo %COREFARM_POOL% %COREFARM_WANTED_SLOTS%", out.display())
        } else {
            format!("echo $COREFARM_POOL $COREFARM_WANTED_SLOTS > '{}'", out.display())
        });
        let a = Autoscaler::new(c);
        let (tx, rx) = std::sync::mpsc::channel();
        a.spawn(Action::Up { pool: "p".into(), wanted: 3, demand: 5, offered: 2 }, move |_, r| tx.send(r).unwrap());
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), "ok");
        assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "p 3");
        let _ = std::fs::remove_file(&out);
        assert!(run_command("exit 3", &[]).starts_with("failed"));
    }
}
