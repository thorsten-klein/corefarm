//! Result cache for compiles, keyed like ccache's preprocessor mode.
//!
//! The key covers everything that determines the object file:
//! - the compiler: a hash of the driver binary plus its `--version` output
//!   (which includes the target for clang),
//! - the compile options that aren't preprocessor options (`-O2`, `-g`, `-f...`),
//! - the source language,
//! - the preprocessed source, which already contains every header and macro,
//! - the working directory, when debug info records it.
//!
//! Inputs recorded through interception never feed the key: a cache hit must
//! not depend on having observed every file access.
//!
//! PATENT BOUNDARY (US 11,687,362 B2 / EP 4327213 A1): Do not extend this
//! cache to identify task inputs or outputs by monitoring OS calls (e.g., via
//! `LD_PRELOAD` file I/O hooks, FUSE reads, or overlayfs upperdir writes) in
//! order to skip and reuse outputs of subsequent tasks. Keys must come only
//! from explicit pre-execution inputs (command line, compiler identity,
//! preprocessed source, or explicitly declared task inputs/outputs).
//!
//! Entries live in a directory (default `~/.cache/corefarm/results`), one file
//! per key, evicted least recently used beyond a size limit. A shared cache
//! server (`corefarm cache serve`, see `cache_server.rs`) stores the same
//! entries under the same keys, so machines with the same compiler and
//! sources reuse each other's results.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use anyhow::{Context, Result};
use corefarm_proto::{Blob, Digest, digest, digest_hex};
use serde::{Deserialize, Serialize};

use crate::args::Plan;
use crate::basedir::BaseDirs;

/// Bumped when the key or entry format changes.
const FORMAT: &str = "corefarm-cache-1";

/// Default size limit in MB.
pub const DEFAULT_SIZE_MB: u64 = 5120;

/// Where and how big the cache is.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub dir: PathBuf,
    pub max_bytes: u64,
    pub remote: Option<RemoteSettings>,
    /// Checkout and SDK directories whose location doesn't matter for hits.
    pub base_dirs: BaseDirs,
}

/// The shared cache server to use besides the local directory.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteSettings {
    pub url: String,
    pub token: Option<String>,
    pub read_only: bool,
    /// CA certificate for `https` URLs.
    pub ca: Option<PathBuf>,
    /// TLS directory with `initiator.pem`/`initiator.key`: presented to an
    /// `https` server, where it can stand in for a token.
    pub identity: Option<PathBuf>,
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn env_flag(name: &str) -> Option<bool> {
    std::env::var(name).ok().map(|v| !v.is_empty() && v != "0")
}

impl Settings {
    /// From `COREFARM_CACHE` (on when set to anything but `0`/empty),
    /// `COREFARM_CACHE_DIR`, `COREFARM_CACHE_SIZE` (MB) and the
    /// `COREFARM_CACHE_REMOTE*` variables, falling back to the config file.
    /// Configuring a shared cache switches caching on unless it is turned
    /// off explicitly.
    pub fn from_env() -> Option<Settings> {
        let config = corefarm_proto::config::Config::load();
        let cfg = config.cache;
        let remote = remote_settings(&cfg, config.daemon.tls.as_deref());
        let enabled = env_flag("COREFARM_CACHE").or(cfg.enabled).unwrap_or(remote.is_some());
        if !enabled {
            return None;
        }
        let dir = std::env::var_os("COREFARM_CACHE_DIR")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .or(cfg.dir)
            .or_else(default_dir)?;
        let mb = std::env::var("COREFARM_CACHE_SIZE")
            .ok()
            .and_then(|v| v.parse().ok())
            .or(cfg.size_mb)
            .unwrap_or(DEFAULT_SIZE_MB);
        let base_dirs = BaseDirs::from_env(&cfg.base_dir);
        Some(Settings { dir, max_bytes: mb * 1024 * 1024, remote, base_dirs })
    }
}

fn remote_settings(cfg: &corefarm_proto::config::CacheConfig, tls_dir: Option<&Path>) -> Option<RemoteSettings> {
    let url = env_nonempty("COREFARM_CACHE_REMOTE").or_else(|| cfg.remote.clone()).filter(|u| !u.is_empty())?;
    Some(RemoteSettings {
        url,
        token: env_nonempty("COREFARM_CACHE_TOKEN").or_else(|| cfg.remote_token.clone()),
        read_only: env_flag("COREFARM_CACHE_REMOTE_READ_ONLY").or(cfg.remote_read_only).unwrap_or(false),
        ca: env_nonempty("COREFARM_CACHE_REMOTE_CA")
            .map(PathBuf::from)
            .or_else(|| cfg.remote_ca.clone())
            .or_else(|| tls_dir.map(|d| d.join("ca.pem"))),
        identity: tls_dir
            .filter(|d| d.join("initiator.pem").is_file() && d.join("initiator.key").is_file())
            .map(Path::to_path_buf),
    })
}

fn default_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))?;
    Some(base.join("corefarm").join("results"))
}

/// A cached compile result.
#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Entry {
    pub object: Blob,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Options whose output can't be reproduced from the key: they write extra
/// files next to the object, or embed the output path or command line.
fn uncacheable(a: &str) -> bool {
    a == "--coverage"
        || a.starts_with("-fprofile-")
        || a == "-ftest-coverage"
        || a == "-gsplit-dwarf"
        || a.starts_with("-frecord-")
        || a.starts_with("-fdump-")
        || a.starts_with("-MJ")
        || a.starts_with("-fcrash-diagnostics")
        || a == "-ftime-report"
        || a.starts_with("-ftime-trace")
}

/// Whether a compile with these remote (non-preprocessor) options can be cached.
pub fn cacheable(plan: &Plan) -> bool {
    !plan.remote_args.iter().any(|a| uncacheable(a))
}

/// The working directory as debug info records it, for the key: `None`
/// without debug info or when the user's own prefix maps take care of it.
/// Inside a base directory it is what the added prefix map leaves of it.
fn cwd_in_key(plan: &Plan, cwd: &Path, bases: &BaseDirs) -> Option<String> {
    let debug = plan.remote_args.iter().any(|a| a.starts_with("-g") && a != "-g0");
    if !debug {
        return None;
    }
    if let Some(mapped) = bases.mapped_cwd(cwd) {
        return Some(mapped);
    }
    let mapped = plan.remote_args.iter().filter(|a| !bases.is_added_flag(a)).any(|a| {
        a.starts_with("-fdebug-prefix-map=")
            || a.starts_with("-ffile-prefix-map=")
            || a.starts_with("-fdebug-compilation-dir")
    });
    (!mapped).then(|| cwd.to_string_lossy().into_owned())
}

/// Identity of a compiler: its binary and what it says about itself.
pub fn compiler_id(compiler: &Path, target_args: &[String]) -> Result<Digest> {
    let bin = fs::read(compiler).with_context(|| format!("read {}", compiler.display()))?;
    let version = Command::new(compiler)
        .args(target_args)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("run {} --version", compiler.display()))?;
    let mut h = blake3::Hasher::new();
    h.update(&digest(&bin));
    h.update(&version.stdout);
    Ok(*h.finalize().as_bytes())
}

/// The cache key of a compile without base directories.
#[cfg(test)]
pub fn key(compiler_id: &Digest, plan: &Plan, cwd: &Path, preprocessed: &[u8]) -> Digest {
    key_with(compiler_id, plan, cwd, preprocessed, &BaseDirs::default())
}

/// The cache key of a compile. With base directories, their prefixes are
/// replaced by `.` in the options, the working directory and the line
/// markers, as the added `-ffile-prefix-map` does in the object (see
/// `basedir.rs`).
pub fn key_with(compiler_id: &Digest, plan: &Plan, cwd: &Path, preprocessed: &[u8], bases: &BaseDirs) -> Digest {
    let mut h = blake3::Hasher::new();
    let mut field = |name: &str, value: &[u8]| {
        // Length-prefixed, so fields can't run into each other.
        h.update(name.as_bytes());
        h.update(&(value.len() as u64).to_le_bytes());
        h.update(value);
    };
    field("format", FORMAT.as_bytes());
    field("compiler", compiler_id);
    field("lang", format!("{:?}", plan.lang).as_bytes());
    for a in &plan.remote_args {
        field("arg", bases.strip_arg(a).as_bytes());
    }
    if let Some(cwd) = cwd_in_key(plan, cwd, bases) {
        field("cwd", cwd.as_bytes());
    }
    field("preprocessed", &digest(&bases.normalize_preprocessed(preprocessed)));
    *h.finalize().as_bytes()
}

/// Event counters shown by `corefarm cache stats`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Counter {
    LocalHit,
    RemoteHit,
    Miss,
    Upload,
    RemoteError,
}

impl Counter {
    fn file(self) -> &'static str {
        match self {
            Counter::LocalHit => "stats-local-hits",
            Counter::RemoteHit => "stats-remote-hits",
            Counter::Miss => "stats-misses",
            Counter::Upload => "stats-uploads",
            Counter::RemoteError => "stats-remote-errors",
        }
    }

    const ALL: [Counter; 5] =
        [Counter::LocalHit, Counter::RemoteHit, Counter::Miss, Counter::Upload, Counter::RemoteError];
}

/// The key as a file name, or `None` unless it is exactly 64 lowercase hex digits.
pub fn parse_key(hex: &str) -> Option<Digest> {
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    let mut key = [0u8; 32];
    for (i, k) in key.iter_mut().enumerate() {
        *k = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(key)
}

/// Distinguishes temporary files of concurrent stores within one process
/// (the cache server stores from many threads).
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn encode(entry: &Entry) -> Result<Vec<u8>> {
    Ok(bincode::serialize(entry)?)
}

/// Decodes entry bytes; `None` for truncated or foreign data.
pub fn decode(data: &[u8]) -> Option<Entry> {
    bincode::deserialize(data).ok()
}

pub struct Cache {
    settings: Settings,
}

impl Cache {
    pub fn new(settings: Settings) -> Cache {
        Cache { settings }
    }

    fn path_of(&self, key: &Digest) -> PathBuf {
        let hex = digest_hex(key);
        self.settings.dir.join(&hex[..2]).join(hex)
    }

    /// Looks up an entry, marking it as recently used.
    pub fn get(&self, key: &Digest) -> Option<Entry> {
        let data = self.get_raw(key)?;
        match decode(&data) {
            Some(e) => Some(e),
            None => {
                // Truncated or from an incompatible version.
                let _ = fs::remove_file(self.path_of(key));
                None
            }
        }
    }

    /// The stored bytes of an entry, marking it as recently used.
    pub fn get_raw(&self, key: &Digest) -> Option<Vec<u8>> {
        let path = self.path_of(key);
        let data = fs::read(&path).ok()?;
        if let Ok(f) = fs::File::options().write(true).open(&path) {
            let _ = f.set_modified(SystemTime::now());
        }
        Some(data)
    }

    /// Size of an entry, if present.
    pub fn len_of(&self, key: &Digest) -> Option<u64> {
        fs::metadata(self.path_of(key)).ok().filter(fs::Metadata::is_file).map(|m| m.len())
    }

    /// Stores an entry atomically, then occasionally trims the cache.
    #[cfg(test)]
    pub fn put(&self, key: &Digest, entry: &Entry) -> Result<()> {
        self.put_raw(key, &encode(entry)?)
    }

    /// Stores encoded entry bytes atomically, then occasionally trims the cache.
    pub fn put_raw(&self, key: &Digest, data: &[u8]) -> Result<()> {
        let path = self.path_of(key);
        let dir = path.parent().expect("entry path has a parent");
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".tmp-{}-{seq}-{}", std::process::id(), digest_hex(key)));
        let mut f = fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        if let Err(e) = f.write_all(data) {
            drop(f);
            let _ = fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("write {}", tmp.display()));
        }
        drop(f);
        fs::rename(&tmp, &path).with_context(|| format!("store {}", path.display()))?;
        // Scanning the whole cache on every store would be slow; about one
        // store in 64 does it (keys are uniformly distributed).
        if key[0] < 4 {
            self.evict()?;
        }
        Ok(())
    }

    fn entries(&self) -> Vec<(PathBuf, u64, SystemTime)> {
        let mut out = Vec::new();
        let Ok(dirs) = fs::read_dir(&self.settings.dir) else { return out };
        for d in dirs.flatten() {
            let Ok(files) = fs::read_dir(d.path()) else { continue };
            for f in files.flatten() {
                if let Ok(m) = f.metadata() {
                    if m.is_file() {
                        out.push((f.path(), m.len(), m.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
                    }
                }
            }
        }
        out
    }

    /// Removes least recently used entries until the cache is at 80 % of its limit.
    pub fn evict(&self) -> Result<()> {
        let mut entries = self.entries();
        let mut total: u64 = entries.iter().map(|e| e.1).sum();
        if total <= self.settings.max_bytes {
            return Ok(());
        }
        let goal = self.settings.max_bytes / 10 * 8;
        entries.sort_by_key(|e| e.2);
        for (path, len, _) in entries {
            if total <= goal {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                total -= len;
            }
        }
        Ok(())
    }

    /// Number of entries and their total size.
    pub fn stats(&self) -> (usize, u64) {
        let e = self.entries();
        (e.len(), e.iter().map(|e| e.1).sum())
    }

    pub fn clear(&self) -> Result<()> {
        for (path, _, _) in self.entries() {
            fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        }
        for c in Counter::ALL {
            let _ = fs::remove_file(self.settings.dir.join(c.file()));
        }
        Ok(())
    }

    /// Counts an event. Each event appends one byte to a counter file:
    /// appends are atomic, so the many wrapper processes of a parallel build
    /// need no lock, and the count is simply the file size. Counter files sit
    /// in the cache directory itself, where entry scans don't look.
    pub fn count(&self, c: Counter) {
        let _ = fs::create_dir_all(&self.settings.dir);
        if let Ok(mut f) = fs::File::options().create(true).append(true).open(self.settings.dir.join(c.file())) {
            let _ = f.write_all(b".");
        }
    }

    pub fn counter(&self, c: Counter) -> u64 {
        fs::metadata(self.settings.dir.join(c.file())).map_or(0, |m| m.len())
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::analyze;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("corefarm-cache-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn key_ignores_paths_and_preprocessor_options() {
        let id = [1u8; 32];
        let cwd = Path::new("/w");
        let a = analyze("gcc", &v(&["-O2", "-Iinc", "-DX=1", "-c", "a.c", "-o", "build/a.o"])).unwrap();
        let b = analyze("gcc", &v(&["-O2", "-Iother", "-c", "a.c", "-o", "elsewhere/b.o", "-MMD"])).unwrap();
        // -I/-D/-MMD only matter through the preprocessed text, -o not at all.
        assert_eq!(key(&id, &a, cwd, b"int x;"), key(&id, &b, cwd, b"int x;"));
        assert_ne!(key(&id, &a, cwd, b"int x;"), key(&id, &a, cwd, b"int y;"));
        let o3 = analyze("gcc", &v(&["-O3", "-c", "a.c"])).unwrap();
        assert_ne!(key(&id, &a, cwd, b"int x;"), key(&id, &o3, cwd, b"int x;"));
        assert_ne!(key(&id, &a, cwd, b"int x;"), key(&[2u8; 32], &a, cwd, b"int x;"));
    }

    #[test]
    fn cwd_matters_only_for_unmapped_debug_info() {
        let id = [1u8; 32];
        let (x, y) = (Path::new("/x"), Path::new("/y"));
        let plain = analyze("gcc", &v(&["-O2", "-c", "a.c"])).unwrap();
        assert_eq!(key(&id, &plain, x, b"i"), key(&id, &plain, y, b"i"));
        let debug = analyze("gcc", &v(&["-g", "-c", "a.c"])).unwrap();
        assert_ne!(key(&id, &debug, x, b"i"), key(&id, &debug, y, b"i"));
        let mapped = analyze("gcc", &v(&["-g", "-ffile-prefix-map=/x=.", "-c", "a.c"])).unwrap();
        assert_eq!(key(&id, &mapped, x, b"i"), key(&id, &mapped, y, b"i"));
        let g0 = analyze("gcc", &v(&["-g0", "-c", "a.c"])).unwrap();
        assert_eq!(key(&id, &g0, x, b"i"), key(&id, &g0, y, b"i"));
    }

    #[cfg(unix)] // Unix paths, see basedir.rs
    #[test]
    fn base_dirs_make_checkouts_interchangeable() {
        let id = [1u8; 32];
        let compile = |ws: &str| {
            let bases = BaseDirs::new(&[ws.to_string()]);
            let mut args = v(&["-g", "-O2", &format!("-I{ws}/inc"), "-c", &format!("{ws}/src/a.c")]);
            args.extend(bases.compiler_flags());
            let plan = analyze("gcc", &args).unwrap();
            let pre = format!("# 1 \"{ws}/src/a.c\"\n# 1 \"{ws}/build//\"\nint x;\n");
            let cwd = PathBuf::from(format!("{ws}/build"));
            (key_with(&id, &plan, &cwd, pre.as_bytes(), &bases), key(&id, &plan, &cwd, pre.as_bytes()))
        };
        let (alice, alice_plain) = compile("/home/alice/ws");
        let (ci, ci_plain) = compile("/ci/builds/42/ws");
        assert_eq!(alice, ci, "same sources, different checkout: same key");
        assert_ne!(alice_plain, ci_plain, "without base directories the paths count");

        // A different build directory changes the recorded working directory.
        let bases = BaseDirs::new(&["/w".to_string()]);
        let mut args = v(&["-g", "-c", "/w/a.c"]);
        args.extend(bases.compiler_flags());
        let plan = analyze("gcc", &args).unwrap();
        let k = |cwd: &str| key_with(&id, &plan, Path::new(cwd), b"i", &bases);
        assert_ne!(k("/w/build"), k("/w/build2"));
    }

    #[test]
    fn coverage_and_split_dwarf_are_not_cached() {
        for flags in [["--coverage"], ["-fprofile-generate"], ["-gsplit-dwarf"], ["-frecord-gcc-switches"]] {
            let mut args = v(&flags);
            args.extend(v(&["-c", "a.c"]));
            assert!(!cacheable(&analyze("gcc", &args).unwrap()), "{flags:?}");
        }
        assert!(cacheable(&analyze("gcc", &v(&["-O2", "-g", "-c", "a.c"])).unwrap()));
    }

    #[test]
    fn keys_parse_strictly() {
        let k = digest(b"x");
        assert_eq!(parse_key(&digest_hex(&k)), Some(k));
        assert_eq!(parse_key(&digest_hex(&k).to_uppercase()), None);
        assert_eq!(parse_key("../etc/passwd"), None);
        assert_eq!(parse_key(&"a".repeat(63)), None);
        assert_eq!(parse_key(&format!("{}g", "a".repeat(63))), None);
    }

    #[test]
    fn store_lookup_evict() {
        let dir = tmp("store");
        let cache =
            Cache::new(Settings { dir: dir.clone(), max_bytes: 1 << 20, remote: None, base_dirs: BaseDirs::default() });
        let entry = Entry { object: Blob::pack(&[7u8; 1000]), stdout: b"o".to_vec(), stderr: b"warning".to_vec() };
        let k = digest(b"k1");
        assert!(cache.get(&k).is_none());
        cache.put(&k, &entry).unwrap();
        assert_eq!(cache.get(&k).unwrap(), entry);
        assert_eq!(cache.stats().0, 1);

        // A corrupt entry is a miss, and gets removed.
        fs::write(cache.path_of(&k), b"garbage").unwrap();
        assert!(cache.get(&k).is_none());
        assert_eq!(cache.stats().0, 0);

        // Eviction keeps the most recently used entries.
        let small =
            Cache::new(Settings { dir: dir.clone(), max_bytes: 5000, remote: None, base_dirs: BaseDirs::default() });
        let big = Entry { object: Blob { raw_len: 2000, compressed: false, data: vec![1; 2000] }, ..entry };
        for i in 0..4u8 {
            let k = digest(&[i]);
            small.put(&k, &big).unwrap();
            let f = fs::File::options().write(true).open(small.path_of(&k)).unwrap();
            f.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000 + i as u64)).unwrap();
        }
        small.evict().unwrap();
        assert!(small.get(&digest(&[3])).is_some());
        assert!(small.get(&digest(&[0])).is_none());
        assert!(small.stats().1 <= 4000);
        let before = small.stats();
        small.count(Counter::RemoteHit);
        small.count(Counter::RemoteHit);
        assert_eq!(small.counter(Counter::RemoteHit), 2);
        assert_eq!(small.counter(Counter::Upload), 0);
        assert_eq!(small.stats(), before, "counter files are not entries");
        small.clear().unwrap();
        assert_eq!(small.stats(), (0, 0));
        assert_eq!(small.counter(Counter::RemoteHit), 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
