//! Builds the coordinator offers to helpers and initiator daemons for
//! automatic updates (see `corefarm_proto::update`).
//!
//! The update directory holds one file per program, version and target:
//!
//! ```text
//! <dir>/<version>/<target>/corefarm-helper[.exe]
//! ```
//!
//! `corefarm-coordinator update add` puts files there. Release archives
//! (`corefarm-<version>-<target>.tar.gz` / `.zip`) dropped into `<dir>` are
//! unpacked into that layout by the coordinator itself, after checking them
//! against a `SHA256SUMS` file next to them when there is one.

mod archive;

pub use archive::parse_name;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use corefarm_proto::machine::{AUTO_UPDATE, MachineInfo};
use corefarm_proto::update::{
    AgentBuild, CHUNK, HELPER, PACKAGE, PROGRAMS, UpdateOffer, Version, binary_name, current_target, sha256_file,
    sha256_hex, target_fit,
};
use corefarm_proto::{Conn, CoordReply, write_frame};
use serde::Serialize;

use crate::Coordinator;
use crate::http::Response;
use crate::state::AgentView;

/// How long a directory listing is reused before looking again.
const RESCAN: Duration = Duration::from_secs(10);
/// Marks a version/target directory unpacked from an archive.
const UNPACKED: &str = ".unpacked";

/// One program file the coordinator can hand out.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Artifact {
    pub program: String,
    pub version: String,
    pub target: String,
    pub file: String,
    pub sha256: String,
    pub size: u64,
    #[serde(skip)]
    pub path: PathBuf,
}

impl Artifact {
    /// Where the web API serves it.
    pub fn url(&self) -> String {
        format!("/api/update/download/{}/{}/{}", self.version, self.target, self.file)
    }

    fn offer(&self, pinned: bool) -> UpdateOffer {
        UpdateOffer { version: self.version.clone(), sha256: self.sha256.clone(), size: self.size, pinned }
    }

    fn json(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        v["url"] = self.url().into();
        v
    }
}

/// A file's checksum, valid while its size and modification time stay.
struct Hashed {
    len: u64,
    modified: Option<SystemTime>,
    sha256: String,
}

#[derive(Default)]
struct Index {
    scanned: Option<Instant>,
    artifacts: Vec<Artifact>,
    hashes: HashMap<PathBuf, Hashed>,
    /// Archives that could not be unpacked, so the error is logged once.
    failed: HashSet<PathBuf>,
}

/// The update directory and what is in it.
pub struct Store {
    /// `None`: updates are off.
    dir: Option<PathBuf>,
    /// Offer this version instead of the newest.
    pin: Option<String>,
    index: Mutex<Index>,
}

/// `~/x` -> `$HOME/x` (`%USERPROFILE%` on Windows).
pub fn expand_home(p: &Path) -> PathBuf {
    let Ok(rest) = p.strip_prefix("~") else { return p.to_owned() };
    match std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        Some(home) => PathBuf::from(home).join(rest),
        None => p.to_owned(),
    }
}

/// The update directory unless configured: `updates` next to the state file.
pub fn default_dir(state: &Path) -> PathBuf {
    state.parent().unwrap_or(Path::new(".")).join("updates")
}

impl Store {
    pub fn new(dir: Option<PathBuf>, pin: Option<String>) -> Store {
        Store { dir, pin, index: Mutex::default() }
    }

    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// The listing, refreshed when older than [`RESCAN`].
    fn index(&self) -> MutexGuard<'_, Index> {
        let mut idx = self.index.lock().unwrap();
        let stale = idx.scanned.is_none_or(|t| t.elapsed() >= RESCAN);
        if let (true, Some(dir)) = (stale, &self.dir) {
            unpack_dropped(dir, &mut idx.failed);
            let Index { artifacts, hashes, .. } = &mut *idx;
            *artifacts = scan(dir, hashes);
            idx.scanned = Some(Instant::now());
        }
        idx
    }

    /// Looks for new files now.
    pub fn rescan(&self) {
        self.index.lock().unwrap().scanned = None;
        self.refresh();
    }

    /// Picks up new files (housekeeping).
    pub fn refresh(&self) {
        drop(self.index());
    }

    pub fn artifacts(&self) -> Vec<Artifact> {
        self.index().artifacts.clone()
    }

    /// The build for an agent: the version it pinned, else the version
    /// pinned here, else the newest. `bool`: pinned.
    pub fn offer(&self, program: &str, target: &str, want: Option<&str>) -> Option<(Artifact, bool)> {
        let wanted = want.or(self.pin.as_deref()).map(Version::parse);
        let idx = self.index();
        let fitting = idx.artifacts.iter().filter(|a| a.program == program).filter_map(|a| {
            let fit = target_fit(&a.target, target)?;
            Some((a, fit, Version::parse(&a.version)?))
        });
        let best = match &wanted {
            // A pin that doesn't parse matches nothing.
            Some(w) => fitting.filter(|(_, _, v)| Some(v) == w.as_ref()).max_by_key(|(_, fit, _)| *fit),
            None => fitting.max_by(|a, b| a.2.cmp(&b.2).then(a.1.cmp(&b.1))),
        };
        best.map(|(a, ..)| (a.clone(), wanted.is_some()))
    }

    /// The file for `UpdateFetch`.
    fn find(&self, program: &str, version: &str, target: &str) -> Option<Artifact> {
        let version = Version::parse(version)?;
        let idx = self.index();
        idx.artifacts
            .iter()
            .filter(|a| a.program == program && Version::parse(&a.version).as_ref() == Some(&version))
            .filter_map(|a| Some((a, target_fit(&a.target, target)?)))
            .max_by_key(|(_, fit)| *fit)
            .map(|(a, _)| a.clone())
    }

    /// For the web UI: the newest version per program and target, and the pin.
    pub fn summary(&self) -> serde_json::Value {
        let mut newest: BTreeMap<(String, String), Version> = BTreeMap::new();
        for a in &self.index.lock().unwrap().artifacts {
            let Some(v) = Version::parse(&a.version) else { continue };
            let slot = newest.entry((a.program.clone(), a.target.clone())).or_insert_with(|| v.clone());
            if v > *slot {
                *slot = v;
            }
        }
        let offered: Vec<_> = newest
            .into_iter()
            .map(|((program, target), v)| serde_json::json!({ "program": program, "target": target, "version": v.to_string() }))
            .collect();
        serde_json::json!({ "enabled": self.dir.is_some(), "pin": self.pin, "offered": offered })
    }
}

/// Lists `<dir>/<version>/<target>/<program>`.
fn scan(dir: &Path, hashes: &mut HashMap<PathBuf, Hashed>) -> Vec<Artifact> {
    let mut out = Vec::new();
    for (version, vdir) in subdirs(dir) {
        if Version::parse(&version).is_none() {
            continue;
        }
        for (target, tdir) in subdirs(&vdir) {
            for (file, path) in files(&tdir) {
                let Some(program) = archive::program_of(&file) else { continue };
                match hash(&path, hashes) {
                    Ok((sha256, size)) => out.push(Artifact {
                        program: program.to_owned(),
                        version: version.clone(),
                        target: target.clone(),
                        file,
                        sha256,
                        size,
                        path,
                    }),
                    Err(e) => eprintln!("[coordinator] update: {e:#}"),
                }
            }
        }
    }
    out.sort_by(|a, b| (&a.program, &a.target, &a.version).cmp(&(&b.program, &b.target, &b.version)));
    out
}

fn entries(dir: &Path, want_dir: bool) -> Vec<(String, PathBuf)> {
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| if want_dir { t.is_dir() } else { t.is_file() }))
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
        .filter(|(name, _)| !name.starts_with('.'))
        .collect();
    out.sort();
    out
}

fn subdirs(dir: &Path) -> Vec<(String, PathBuf)> {
    entries(dir, true)
}

fn files(dir: &Path) -> Vec<(String, PathBuf)> {
    entries(dir, false)
}

fn hash(path: &Path, hashes: &mut HashMap<PathBuf, Hashed>) -> Result<(String, u64)> {
    let meta = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    let modified = meta.modified().ok();
    if let Some(h) = hashes.get(path).filter(|h| h.len == meta.len() && h.modified == modified) {
        return Ok((h.sha256.clone(), h.len));
    }
    let sha256 = sha256_file(path)?;
    hashes.insert(path.to_owned(), Hashed { len: meta.len(), modified, sha256: sha256.clone() });
    Ok((sha256, meta.len()))
}

/// Unpacks release archives dropped into `dir` that weren't unpacked yet.
fn unpack_dropped(dir: &Path, failed: &mut HashSet<PathBuf>) {
    for (name, path) in files(dir) {
        let Some((version, target)) = archive::parse_name(&name) else { continue };
        let out = dir.join(version.to_string()).join(&target);
        if out.join(UNPACKED).exists() || failed.contains(&path) {
            continue;
        }
        match unpack(&path, &out) {
            Ok(n) => eprintln!("[coordinator] update: unpacked {n} programs from {name}"),
            Err(e) => {
                eprintln!("[coordinator] update: cannot unpack {name}: {e:#}");
                failed.insert(path);
            }
        }
    }
}

/// Unpacks the programs of a release archive into `out`, checking the
/// archive against `SHA256SUMS` next to it when that lists it.
fn unpack(archive_path: &Path, out: &Path) -> Result<usize> {
    let name = archive_path.file_name().context("archive has no name")?.to_string_lossy().into_owned();
    let data = fs::read(archive_path).with_context(|| format!("read {}", archive_path.display()))?;
    let dir = archive_path.parent().unwrap_or(Path::new("."));
    if let Some(sum) = archive::listed_sum(dir, &name) {
        let actual = sha256_hex(&data);
        if actual != sum {
            bail!("checksum mismatch with {}: {actual}, listed {sum}", archive::SUMS);
        }
    }
    let files = archive::programs(&name, &data)?;
    fs::create_dir_all(out).with_context(|| format!("create {}", out.display()))?;
    for (file, content) in &files {
        write_program(&out.join(file), content)?;
    }
    fs::write(out.join(UNPACKED), &name)?;
    Ok(files.len())
}

/// Writes an executable atomically (temporary file, then rename).
fn write_program(path: &Path, content: &[u8]) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, content).with_context(|| format!("write {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Only served, never run here: owner-only.
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&tmp, path).with_context(|| format!("rename to {}", path.display()))
}

/// `update add`: a release archive, or one program file.
pub fn add(dir: &Path, file: &Path, version: Option<&str>, target: Option<&str>) -> Result<Vec<PathBuf>> {
    let name = file.file_name().context("no file name")?.to_string_lossy().into_owned();
    let parsed = archive::parse_name(&name);
    let version = match version {
        Some(v) => Version::parse(v).with_context(|| format!("--version {v}: not a version like 1.2.3"))?,
        None => parsed.as_ref().map(|(v, _)| v.clone()).context("--version is required for this file")?,
    };
    let target = target.map(str::to_owned).or_else(|| parsed.map(|(_, t)| t));
    let out_dir = |t: &str| dir.join(version.to_string()).join(t);
    if archive::is_archive(&name) {
        let target = target.context("--target is required for this archive name")?;
        let out = out_dir(&target);
        unpack(file, &out)?;
        return Ok(files(&out).into_iter().map(|(_, p)| p).collect());
    }
    let program = archive::program_of(&name)
        .with_context(|| format!("{name}: expected a release archive or one of {}", PROGRAMS.join(", ")))?;
    let target = target.unwrap_or_else(current_target);
    let content = fs::read(file).with_context(|| format!("read {}", file.display()))?;
    let out = out_dir(&target);
    fs::create_dir_all(&out).with_context(|| format!("create {}", out.display()))?;
    let dest = out.join(binary_name(program, &target));
    write_program(&dest, &content)?;
    Ok(vec![dest])
}

// ---------------------------------------------------------------------------
// Command line: `corefarm-coordinator update ...`
// ---------------------------------------------------------------------------

const USAGE: &str = "\
usage: corefarm-coordinator update add FILE [--version VERSION] [--target TRIPLE] [DIR OPTIONS]
       corefarm-coordinator update list [DIR OPTIONS]

  add FILE           offer FILE to helpers and initiators: a release archive
                     (corefarm-<version>-<target>.tar.gz or .zip) or one program
                     (corefarm-helper, corefarmd, ...; needs --version)
  --version VERSION  version of FILE (default: from the archive name)
  --target TRIPLE    target FILE was built for (default: from the archive name,
                     else this machine's, e.g. x86_64-unknown-linux-musl)
  list               show what is offered

DIR OPTIONS (where the builds are kept; same as the running coordinator's):
  --update-dir DIR   default: [coordinator] update_dir, else `updates` next to the state file
  --state FILE       the coordinator's --state
  --config FILE      config file ([coordinator] section)";

#[derive(Default)]
struct CliArgs {
    command: Option<String>,
    file: Option<PathBuf>,
    version: Option<String>,
    target: Option<String>,
    dir: Option<PathBuf>,
    state: Option<PathBuf>,
    config: Option<PathBuf>,
}

fn parse_cli(args: Vec<String>) -> Result<CliArgs> {
    let mut a = CliArgs::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--version" => a.version = Some(value()?),
            "--target" => a.target = Some(value()?),
            "--update-dir" => a.dir = Some(value()?.into()),
            "--state" => a.state = Some(value()?.into()),
            "--config" => a.config = Some(value()?.into()),
            "-h" | "--help" => bail!("{USAGE}"),
            s if s.starts_with('-') => bail!("unknown option {s}\n{USAGE}"),
            _ if a.command.is_none() => a.command = Some(arg),
            _ if a.file.is_none() => a.file = Some(arg.into()),
            _ => bail!("unexpected argument {arg}\n{USAGE}"),
        }
    }
    Ok(a)
}

/// The update directory, resolved like the running coordinator does.
fn cli_dir(a: &CliArgs) -> Result<PathBuf> {
    let file = match &a.config {
        Some(p) => corefarm_proto::config::Config::from_file(p)?,
        None => corefarm_proto::config::Config::load_strict()?,
    }
    .coordinator;
    let state = a.state.clone().or(file.state).unwrap_or_else(crate::default_state_file);
    let dir = a.dir.clone().or(file.update_dir).unwrap_or_else(|| default_dir(&state));
    Ok(expand_home(&dir))
}

pub fn cli(args: Vec<String>) -> Result<()> {
    let a = parse_cli(args)?;
    let dir = cli_dir(&a)?;
    match a.command.as_deref() {
        Some("add") => {
            let file = a.file.as_deref().context("update add needs a file")?;
            for p in add(&dir, file, a.version.as_deref(), a.target.as_deref())? {
                println!("added {}", p.display());
            }
            println!("helpers and initiators with auto-update pick it up within 10 minutes or at their next start");
            Ok(())
        }
        Some("list") => {
            let store = Store::new(Some(dir.clone()), None);
            println!("{}:", dir.display());
            for a in store.artifacts() {
                println!("  {:<20} {:<12} {:<28} {:>10}  {}", a.program, a.version, a.target, a.size, a.sha256);
            }
            Ok(())
        }
        _ => bail!("{USAGE}"),
    }
}

// ---------------------------------------------------------------------------
// Serving agents and the web API
// ---------------------------------------------------------------------------

/// `program=a&target=b` -> value of `key`.
fn query(query: &str, key: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| crate::api::percent_decode(v))
        .filter(|v| !v.is_empty())
}

impl Coordinator {
    /// `UpdateCheck`: what this coordinator has for the agent.
    pub(crate) fn update_check(
        &self,
        conn: &mut dyn Conn,
        peer: SocketAddr,
        build: AgentBuild,
        want: Option<String>,
        about: MachineInfo,
    ) -> Result<()> {
        if build.program == PACKAGE {
            // Somebody runs `corefarm upgrade`; this is no agent.
            let offer = self.package(&build.target).map(|(offer, _)| offer);
            return write_frame(conn, &CoordReply::Update(offer));
        }
        let offer = self.updates.offer(&build.program, &build.target, want.as_deref()).map(|(a, p)| a.offer(p));
        let pending = offer.as_ref().filter(|o| o.applies_to(&build.version)).map(|o| o.version.clone());
        if let Some(v) = &pending {
            eprintln!(
                "[coordinator] update: {} {} at {} runs {}; offering {v}",
                build.program,
                build.name,
                peer.ip(),
                build.version
            );
        }
        let about = AgentView {
            want,
            update: pending,
            available: offer.as_ref().map(|o| o.version.clone()),
            updates_off: about.get(AUTO_UPDATE).is_some_and(|v| v == "off"),
            ..AgentView::default()
        };
        self.state.lock().unwrap().agent_seen(&build, about);
        write_frame(conn, &CoordReply::Update(offer))
    }

    /// Finds new builds for the known agents, so the web UI shows them at once.
    pub(crate) fn refresh_agents(&self) {
        let agents = self.state.lock().unwrap().agents();
        for ((program, name), a) in agents {
            let (Some(version), Some(target)) = (a.version, a.target) else { continue };
            let offer = self.updates.offer(&program, &target, a.want.as_deref()).map(|(a, p)| a.offer(p));
            let available = offer.as_ref().map(|o| o.version.clone());
            let pending = offer.filter(|o| o.applies_to(&version)).map(|o| o.version);
            if (&pending, &available) != (&a.update, &a.available) {
                self.state.lock().unwrap().agent_offer((&program, &name), &version, available, pending);
            }
        }
    }

    /// `UpdateFetch`: streams the file in [`CHUNK`]s, then an empty one.
    pub(crate) fn update_fetch(&self, conn: &mut dyn Conn, program: &str, version: &str, target: &str) -> Result<()> {
        let path = if program == PACKAGE {
            self.package(target).filter(|(offer, _)| offer.version == version).map(|(_, path)| path)
        } else {
            self.updates.find(program, version, target).map(|a| a.path)
        };
        let Some(path) = path else {
            return write_frame(conn, &CoordReply::Rejected(format!("no {program} {version} for {target}")));
        };
        let mut f = fs::File::open(&path).with_context(|| format!("open {}", path.display()))?;
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            write_frame(conn, &CoordReply::UpdateData(buf[..n].to_vec()))?;
        }
        write_frame(conn, &CoordReply::UpdateData(Vec::new()))?;
        eprintln!("[coordinator] update: sent {program} {version} ({target})");
        Ok(())
    }

    /// `GET /api/update...` (any logged-in role).
    pub(crate) fn update_http(&self, path: &str, q: &str) -> Response {
        if path == "/api/update" {
            let artifacts: Vec<_> = self.updates.artifacts().iter().map(Artifact::json).collect();
            let mut v = self.updates.summary();
            v["dir"] = self.updates.dir().map(|d| d.display().to_string()).into();
            v["artifacts"] = artifacts.into();
            return Response::json(&v);
        }
        if path == "/api/update/latest" {
            let program = query(q, "program").unwrap_or_else(|| HELPER.into());
            let target = query(q, "target").unwrap_or_else(current_target);
            return match self.updates.offer(&program, &target, None) {
                Some((a, pinned)) => {
                    let mut v = a.json();
                    v["pinned"] = pinned.into();
                    Response::json(&v)
                }
                None => Response::error(404, format!("no {program} build for {target}")),
            };
        }
        let Some(rest) = path.strip_prefix("/api/update/download/") else { return Response::error(404, "not found") };
        let parts: Vec<String> = rest.split('/').map(crate::api::percent_decode).collect();
        let [version, target, file] = parts.as_slice() else { return Response::error(404, "not found") };
        // Only files from the listing are served, never a path from the request.
        let found = self
            .updates
            .artifacts()
            .into_iter()
            .find(|a| &a.version == version && &a.target == target && &a.file == file);
        match found {
            Some(a) => Response::file(&a.path, &a.file).unwrap_or_else(|e| Response::error(404, format!("{e:#}"))),
            None => Response::error(404, format!("no {file} {version} for {target}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("corefarm-update-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    const LINUX: &str = "x86_64-unknown-linux-musl";

    fn put(dir: &Path, version: &str, target: &str, file: &str, data: &[u8]) {
        let d = dir.join(version).join(target);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join(file), data).unwrap();
    }

    #[test]
    fn offers_newest_or_pinned() {
        let dir = temp_dir("offer");
        put(&dir, "0.1.0", LINUX, "corefarm-helper", b"old");
        put(&dir, "0.10.0", LINUX, "corefarm-helper", b"new");
        put(&dir, "0.2.0", LINUX, "corefarm-helper", b"mid");
        put(&dir, "0.11.0", LINUX, "corefarmd", b"daemon");
        put(&dir, "0.12.0", "x86_64-pc-windows-msvc", "corefarm-helper.exe", b"win");
        put(&dir, "junk", LINUX, "corefarm-helper", b"ignored");
        put(&dir, "0.13.0", LINUX, "README.md", b"ignored");

        let store = Store::new(Some(dir.clone()), None);
        let (a, pinned) = store.offer(HELPER, LINUX, None).unwrap();
        assert_eq!((a.version.as_str(), pinned), ("0.10.0", false));
        assert_eq!(a.sha256, sha256_hex(b"new"));
        assert_eq!(a.size, 3);
        // A glibc agent takes the static musl build.
        assert_eq!(store.offer(HELPER, "x86_64-unknown-linux-gnu", None).unwrap().0.version, "0.10.0");
        assert!(store.offer(HELPER, "aarch64-unknown-linux-musl", None).is_none());
        assert_eq!(store.offer("corefarmd", LINUX, None).unwrap().0.version, "0.11.0");
        let (win, _) = store.offer(HELPER, "x86_64-pc-windows-msvc", None).unwrap();
        assert_eq!(
            (win.file.as_str(), win.url()),
            (
                "corefarm-helper.exe",
                "/api/update/download/0.12.0/x86_64-pc-windows-msvc/corefarm-helper.exe".to_string()
            )
        );
        // An agent's own pin wins.
        let (a, pinned) = store.offer(HELPER, LINUX, Some("v0.2.0")).unwrap();
        assert_eq!((a.version.as_str(), pinned), ("0.2.0", true));
        assert!(store.offer(HELPER, LINUX, Some("0.9.0")).is_none());
        assert_eq!(store.find(HELPER, "0.1.0", LINUX).unwrap().sha256, sha256_hex(b"old"));
        assert!(store.find(HELPER, "0.3.0", LINUX).is_none());

        let pinned_store = Store::new(Some(dir.clone()), Some("0.1.0".into()));
        let (a, pinned) = pinned_store.offer(HELPER, LINUX, None).unwrap();
        assert_eq!((a.version.as_str(), pinned), ("0.1.0", true));
        assert!(Store::new(None, None).offer(HELPER, LINUX, None).is_none());
        let summary = store.summary();
        assert_eq!(summary["offered"].as_array().unwrap().len(), 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unpacks_dropped_archives() {
        let dir = temp_dir("drop");
        let name = format!("corefarm-v9.9.9-{LINUX}.tar.gz");
        let data = archive::tests::tar_gz(&[
            (&format!("corefarm-v9.9.9-{LINUX}/corefarm-helper"), b"helper 9.9.9"),
            (&format!("corefarm-v9.9.9-{LINUX}/corefarmd"), b"daemon 9.9.9"),
        ]);
        fs::write(dir.join(&name), &data).unwrap();
        // A wrong checksum list stops it.
        fs::write(dir.join(archive::SUMS), format!("{}  ./{name}\n", sha256_hex(b"other"))).unwrap();
        let store = Store::new(Some(dir.clone()), None);
        assert!(store.offer(HELPER, LINUX, None).is_none());

        fs::write(dir.join(archive::SUMS), format!("{}  ./{name}\n", sha256_hex(&data))).unwrap();
        let store = Store::new(Some(dir.clone()), None);
        let (a, _) = store.offer(HELPER, LINUX, None).unwrap();
        assert_eq!(a.version, "9.9.9");
        assert_eq!(fs::read(&a.path).unwrap(), b"helper 9.9.9");
        assert!(dir.join("9.9.9").join(LINUX).join(UNPACKED).exists());
        assert_eq!(store.artifacts().len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn adds_programs_and_archives() {
        let dir = temp_dir("add");
        let src = temp_dir("add-src");
        let helper = src.join("corefarm-helper");
        fs::write(&helper, b"bin").unwrap();
        let added = add(&dir, &helper, Some("1.2.3"), Some(LINUX)).unwrap();
        assert_eq!(added, [dir.join("1.2.3").join(LINUX).join("corefarm-helper")]);
        let added = add(&dir, &helper, Some("v1.2.4"), Some("x86_64-pc-windows-msvc")).unwrap();
        assert!(added[0].ends_with("1.2.4/x86_64-pc-windows-msvc/corefarm-helper.exe"));
        assert!(add(&dir, &helper, None, None).unwrap_err().to_string().contains("--version"));
        assert!(add(&dir, &helper, Some("latest"), None).is_err());
        let other = src.join("notes.txt");
        fs::write(&other, b"x").unwrap();
        assert!(add(&dir, &other, Some("1.0.0"), None).is_err());

        let zip = src.join("corefarm-v2.0.0-x86_64-pc-windows-msvc.zip");
        fs::write(&zip, archive::tests::zip(&[("d/corefarmd.exe", b"d"), ("d/corefarm-helper.exe", b"h")], true))
            .unwrap();
        let added = add(&dir, &zip, None, None).unwrap();
        assert_eq!(added.len(), 2, "{added:?}");
        let store = Store::new(Some(dir.clone()), None);
        assert_eq!(store.offer("corefarmd", "x86_64-pc-windows-msvc", None).unwrap().0.version, "2.0.0");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&src);
    }

    fn coordinator(dir: &Path, users: Option<crate::auth::Users>) -> Coordinator {
        use crate::autoscale::ScaleConfig;
        use crate::state::{Persisted, State};
        let z = Duration::ZERO;
        let scale = ScaleConfig { up: None, down: None, up_after: z, idle_after: z, interval: z };
        let mut c = Coordinator::new(State::new(Persisted::default()), dir.join("state.json"), users, scale);
        c.updates = Store::new(Some(dir.to_owned()), None);
        c
    }

    fn get(c: &Coordinator, path: &str) -> Response {
        let req = crate::http::Request { method: "GET".into(), path: path.into(), headers: vec![], body: vec![] };
        c.handle_http(&req)
    }

    fn json(r: &Response) -> serde_json::Value {
        serde_json::from_slice(&r.body).unwrap()
    }

    #[test]
    fn web_api() {
        let dir = temp_dir("api");
        put(&dir, "1.0.0", LINUX, "corefarm-helper", b"helper 1.0.0");
        let c = coordinator(&dir, None);
        let r = get(&c, "/api/update");
        assert_eq!(r.status, 200);
        let v = json(&r);
        assert_eq!(v["artifacts"][0]["url"], format!("/api/update/download/1.0.0/{LINUX}/corefarm-helper"));
        assert_eq!(v["offered"][0]["version"], "1.0.0");

        let r = get(&c, &format!("/api/update/latest?target={LINUX}"));
        assert_eq!(r.status, 200);
        let v = json(&r);
        assert_eq!(v["version"], "1.0.0");
        assert_eq!(v["sha256"], sha256_hex(b"helper 1.0.0"));
        assert_eq!(v["pinned"], false);
        assert_eq!(get(&c, "/api/update/latest?target=aarch64-unknown-linux-musl").status, 404);
        assert_eq!(get(&c, &format!("/api/update/latest?target={LINUX}&program=corefarmd")).status, 404);

        let mut r = get(&c, &format!("/api/update/download/1.0.0/{LINUX}/corefarm-helper"));
        assert_eq!((r.status, r.content_type), (200, "application/octet-stream"));
        let mut out = Vec::new();
        crate::http::write_response(&mut out, &mut r).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("Content-Length: 12\r\n"), "{text}");
        assert!(text.ends_with("\r\n\r\nhelper 1.0.0"), "{text}");
        for bad in
            ["/api/update/download/1.0.0/x/corefarm-helper", "/api/update/download/../../etc/passwd", "/api/update/x"]
        {
            assert_eq!(get(&c, bad).status, 404, "{bad}");
        }
        assert_eq!(json(&get(&c, "/api/state"))["update"]["offered"][0]["version"], "1.0.0");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn web_api_needs_login() {
        let dir = temp_dir("api-login");
        let c = coordinator(&dir, Some(crate::auth::Users { user: vec![], token: vec![] }));
        assert_eq!(get(&c, "/api/update").status, 401);
        assert_eq!(get(&c, &format!("/api/update/download/1.0.0/{LINUX}/corefarm-helper")).status, 401);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn serves_agents() {
        use corefarm_proto::{read_frame, update::agent_version};
        use std::io::Cursor;
        let dir = temp_dir("agents");
        let data = vec![9u8; CHUNK + 10];
        put(&dir, "99.0.0", LINUX, "corefarm-helper", &data);
        let c = coordinator(&dir, None);
        let build = AgentBuild {
            program: HELPER.into(),
            name: "h1".into(),
            version: "1.0.0".into(),
            target: "x86_64-unknown-linux-gnu".into(),
        };
        let peer: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let mut conn = Cursor::new(Vec::new());
        c.update_check(&mut conn, peer, build.clone(), None, MachineInfo::new()).unwrap();
        conn.set_position(0);
        let CoordReply::Update(Some(offer)) = read_frame(&mut conn).unwrap() else { panic!("no offer") };
        assert_eq!((offer.version.as_str(), offer.size, offer.pinned), ("99.0.0", data.len() as u64, false));
        let snap = serde_json::to_value(c.state.lock().unwrap().snapshot()).unwrap();
        assert!(snap["helpers"].as_array().unwrap().is_empty(), "update checks don't register helpers");
        assert_eq!(c.state.lock().unwrap().agent(HELPER, "h1").update.as_deref(), Some("99.0.0"));

        let mut conn = Cursor::new(Vec::new());
        c.update_fetch(&mut conn, HELPER, "99.0.0", &build.target).unwrap();
        conn.set_position(0);
        let mut got = Vec::new();
        loop {
            match read_frame(&mut conn).unwrap() {
                CoordReply::UpdateData(chunk) if chunk.is_empty() => break,
                CoordReply::UpdateData(chunk) => got.extend(chunk),
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(got, data);

        let mut conn = Cursor::new(Vec::new());
        c.update_fetch(&mut conn, HELPER, "98.0.0", &build.target).unwrap();
        conn.set_position(0);
        assert!(matches!(read_frame(&mut conn).unwrap(), CoordReply::Rejected(_)));
        assert!(!agent_version().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn serves_packages() {
        let dir = temp_dir("packages");
        let c = coordinator(&dir, None);
        assert!(c.package(LINUX).is_none());
        fs::create_dir_all(c.download_dir()).unwrap();
        // Without a version in the name, nobody can tell whether it is newer.
        fs::write(c.download_dir().join(format!("corefarm-{LINUX}.tar.gz")), b"old").unwrap();
        assert!(c.package(LINUX).is_none());
        fs::remove_file(c.download_dir().join(format!("corefarm-{LINUX}.tar.gz"))).unwrap();
        fs::write(c.download_dir().join(format!("corefarm-v1.2.0-dev.3-{LINUX}.tar.gz")), b"new").unwrap();
        let (offer, _) = c.package("x86_64-unknown-linux-gnu").unwrap();
        assert_eq!((offer.version.as_str(), offer.size, offer.sha256), ("1.2.0-dev.3", 3, sha256_hex(b"new")));
        assert!(c.package("aarch64-unknown-linux-musl").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expands_home() {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        if let Some(home) = home {
            assert_eq!(expand_home(Path::new("~/u")), PathBuf::from(home).join("u"));
        }
        assert_eq!(expand_home(Path::new("/srv/u")), PathBuf::from("/srv/u"));
        assert_eq!(expand_home(Path::new("~other/u")), PathBuf::from("~other/u"));
        assert_eq!(
            default_dir(Path::new("/var/lib/corefarm/coordinator.json")),
            PathBuf::from("/var/lib/corefarm/updates")
        );
    }

    #[test]
    fn parses_queries_and_cli() {
        assert_eq!(query("target=x86_64-pc-windows-msvc&program=corefarmd", "program").as_deref(), Some("corefarmd"));
        assert_eq!(query("target=a%2Db", "target").as_deref(), Some("a-b"));
        assert_eq!(query("target=", "target"), None);
        let a = parse_cli(["add", "f", "--version", "1.0.0", "--update-dir", "d"].map(String::from).to_vec()).unwrap();
        assert_eq!(
            (a.command.as_deref(), a.file, a.version.as_deref()),
            (Some("add"), Some(PathBuf::from("f")), Some("1.0.0"))
        );
        assert!(parse_cli(vec!["add".into(), "--bogus".into()]).is_err());
        assert!(parse_cli(["add", "a", "b"].map(String::from).to_vec()).is_err());
    }
}
