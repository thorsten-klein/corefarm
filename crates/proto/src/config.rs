//! The optional configuration file, shared by all corefarm programs.
//!
//! Looked up in this order, first existing file wins:
//! 1. `$COREFARM_CONFIG`
//! 2. `$XDG_CONFIG_HOME/corefarm/config.toml`, `~/.config/corefarm/config.toml`
//!    (Windows: `%APPDATA%\corefarm\config.toml`)
//! 3. `/etc/corefarm/config.toml` (Unix)
//!
//! `$COREFARM_CONFIGS` lists more files, separated like in `PATH`. They are
//! merged with that file, see [`merge`].
//!
//! Every setting is optional, and command line options override it. Path
//! settings may start with `~` and contain `$VAR` / `${VAR}`, which are
//! expanded from the environment of the program reading the file, so one
//! file can be shared by a team. In every setting, `$COREFARM_CONFIG_DIR` is the
//! directory of the file it is written in:
//!
//! ```toml
//! [daemon]
//! local_slots = 8
//! helpers = ["buildbox1:7700=16", "buildbox2:7700"]
//! coordinator = ["coord:7690", "coord2:7690"]   # or one string
//! pool = "default"
//! priority = 1
//! exports = ["~/sdk"]
//! tls = "~/.config/corefarm/tls"
//! auto_export_toolchain = true
//! project_markers = [".workspace-root"]
//! detect_workspace = true
//! timeout = 300
//! allow_network = false
//! remote_tools = ["glslc", "/usr/bin/protoc"]
//! exclude = ["$COREFARM_CONFIG_DIR/scripts/*"]
//! speculate = true
//! straggler_secs = 30
//! stall_timeout = 10
//! retry_failed_locally = true
//! toolchain_match = "version"    # or "exact"
//! autostart = true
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
//! base_dir = ["~/work", "~/sdk-1.0"]   # or one string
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
    /// Programs besides compilers (file names, or paths where `*` is any text)
    /// that `corefarm run` intercepts and may send to helpers in exec mode.
    /// Everything else runs locally.
    pub remote_tools: Vec<String>,
    /// Test commands that may run on helpers: the program (like in
    /// `remote_tools`) and its first arguments. Unlike other jobs, corefarm
    /// starts them only once, so a failed test stays failed.
    pub remote_tests: Vec<Vec<String>>,
    /// Programs corefarm leaves alone, also compilers. Same form as
    /// `remote_tools`, and stronger. What they start is still intercepted.
    pub exclude: Vec<String>,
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
    /// Export the installation directory of the compiler an exec job runs,
    /// plus its sysroot (default: true).
    pub auto_export_toolchain: Option<bool>,
    /// File or directory names that mark a project root (checked after
    /// `.corefarm-root`, nearest ancestor first).
    pub project_markers: Vec<String>,
    /// Treat a directory holding several git repositories as one project
    /// (default: true).
    pub detect_workspace: Option<bool>,
    /// Start `corefarmd` in the background when a build needs it and it
    /// isn't running (default: on).
    pub autostart: Option<bool>,
    /// Install newer builds offered by the coordinator (default: off).
    pub auto_update: Option<bool>,
    /// Only run this version when the coordinator has it (rollback).
    pub update_version: Option<String>,
}

#[derive(Deserialize, Debug, Default, Clone, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct HelperConfig {
    pub listen: Option<String>,
    pub slots: Option<usize>,
    pub workdir: Option<PathBuf>,
    pub cache_size_mb: Option<u64>,
    pub tls: Option<PathBuf>,
    /// Revocation list (default: `revoked.txt` in the `tls` directory).
    pub revoked: Option<PathBuf>,
    pub timeout: Option<u64>,
    pub no_sandbox: Option<bool>,
    /// One coordinator or several, tried in order.
    #[serde(deserialize_with = "one_or_many")]
    pub coordinator: Vec<String>,
    /// Pools this helper belongs to, with commas (default: `default`).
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
    /// Install newer builds offered by the coordinator (default: on).
    pub auto_update: Option<bool>,
    /// Only run this version when the coordinator has it (rollback).
    pub update_version: Option<String>,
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
    /// Directories (checkouts, SDKs) whose absolute paths don't matter for
    /// cache hits: compiles get `-ffile-prefix-map=<dir>=.` and keys are
    /// computed with the prefix removed, like ccache's `base_dir`.
    #[serde(deserialize_with = "one_or_many")]
    pub base_dir: Vec<String>,
}

#[derive(Deserialize, Debug, Default, Clone, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct CoordinatorConfig {
    pub listen: Option<String>,
    pub ui: Option<String>,
    /// `HOST:PORT` other machines use for this coordinator; goes into join
    /// codes made in the web UI.
    pub advertise: Option<String>,
    pub tls: Option<PathBuf>,
    /// Revocation list (default: `revoked.txt` in the `tls` directory).
    pub revoked: Option<PathBuf>,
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
    /// Builds offered to helpers and initiators (default: `updates` next to `state`).
    pub update_dir: Option<PathBuf>,
    /// Offer this version even if newer ones are there (rollback).
    pub update_pin: Option<String>,
    /// Whether admins may upgrade in the web UI (default: true).
    pub web_upgrade: Option<bool>,
    /// Whether to ask GitHub for new releases (default: true).
    pub release_check: Option<bool>,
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

    /// The files named by `$COREFARM_CONFIGS`, existing or not.
    pub fn additional() -> Vec<PathBuf> {
        let list = std::env::var_os("COREFARM_CONFIGS").unwrap_or_default();
        std::env::split_paths(&list).filter(|p| !p.as_os_str().is_empty()).collect()
    }

    /// The system's or user's config file in use, if any.
    pub fn path() -> Option<PathBuf> {
        Self::candidates().into_iter().find(|p| p.is_file())
    }

    /// Loads and merges the config files, failing on missing, unreadable or
    /// invalid ones. Used by the daemons, which should refuse to start with a
    /// broken config.
    pub fn load_strict() -> anyhow::Result<Config> {
        let main = Self::path();
        if let (None, Some(p)) = (&main, std::env::var_os("COREFARM_CONFIG").filter(|p| !p.is_empty())) {
            anyhow::bail!("COREFARM_CONFIG={} does not exist", Path::new(&p).display());
        }
        Self::from_files(main.into_iter().chain(Self::additional()))
    }

    /// Merges `files`. For single values, the first file that has one wins.
    pub fn from_files(files: impl IntoIterator<Item = PathBuf>) -> anyhow::Result<Config> {
        let mut all = toml::Table::new();
        for path in files {
            merge(&mut all, read_table(&path)?);
        }
        Self::from_table(all)
    }

    /// Loads the config file, ignoring problems. Used by the wrapper, which
    /// must never break a build.
    pub fn load() -> Config {
        Self::load_strict().unwrap_or_default()
    }

    pub fn from_file(path: &Path) -> anyhow::Result<Config> {
        Self::from_table(read_table(path)?)
    }

    fn from_table(table: toml::Table) -> anyhow::Result<Config> {
        let mut c: Config = table.try_into()?;
        c.expand_paths();
        Ok(c)
    }

    pub fn parse(text: &str) -> anyhow::Result<Config> {
        let mut c: Config = toml::from_str(text)?;
        c.expand_paths();
        c.check_programs()?;
        Ok(c)
    }

    /// An entry that can never match is a mistake.
    fn check_programs(&self) -> anyhow::Result<()> {
        let d = &self.daemon;
        if d.remote_tests.iter().any(Vec::is_empty) {
            anyhow::bail!("remote_tests: an entry is empty; write [\"PROGRAM\", \"ARGUMENT\", ...]");
        }
        let tests = d.remote_tests.iter().filter_map(|t| t.first()).collect();
        for (key, list) in [
            ("remote_tools", d.remote_tools.iter().collect::<Vec<_>>()),
            ("remote_tests", tests),
            ("exclude", d.exclude.iter().collect()),
        ] {
            for e in list {
                if e.contains('/') && !e.starts_with(['/', '*', '$', '~']) && !Path::new(e).is_absolute() {
                    anyhow::bail!("{key}: {e:?} is a relative path; write \"${CONFIG_DIR}/{e}\" or \"*/{e}\"");
                }
                // The interception shim needs the name.
                if key != "exclude" && e.rsplit('/').next().is_some_and(|name| name.contains('*')) {
                    anyhow::bail!("{key}: {e:?} has a * in the file name; only its directory may have one");
                }
            }
        }
        Ok(())
    }

    /// Expands `~` and environment variables in every path setting.
    fn expand_paths(&mut self) {
        let d = &mut self.daemon;
        expand_opt_str(&mut d.socket);
        d.exports.iter_mut().for_each(expand_pathbuf);
        let tests = d.remote_tests.iter_mut().filter_map(|t| t.first_mut());
        for e in d.remote_tools.iter_mut().chain(&mut d.exclude).chain(tests) {
            *e = expand(e);
        }
        expand_opt(&mut d.tls);
        let h = &mut self.helper;
        expand_opt(&mut h.workdir);
        expand_opt(&mut h.tls);
        expand_opt_str(&mut h.clang_cl);
        expand_opt_str(&mut h.cl);
        expand_opt(&mut self.cache.dir);
        expand_opt(&mut self.cache.remote_ca);
        let c = &mut self.coordinator;
        expand_opt(&mut c.tls);
        expand_opt(&mut c.state);
        expand_opt(&mut c.users);
        expand_opt(&mut c.update_dir);
    }
}

fn read(path: &Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("read {}: {e}", path.display()))
}

/// Stands for the directory of the config file, in all its settings.
const CONFIG_DIR: &str = "COREFARM_CONFIG_DIR";

/// Reads and checks one file, and fills in its directory.
fn read_table(path: &Path) -> anyhow::Result<toml::Table> {
    let text = read(path)?;
    // The text first, so that an error names the line.
    Config::parse(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    let mut table: toml::Table = toml::from_str(&text)?;
    let path = std::path::absolute(path)?;
    if let Some(dir) = path.parent().and_then(Path::to_str) {
        table.iter_mut().for_each(|(_, v)| insert_dir(v, dir));
    }
    Ok(table)
}

fn insert_dir(value: &mut toml::Value, dir: &str) {
    match value {
        toml::Value::String(s) => *s = expand_vars(s, |name| (name == CONFIG_DIR).then(|| dir.to_owned())),
        toml::Value::Array(a) => a.iter_mut().for_each(|v| insert_dir(v, dir)),
        toml::Value::Table(t) => t.iter_mut().for_each(|(_, v)| insert_dir(v, dir)),
        _ => {}
    }
}

/// Adds the settings of `more` to `all`. Lists add up. Other settings keep the
/// value in `all`. So does `coordinator`: its list is one farm and its standbys,
/// and the coordinator of another farm must not get in there.
fn merge(all: &mut toml::Table, more: toml::Table) {
    use toml::Value;
    let list = |v: Value| if let Value::Array(a) = v { a } else { vec![v] };
    for (key, new) in more {
        match (all.remove(&key), new) {
            (None, new) => all.insert(key, new),
            (Some(Value::Table(mut old)), Value::Table(new)) => {
                merge(&mut old, new);
                all.insert(key, old.into())
            }
            // `base_dir` is one string or a list.
            (Some(old), new) if key != "coordinator" && (old.is_array() || new.is_array() || key == "base_dir") => {
                let mut old = list(old);
                for v in list(new) {
                    if !old.contains(&v) {
                        old.push(v);
                    }
                }
                all.insert(key, old.into())
            }
            (Some(old), _) => all.insert(key, old),
        };
    }
}

fn expand_pathbuf(p: &mut PathBuf) {
    if let Some(s) = p.to_str() {
        *p = PathBuf::from(expand(s));
    }
}

fn expand_opt(p: &mut Option<PathBuf>) {
    if let Some(p) = p {
        expand_pathbuf(p);
    }
}

fn expand_opt_str(s: &mut Option<String>) {
    if let Some(s) = s {
        *s = expand(s);
    }
}

/// The home directory: `$HOME`, else `%USERPROFILE%`.
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// Expands a leading `~` (alone or followed by a path separator) to the home
/// directory, and `$VAR` / `${VAR}` to the variable's value. Unset variables
/// are left as written, so the mistake shows up in the error about the path.
pub fn expand(s: &str) -> String {
    let rest = match (s.strip_prefix('~'), home_dir()) {
        (Some(r), Some(home)) if r.is_empty() || r.starts_with('/') || r.starts_with('\\') => {
            format!("{}{r}", home.display())
        }
        _ => s.to_owned(),
    };
    expand_vars(&rest, |name| std::env::var(name).ok())
}

fn expand_vars(s: &str, value: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let (name, len) = match after.strip_prefix('{') {
            Some(b) => match b.find('}') {
                Some(end) => (&b[..end], end + 2),
                None => ("", 0),
            },
            None => {
                let end = after.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(after.len());
                (&after[..end], end)
            }
        };
        match value(name).filter(|_| !name.is_empty()) {
            Some(v) => out.push_str(&v),
            None => out.push_str(&rest[i..i + 1 + len]),
        }
        rest = &after[len..];
    }
    out.push_str(rest);
    out
}

/// Slots of a helper without a setting: one CPU stays free for the users of the
/// machine.
pub fn default_slots() -> usize {
    slots_for(std::thread::available_parallelism().map_or(1, std::num::NonZero::get))
}

fn slots_for(cpus: usize) -> usize {
    cpus.saturating_sub(1).max(1)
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
    fn default_slots_leave_one_cpu_free() {
        assert_eq!(slots_for(16), 15);
        assert_eq!(slots_for(2), 1);
        assert_eq!(slots_for(1), 1);
    }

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

    fn merged(files: &[&str]) -> anyhow::Result<Config> {
        static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("corefarm-configs-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let paths: Vec<_> = (0..files.len()).map(|i| dir.join(format!("{i}.toml"))).collect();
        for (path, text) in paths.iter().zip(files) {
            std::fs::write(path, text)?;
        }
        let config = Config::from_files(paths);
        std::fs::remove_dir_all(&dir)?;
        config
    }

    #[test]
    fn several_files_are_merged() {
        let c = merged(&[
            "[daemon]\ncoordinator = 'mine:7690'\nexports = ['/a']\nspeculate = false\n[cache]\nbase_dir = '/w1'",
            "[daemon]\ncoordinator = ['other:7690']\nexports = ['/a', '/b']\nspeculate = true\ntimeout = 60\n\
             [cache]\nbase_dir = '/w2'",
            "[daemon]\ntimeout = 90\nremote_tools = ['protoc']\n[helper]\nslots = 3",
        ])
        .unwrap();
        assert_eq!(c.daemon.coordinator, ["mine:7690"]);
        assert_eq!(c.daemon.exports, [PathBuf::from("/a"), PathBuf::from("/b")]);
        assert_eq!((c.daemon.speculate, c.daemon.timeout), (Some(false), Some(60)));
        assert_eq!(c.daemon.remote_tools, ["protoc"]);
        assert_eq!(c.cache.base_dir, ["/w1", "/w2"]);
        assert_eq!(c.helper.slots, Some(3));
        assert_eq!(merged(&[]).unwrap(), Config::default());
    }

    #[test]
    fn the_directory_of_the_file() {
        let dir = std::env::temp_dir().join(format!("corefarm-config-dir-{}", std::process::id()));
        let files = ["a", "b"].map(|d| dir.join(d).join("c.toml"));
        for f in &files {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            let text = "[daemon]\nexclude = ['$COREFARM_CONFIG_DIR/bin/*']\nexports = ['${COREFARM_CONFIG_DIR}-x']\n\
                        [cache]\nbase_dir = '$COREFARM_CONFIG_DIR'\n[coordinator]\nscale_up = '$COREFARM_CONFIG_DIRS'\n";
            std::fs::write(f, text).unwrap();
        }
        let one = Config::from_file(&files[0]).unwrap();
        let both = Config::from_files(files).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let at = |sub: &str, rest: &str| format!("{}{rest}", dir.join(sub).display());
        assert_eq!(one.daemon.exclude, [at("a", "/bin/*")]);
        assert_eq!(one.daemon.exports, [PathBuf::from(at("a", "-x"))]);
        assert_eq!(one.coordinator.scale_up.as_deref(), Some("$COREFARM_CONFIG_DIRS"), "another variable");
        // Each file has its own.
        assert_eq!(both.daemon.exclude, [at("a", "/bin/*"), at("b", "/bin/*")]);
        assert_eq!(both.cache.base_dir, [at("a", ""), at("b", "")]);
    }

    #[test]
    fn programs_that_never_match_are_errors() {
        let error = |s: &str| Config::parse(&format!("[daemon]\n{s}\n")).err().map(|e| e.to_string());
        assert_eq!(error("remote_tools = ['protoc', '/usr/bin/protoc', '*/bin/protoc', '~/bin/protoc']"), None);
        assert_eq!(error("exclude = ['*-tidy', '/opt/*', '$COREFARM_CONFIG_DIR/x']"), None);
        assert!(error("exclude = ['scripts/x']").unwrap().contains("$COREFARM_CONFIG_DIR/scripts/x"));
        assert!(error("remote_tools = ['/opt/bin/*']").unwrap().contains("file name"));
        assert_eq!(error("remote_tests = [['python3', '-m', 'pytest'], ['/opt/my tools/run', 'a/b*']]"), None);
        assert!(error("remote_tests = [['bin/run']]").unwrap().contains("remote_tests"));
        assert!(error("remote_tests = [['/bin/*']]").unwrap().contains("file name"));
        assert!(error("remote_tests = [[]]").unwrap().contains("empty"));
    }

    #[test]
    fn errors_name_the_file() {
        let e = merged(&["[daemon]\ntimeout = 1", "[daemon]\nbogus = 1"]).unwrap_err().to_string();
        assert!(e.contains("1.toml") && e.contains("bogus"), "{e}");
        let e = Config::from_files([PathBuf::from("/nonexistent/x.toml")]).unwrap_err().to_string();
        assert!(e.contains("/nonexistent/x.toml"), "{e}");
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
    fn expands_home_and_variables() {
        let home = home_dir().expect("HOME set in tests");
        let h = home.display();
        // SAFETY: tests in this module don't read this variable concurrently.
        unsafe { std::env::set_var("COREFARM_TEST_SDK", "/opt/sdk") };
        assert_eq!(expand("~/sdk"), format!("{h}/sdk"));
        assert_eq!(expand("~"), h.to_string());
        assert_eq!(expand("~user/x"), "~user/x");
        assert_eq!(expand("$COREFARM_TEST_SDK/bin"), "/opt/sdk/bin");
        assert_eq!(expand("${COREFARM_TEST_SDK}-1.0"), "/opt/sdk-1.0");
        assert_eq!(expand("$COREFARM_TEST_UNSET_X/a"), "$COREFARM_TEST_UNSET_X/a");
        assert_eq!(expand("${unterminated"), "${unterminated");
        assert_eq!(expand("a$"), "a$");
        let c = Config::parse("[daemon]\nexports = [\"~/sdk-1.0\", \"$COREFARM_TEST_SDK\"]\n").unwrap();
        assert_eq!(c.daemon.exports, [home.join("sdk-1.0"), PathBuf::from("/opt/sdk")]);
        let c = Config::parse("[cache]\ndir = \"~/.cache/cf\"\n").unwrap();
        assert_eq!(c.cache.dir, Some(home.join(".cache/cf")));
    }

    #[test]
    fn update_settings() {
        let c = Config::parse(
            "[daemon]\nauto_update = true\n[helper]\nauto_update = false\nupdate_version = \"0.1.0\"\n\
             [coordinator]\nupdate_dir = \"~/updates\"\nupdate_pin = \"0.1.0\"\n",
        )
        .unwrap();
        assert_eq!(c.daemon.auto_update, Some(true));
        assert_eq!(c.helper.auto_update, Some(false));
        assert_eq!(c.helper.update_version.as_deref(), Some("0.1.0"));
        assert_eq!(c.coordinator.update_dir, Some(home_dir().expect("HOME set in tests").join("updates")));
        assert_eq!(c.coordinator.update_pin.as_deref(), Some("0.1.0"));
    }

    #[test]
    fn helper_specs() {
        assert_eq!(parse_helper("a:1=3", 4).unwrap(), ("a:1".into(), 3));
        assert_eq!(parse_helper("a:1", 4).unwrap(), ("a:1".into(), 4));
        assert!(parse_helper("a:1=x", 4).is_err());
    }
}
