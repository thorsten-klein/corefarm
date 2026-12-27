//! The optional configuration file, shared by all corefarm programs.
//!
//! Looked up in this order, first existing file wins:
//! 1. `$COREFARM_CONFIG`
//! 2. `$XDG_CONFIG_HOME/corefarm/config.toml`, `~/.config/corefarm/config.toml`
//!    (Windows: `%APPDATA%\corefarm\config.toml`)
//! 3. `/etc/corefarm/config.toml` (Unix)
//!
//! Every setting is optional, and command line options override it:
//!
//! ```toml
//! [daemon]
//! local_slots = 8
//! helpers = ["buildbox1:7700=16", "buildbox2:7700"]
//! coordinator = ["coord:7690", "coord2:7690"]   # or one string
//! pool = "default"
//! priority = 1
//! exports = ["/home/me/sdk"]
//! tls = "/home/me/.config/corefarm/tls"
//! timeout = 300
//! allow_network = false
//! remote_tools = ["glslc", "protoc"]
//! speculate = true
//! straggler_secs = 30
//! stall_timeout = 10
//! retry_failed_locally = true
//! toolchain_match = "version"    # or "exact"
//!
//! [helper]
//! listen = "0.0.0.0:7700"
//! slots = 16
//! coordinator = "coord:7690"
//! schedule = ["18:00-08:00"]
//! max_load = 0.8
//! allow_network = false
//! pool = "default"
//! toolchains = ["/opt/sdk-1.0/bin/arm-none-eabi-gcc"]
//! toolchain_dirs = ["/opt", "~/sdks"]
//!
//! [cache]
//! enabled = true
//! size_mb = 5120
//! remote = "https://cache.example.com:7710"
//! remote_token = "..."
//! remote_read_only = true
//!
//! [coordinator]
//! listen = "0.0.0.0:7690"
//! ui = "127.0.0.1:7680"
//! users = "/etc/corefarm/users.toml"
//! scale_up = "/usr/local/bin/add-helpers"
//! ```

use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Deserialize, Debug, Default, Clone, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub daemon: DaemonConfig,
    pub helper: HelperConfig,
    pub cache: CacheConfig,
    pub coordinator: CoordinatorConfig,
}

#[derive(Deserialize, Debug, Default, Clone, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DaemonConfig {
    pub socket: Option<String>,
    pub local_slots: Option<usize>,
    /// `host:port[=slots]`
    pub helpers: Vec<String>,
    /// One coordinator or several, tried in order.
    #[serde(deserialize_with = "one_or_many")]
    pub coordinator: Vec<String>,
    /// Helper pool to use (default: `default`).
    pub pool: Option<String>,
    /// Weight of this initiator in the coordinator's fair share (default: 1).
    pub priority: Option<u32>,
    pub exports: Vec<PathBuf>,
    pub tls: Option<PathBuf>,
    pub timeout: Option<u64>,
    /// Ask helpers to give this initiator's exec jobs network access.
    /// Granted only by helpers whose own `allow_network` is on.
    pub allow_network: Option<bool>,
    /// Programs besides compilers (by file name) that `corefarm run`
    /// intercepts and may send to helpers in exec mode. Everything else runs
    /// locally.
    pub remote_tools: Vec<String>,
    /// Start a late remote job locally as well and keep the first result
    /// (default: on).
    pub speculate: Option<bool>,
    /// A remote job is late after `max(straggler_secs, 4 x median)` of
    /// comparable recent jobs (default: 30).
    pub straggler_secs: Option<u64>,
    /// Seconds without a heartbeat after which a helper counts as stopped
    /// (default: 10).
    pub stall_timeout: Option<u64>,
    /// Run a job that failed remotely once more locally, and report the
    /// local result (default: on).
    pub retry_failed_locally: Option<bool>,
    /// How GCC toolchains of initiator and helper must agree for compile
    /// mode: `"version"` (default: target, version and `--version` banner)
    /// or `"exact"` (also the same binaries).
    pub toolchain_match: Option<String>,
}

#[derive(Deserialize, Debug, Default, Clone, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct HelperConfig {
    pub listen: Option<String>,
    pub slots: Option<usize>,
    pub workdir: Option<PathBuf>,
    pub cache_size_mb: Option<u64>,
    pub tls: Option<PathBuf>,
    pub timeout: Option<u64>,
    pub no_sandbox: Option<bool>,
    /// One coordinator or several, tried in order.
    #[serde(deserialize_with = "one_or_many")]
    pub coordinator: Vec<String>,
    /// Pool this helper belongs to (default: `default`).
    pub pool: Option<String>,
    /// Name shown in the coordinator (default: host name).
    pub name: Option<String>,
    /// Address initiators should use to reach this helper, when it differs
    /// from what the coordinator sees (NAT, several interfaces).
    pub advertise: Option<String>,
    /// Daily time windows (`"HH:MM-HH:MM"`, local time) in which the helper
    /// accepts jobs. Empty: always.
    pub schedule: Vec<String>,
    /// Stop taking jobs while the machine's load per CPU, not counting the
    /// helper's own jobs, is above this value (e.g. 0.8).
    pub max_load: Option<f64>,
    /// Let exec jobs whose initiator asks for it use the network. Off: every
    /// job runs in its own network namespace with only loopback.
    pub allow_network: Option<bool>,
    /// `clang-cl` for MSVC compile jobs: a path, or `"none"`. Default: search `PATH`.
    pub clang_cl: Option<String>,
    /// `cl.exe` for MSVC compile jobs: a path, or `"none"`. Default: search
    /// `PATH` (Windows only).
    pub cl: Option<String>,
    /// GCC drivers for compile jobs besides the ones found on `PATH`, e.g.
    /// `"/opt/sdk-1.0/bin/arm-none-eabi-gcc"`. `~` is the home directory.
    pub toolchains: Vec<String>,
    /// Directories with SDKs, searched for `bin/*-gcc` up to two levels
    /// deep (`DIR/*/bin`, `DIR/*/*/bin`).
    pub toolchain_dirs: Vec<String>,
}

#[derive(Deserialize, Debug, Default, Clone, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
    pub enabled: Option<bool>,
    pub dir: Option<PathBuf>,
    pub size_mb: Option<u64>,
    /// Shared cache server, `http://host:port` or `https://host:port`.
    pub remote: Option<String>,
    /// Bearer token sent to the shared cache.
    pub remote_token: Option<String>,
    /// Only download from the shared cache, never upload.
    pub remote_read_only: Option<bool>,
    /// CA certificate that signed the cache server's certificate (`https`).
    /// Default: `ca.pem` in the `[daemon] tls` directory.
    pub remote_ca: Option<PathBuf>,
}

#[derive(Deserialize, Debug, Default, Clone, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct CoordinatorConfig {
    pub listen: Option<String>,
    pub ui: Option<String>,
    pub tls: Option<PathBuf>,
    pub state: Option<PathBuf>,
    /// Users and API tokens for the web UI; no file means no login.
    pub users: Option<PathBuf>,
    /// Jobs kept in the build history (memory and disk).
    pub history_jobs: Option<usize>,
    /// Command run when demand exceeds the offered slots.
    pub scale_up: Option<String>,
    /// Command run for a helper that has been idle.
    pub scale_down: Option<String>,
    /// How long demand must exceed the offered slots before `scale_up` runs.
    pub scale_up_after_secs: Option<u64>,
    /// How long a helper must be idle before `scale_down` runs for it.
    pub scale_down_idle_mins: Option<u64>,
    /// Least time between the starts of two scale commands.
    pub scale_interval_secs: Option<u64>,
}

/// Accepts `"a"` as well as `["a", "b"]`.
fn one_or_many<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(s) => vec![s],
        OneOrMany::Many(v) => v,
    })
}

impl Config {
    /// Candidate files, in lookup order.
    pub fn candidates() -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Some(p) = std::env::var_os("COREFARM_CONFIG").filter(|p| !p.is_empty()) {
            // An explicit file is the only candidate.
            return vec![PathBuf::from(p)];
        }
        let user = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from));
        if let Some(d) = user {
            out.push(d.join("corefarm").join("config.toml"));
        }
        if cfg!(unix) {
            out.push(PathBuf::from("/etc/corefarm/config.toml"));
        }
        out
    }

    /// The config file in use, if any.
    pub fn path() -> Option<PathBuf> {
        Self::candidates().into_iter().find(|p| p.is_file())
    }

    /// Loads the config file, failing on unreadable or invalid files. Used by
    /// the daemons, which should refuse to start with a broken config.
    pub fn load_strict() -> anyhow::Result<Config> {
        match Self::path() {
            Some(p) => Self::from_file(&p),
            None => {
                if let Some(p) = std::env::var_os("COREFARM_CONFIG").filter(|p| !p.is_empty()) {
                    anyhow::bail!("COREFARM_CONFIG={} does not exist", Path::new(&p).display());
                }
                Ok(Config::default())
            }
        }
    }

    /// Loads the config file, ignoring problems. Used by the wrapper, which
    /// must never break a build.
    pub fn load() -> Config {
        Self::load_strict().unwrap_or_default()
    }

    pub fn from_file(path: &Path) -> anyhow::Result<Config> {
        let text = std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("read {}: {e}", path.display()))?;
        Self::parse(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> anyhow::Result<Config> {
        Ok(toml::from_str(text)?)
    }
}

/// Splits `host:port[=slots]`.
pub fn parse_helper(spec: &str, default_slots: usize) -> anyhow::Result<(String, usize)> {
    match spec.split_once('=') {
        Some((addr, n)) => Ok((addr.to_owned(), n.parse().map_err(|_| anyhow::anyhow!("bad slot count in {spec}"))?)),
        None => Ok((spec.to_owned(), default_slots)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_example() {
        let c = Config::parse(
            r#"
            [daemon]
            local_slots = 8
            helpers = ["a:7700=16", "b:7700"]
            exports = ["/sdk"]
            remote_tools = ["glslc"]
            [helper]
            slots = 4
            schedule = ["18:00-08:00"]
            max_load = 0.8
            allow_network = true
            toolchains = ["~/sdk/bin/arm-none-eabi-gcc"]
            toolchain_dirs = ["/opt"]
            [cache]
            enabled = true
            size_mb = 100
            remote = "http://cache:7710"
            remote_read_only = true
            [coordinator]
            ui = "127.0.0.1:7680"
            "#,
        )
        .unwrap();
        assert_eq!(c.daemon.local_slots, Some(8));
        assert_eq!(c.daemon.helpers, ["a:7700=16", "b:7700"]);
        assert_eq!(c.helper.schedule, ["18:00-08:00"]);
        assert_eq!(c.helper.max_load, Some(0.8));
        assert_eq!(c.helper.allow_network, Some(true));
        assert_eq!(c.helper.toolchains, ["~/sdk/bin/arm-none-eabi-gcc"]);
        assert_eq!(c.helper.toolchain_dirs, ["/opt"]);
        assert_eq!(c.daemon.allow_network, None);
        assert_eq!(c.cache.enabled, Some(true));
        assert_eq!(c.daemon.remote_tools, ["glslc"]);
        assert_eq!(c.cache.remote.as_deref(), Some("http://cache:7710"));
        assert_eq!(c.cache.remote_read_only, Some(true));
        assert_eq!(c.coordinator.ui.as_deref(), Some("127.0.0.1:7680"));
    }

    #[test]
    fn coordinator_lists() {
        let c = Config::parse("[daemon]\ncoordinator = \"a:1\"\n[helper]\ncoordinator = [\"a:1\", \"b:1\"]\n").unwrap();
        assert_eq!(c.daemon.coordinator, ["a:1"]);
        assert_eq!(c.helper.coordinator, ["a:1", "b:1"]);
        assert!(Config::parse("").unwrap().daemon.coordinator.is_empty());
    }

    #[test]
    fn empty_and_unknown() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
        // Typos are errors, not silently ignored settings.
        assert!(Config::parse("[daemon]\nlocal_slot = 3\n").is_err());
        assert!(Config::parse("[deamon]\n").is_err());
    }

    #[test]
    fn robustness_options() {
        let c = Config::parse(
            "[daemon]\nspeculate = false\nstraggler_secs = 5\nstall_timeout = 3\nretry_failed_locally = false\n",
        )
        .unwrap();
        assert_eq!(c.daemon.speculate, Some(false));
        assert_eq!(c.daemon.straggler_secs, Some(5));
        assert_eq!(c.daemon.stall_timeout, Some(3));
        assert_eq!(c.daemon.retry_failed_locally, Some(false));
    }

    #[test]
    fn helper_specs() {
        assert_eq!(parse_helper("a:1=3", 4).unwrap(), ("a:1".into(), 3));
        assert_eq!(parse_helper("a:1", 4).unwrap(), ("a:1".into(), 4));
        assert!(parse_helper("a:1=x", 4).is_err());
    }
}
