//! Messages for `corefarm doctor` and build labels.
//!
//! - [`BuildTag`]: what `corefarm run` tells the farm about the build it
//!   started (project, directory, command). Wrappers pass it to `corefarmd`,
//!   which reports it to the coordinator with each job, so builds can be told
//!   apart in the web UI.
//! - [`DaemonStatus`]: `corefarmd`'s answer to [`crate::StubMsg::Status`]:
//!   its helpers and their state, the coordinator link and which of a list of
//!   paths sandboxed jobs could not read.

use serde::{Deserialize, Serialize};

use crate::HelperInfo;

/// Environment variable `corefarm run` sets for the wrappers of its build.
pub const BUILD_ENV: &str = "COREFARM_BUILD";

/// Longest command kept in a build tag.
const MAX_COMMAND: usize = 300;

/// The build a job belongs to.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildTag {
    /// Unique per `corefarm run`; jobs with the same id form one build.
    pub id: String,
    /// Name of the project directory (the nearest ancestor with `.git`, else
    /// the working directory).
    pub project: String,
    /// Working directory of the build command.
    pub cwd: String,
    /// The build command, shortened.
    pub command: String,
}

impl BuildTag {
    /// A new tag for a build started in `cwd` with `command`.
    pub fn new(cwd: &std::path::Path, command: &[String]) -> BuildTag {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let project = project_dir(cwd);
        BuildTag {
            id: format!("{:x}-{:x}", std::process::id(), nanos),
            project: project.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            cwd: cwd.display().to_string(),
            command: shorten(&command.join(" "), MAX_COMMAND),
        }
    }

    /// Encoded for [`BUILD_ENV`]: the fields separated by tabs.
    pub fn to_env(&self) -> String {
        [&self.id, &self.project, &self.cwd, &self.command].map(|s| clean(s)).join("\t")
    }

    pub fn from_env_value(v: &str) -> Option<BuildTag> {
        let mut it = v.splitn(4, '\t');
        let tag = BuildTag {
            id: it.next()?.to_owned(),
            project: it.next()?.to_owned(),
            cwd: it.next()?.to_owned(),
            command: it.next()?.to_owned(),
        };
        (!tag.id.is_empty()).then_some(tag)
    }

    /// The tag of the build this process belongs to, if any.
    pub fn from_env() -> Option<BuildTag> {
        Self::from_env_value(&std::env::var(BUILD_ENV).ok()?)
    }

    /// One line for logs and the UI: `project: command`.
    pub fn label(&self) -> String {
        if self.project.is_empty() { self.command.clone() } else { format!("{}: {}", self.project, self.command) }
    }
}

/// The nearest ancestor of `cwd` holding `.git`, else `cwd` itself.
fn project_dir(cwd: &std::path::Path) -> std::path::PathBuf {
    cwd.ancestors().find(|d| d.join(".git").exists()).unwrap_or(cwd).to_path_buf()
}

fn clean(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

/// One helper as `corefarmd` sees it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct HelperState {
    pub addr: String,
    pub slots: u32,
    pub running: u32,
    /// Capabilities from its last answer; `None` while it never answered.
    pub info: Option<HelperInfo>,
    /// Skipped for now after a failure or a pause.
    pub down: bool,
    /// Listed by a coordinator rather than configured here.
    pub from_coordinator: bool,
    /// No longer offered by the coordinator.
    pub retired: bool,
    /// The last problem with it (unreachable, protocol mismatch, paused).
    pub error: Option<String>,
}

/// `corefarmd`'s answer to [`crate::StubMsg::Status`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct DaemonStatus {
    /// `corefarmd` version.
    pub version: String,
    pub pid: u32,
    /// Config file it loaded, if any.
    pub config: Option<String>,
    pub endpoint: String,
    pub local_slots: u32,
    pub helpers: Vec<HelperState>,
    pub coordinators: Vec<String>,
    /// The coordinator it is connected to right now.
    pub coordinator: Option<String>,
    /// Why it isn't connected to any, when it isn't.
    pub coordinator_error: Option<String>,
    pub tls: bool,
    /// `--export` directories.
    pub exports: Vec<String>,
    /// Directories every sandboxed job may read.
    pub system_roots: Vec<String>,
    /// Project root of the `cwd` in the request (exported for its jobs).
    pub project: String,
    /// Paths of the request that sandboxed jobs started in `cwd` could not read.
    pub unexported: Vec<String>,
    /// The coordinator offers the helper on this machine, which isn't used.
    pub own_helper: bool,
    /// The coordinator gives no helpers to this initiator: it is switched off there.
    pub switched_off: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_roundtrip() {
        let t = BuildTag::new(std::path::Path::new("/w/app"), &["make".into(), "-j8".into(), "a\tb".into()]);
        assert_eq!(t.cwd, "/w/app");
        assert_eq!(t.command, "make -j8 a\tb");
        let back = BuildTag::from_env_value(&t.to_env()).unwrap();
        assert_eq!(back.id, t.id);
        assert_eq!(back.command, "make -j8 a b");
        assert!(BuildTag::from_env_value("").is_none());
        assert!(BuildTag::from_env_value("x\ty").is_none());
    }

    #[test]
    fn label_and_shortening() {
        let t = BuildTag { project: "app".into(), command: "make".into(), ..BuildTag::default() };
        assert_eq!(t.label(), "app: make");
        assert_eq!(shorten("abcdef", 5), "ab...");
        assert_eq!(shorten("abc", 5), "abc");
    }
}
