//! Automatic updates through the coordinator: what helpers and initiator
//! daemons ("agents") tell the coordinator about their build, what it offers
//! them, and the pieces both sides need to agree on (versions, target
//! triples, SHA-256 checksums).
//!
//! ```text
//! agent       -> coordinator  UpdateCheck{build, want}   -> Update(Option<UpdateOffer>)
//! agent       -> coordinator  UpdateFetch{program, version, target}
//! coordinator -> agent        UpdateData(chunk) ... UpdateData(empty)   (or Rejected)
//! ```
//!
//! Each conversation uses its own connection. The coordinator answers these
//! requests whatever [`crate::PROTOCOL_VERSION`] the agent speaks, so an agent
//! too old to register can still update itself; their encoding must never
//! change.

use std::cmp::Ordering;
use std::fmt;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Program names of the agents that update themselves.
pub const HELPER: &str = "corefarm-helper";
pub const DAEMON: &str = "corefarmd";
/// Not a program: the release archive for one system, for `corefarm upgrade`.
pub const PACKAGE: &str = "package";
/// All programs of a release.
pub const PROGRAMS: [&str; 4] = ["corefarm", "corefarmd", "corefarm-helper", "corefarm-coordinator"];

/// For tests only: the version an agent reports instead of its own.
pub const VERSION_OVERRIDE_ENV: &str = "COREFARM_VERSION_OVERRIDE";

/// Size of one `UpdateData` chunk.
pub const CHUNK: usize = 1 << 20;

/// What an agent runs, sent with `UpdateCheck`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AgentBuild {
    /// [`HELPER`], [`DAEMON`] or [`PACKAGE`].
    pub program: String,
    /// The name the agent registers with (helper name, `user@host`).
    pub name: String,
    pub version: String,
    /// Rust target triple the agent was built for, e.g. `x86_64-unknown-linux-musl`.
    pub target: String,
}

impl AgentBuild {
    pub fn current(program: &str, name: &str) -> AgentBuild {
        AgentBuild {
            program: program.to_owned(),
            name: name.to_owned(),
            version: agent_version(),
            target: current_target(),
        }
    }
}

/// A build the coordinator has for an agent.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct UpdateOffer {
    pub version: String,
    /// Hex SHA-256 of the program file.
    pub sha256: String,
    pub size: u64,
    /// Pinned by an administrator: install it even if it is older (rollback).
    pub pinned: bool,
}

impl UpdateOffer {
    /// Whether an agent running `current` should install this offer: a newer
    /// version, or any other version when pinned.
    pub fn applies_to(&self, current: &str) -> bool {
        match (Version::parse(&self.version), Version::parse(current)) {
            (Some(offered), Some(running)) if self.pinned => offered != running,
            (Some(offered), Some(running)) => offered > running,
            // Unparsable versions are never offered by the coordinator; an
            // agent with a strange version only takes pinned builds.
            (Some(_), None) => self.pinned,
            (None, _) => false,
        }
    }
}

/// The version this program reports: [`crate::VERSION`], unless
/// [`VERSION_OVERRIDE_ENV`] is set (tests).
pub fn agent_version() -> String {
    std::env::var(VERSION_OVERRIDE_ENV).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| crate::VERSION.to_owned())
}

/// Target triple of this build, in the spelling release archives use.
pub fn current_target() -> String {
    let arch = std::env::consts::ARCH;
    let rest = if cfg!(target_os = "windows") {
        if cfg!(target_env = "gnu") { "pc-windows-gnu" } else { "pc-windows-msvc" }
    } else if cfg!(target_os = "macos") {
        "apple-darwin"
    } else if cfg!(target_os = "linux") {
        if cfg!(target_env = "musl") { "unknown-linux-musl" } else { "unknown-linux-gnu" }
    } else {
        return format!("{arch}-unknown-{}", std::env::consts::OS);
    };
    format!("{arch}-{rest}")
}

/// File name of `program` on `target`: `corefarm-helper.exe` on Windows.
pub fn binary_name(program: &str, target: &str) -> String {
    if target.contains("windows") { format!("{program}.exe") } else { program.to_owned() }
}

/// How well a build for `artifact` fits an agent built for `agent`:
/// `Some(2)` same target, `Some(1)` usable (a static musl build for a glibc
/// Linux agent of the same architecture), `None` not at all.
pub fn target_fit(artifact: &str, agent: &str) -> Option<u8> {
    let (a, b) = (crate::normalize_triple(artifact), crate::normalize_triple(agent));
    if a == b {
        return Some(2);
    }
    let musl_for_gnu = a.ends_with("-linux-musl")
        && b.ends_with("-linux-gnu")
        && a.trim_end_matches("-linux-musl") == b.trim_end_matches("-linux-gnu");
    musl_for_gnu.then_some(1)
}

// ---------------------------------------------------------------------------
// Versions
// ---------------------------------------------------------------------------

/// A semantic version (`1.2.3`, `1.2.3-rc.1`; a leading `v` and build
/// metadata are accepted and ignored), ordered by semver precedence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pre: Vec<Ident>,
}

/// A pre-release identifier. Numeric ones sort before alphanumeric ones.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Ident {
    Num(u64),
    Alpha(String),
}

impl Version {
    pub fn parse(s: &str) -> Option<Version> {
        let s = s.trim();
        let s = s.strip_prefix('v').unwrap_or(s);
        let s = s.split_once('+').map_or(s, |(v, _build)| v);
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (s, None),
        };
        let mut nums = core.split('.').map(number);
        let (major, minor, patch) = (nums.next()??, nums.next()??, nums.next()??);
        if nums.next().is_some() {
            return None;
        }
        let pre = match pre {
            Some(p) => p.split('.').map(ident).collect::<Option<Vec<_>>>()?,
            None => Vec::new(),
        };
        Some(Version { major, minor, patch, pre })
    }
}

/// A numeric version part: digits only, no leading zeros.
fn number(s: &str) -> Option<u64> {
    let digits = !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits || (s.len() > 1 && s.starts_with('0')) {
        return None;
    }
    s.parse().ok()
}

fn ident(s: &str) -> Option<Ident> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return None;
    }
    Some(number(s).map_or_else(|| Ident::Alpha(s.to_owned()), Ident::Num))
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        let core = (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch));
        core.then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
            // A release is newer than its pre-releases.
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => self.pre.cmp(&other.pre),
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        for (i, p) in self.pre.iter().enumerate() {
            f.write_str(if i == 0 { "-" } else { "." })?;
            match p {
                Ident::Num(n) => write!(f, "{n}")?,
                Ident::Alpha(s) => f.write_str(s)?,
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Checksums
// ---------------------------------------------------------------------------

/// Incremental SHA-256.
pub struct Sha256(ring::digest::Context);

impl Default for Sha256 {
    fn default() -> Self {
        Sha256(ring::digest::Context::new(&ring::digest::SHA256))
    }
}

impl Sha256 {
    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    /// Lowercase hex digest.
    pub fn finish(self) -> String {
        self.0.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::default();
    h.update(data);
    h.finish()
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut h = Sha256::default();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).with_context(|| format!("read {}", path.display()))?;
        if n == 0 {
            return Ok(h.finish());
        }
        h.update(&buf[..n]);
    }
}

/// Checks a downloaded file against an offer.
pub fn verify(size: u64, sha256: &str, offer: &UpdateOffer) -> Result<()> {
    if size != offer.size {
        bail!("size mismatch: got {size} bytes, expected {}", offer.size);
    }
    if !sha256.eq_ignore_ascii_case(&offer.sha256) {
        bail!("checksum mismatch: got {sha256}, expected {}", offer.sha256);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CoordReply, CoordRequest, write_frame};

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap_or_else(|| panic!("{s} should parse"))
    }

    #[test]
    fn parses_versions() {
        assert_eq!(v("1.2.3").to_string(), "1.2.3");
        assert_eq!(v("v0.2.0").to_string(), "0.2.0");
        assert_eq!(v("1.0.0-rc.1+build.5").to_string(), "1.0.0-rc.1");
        assert_eq!(v(" 2.0.0-alpha-1 ").to_string(), "2.0.0-alpha-1");
        for bad in ["", "1", "1.2", "1.2.3.4", "01.2.3", "1.2.x", "1.2.3-", "1.2.3-a..b", "1.2.3-ä", "latest"] {
            assert!(Version::parse(bad).is_none(), "{bad:?} should not parse");
        }
    }

    #[test]
    fn orders_by_semver_precedence() {
        // From the semver specification, in ascending order.
        let chain = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
            "1.0.1",
            "1.1.0",
            "1.10.0",
            "2.0.0",
        ];
        for pair in chain.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{} < {}", pair[0], pair[1]);
        }
        assert_eq!(v("v1.0.0+a").cmp(&v("1.0.0+b")), Ordering::Equal);
    }

    #[test]
    fn offers_apply_when_newer_or_pinned() {
        let offer =
            |version: &str, pinned| UpdateOffer { version: version.into(), sha256: String::new(), size: 0, pinned };
        assert!(offer("0.2.0", false).applies_to("0.1.0"));
        assert!(!offer("0.1.0", false).applies_to("0.1.0"));
        assert!(!offer("0.1.0", false).applies_to("0.2.0"));
        assert!(!offer("0.2.0-rc.1", false).applies_to("0.2.0"));
        // Pinned: a rollback, but never a reinstall of the same version.
        assert!(offer("0.1.0", true).applies_to("0.2.0"));
        assert!(!offer("v0.2.0", true).applies_to("0.2.0"));
        assert!(!offer("garbage", true).applies_to("0.2.0"));
        assert!(offer("0.2.0", true).applies_to("dev"));
        assert!(!offer("0.2.0", false).applies_to("dev"));
    }

    #[test]
    fn targets_fit() {
        assert_eq!(target_fit("x86_64-unknown-linux-musl", "x86_64-unknown-linux-musl"), Some(2));
        assert_eq!(target_fit("x86_64-unknown-linux-gnu", "x86_64-linux-gnu"), Some(2));
        assert_eq!(target_fit("x86_64-unknown-linux-musl", "x86_64-unknown-linux-gnu"), Some(1));
        assert_eq!(target_fit("x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"), None);
        assert_eq!(target_fit("aarch64-unknown-linux-musl", "x86_64-unknown-linux-gnu"), None);
        assert_eq!(target_fit("x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu"), None);
        assert_eq!(binary_name("corefarm-helper", "x86_64-pc-windows-msvc"), "corefarm-helper.exe");
        assert_eq!(binary_name("corefarmd", "aarch64-unknown-linux-musl"), "corefarmd");
        let me = current_target();
        assert_eq!(target_fit(&me, &me), Some(2));
        assert!(me.starts_with(std::env::consts::ARCH));
    }

    #[test]
    fn sha256_known_values() {
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        let mut h = Sha256::default();
        h.update(b"ab");
        h.update(b"c");
        assert_eq!(h.finish(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let offer =
            UpdateOffer { version: "1.0.0".into(), sha256: sha256_hex(b"abc").to_uppercase(), size: 3, pinned: false };
        assert!(verify(3, &sha256_hex(b"abc"), &offer).is_ok());
        assert!(verify(4, &sha256_hex(b"abc"), &offer).unwrap_err().to_string().contains("size"));
        assert!(verify(3, &sha256_hex(b"abd"), &offer).unwrap_err().to_string().contains("checksum"));
    }

    #[test]
    fn sha256_of_file() {
        let p = std::env::temp_dir().join(format!("corefarm-sha-test-{}", std::process::id()));
        std::fs::write(&p, vec![7u8; 200_000]).unwrap();
        assert_eq!(sha256_file(&p).unwrap(), sha256_hex(&[7u8; 200_000]));
        let _ = std::fs::remove_file(&p);
        assert!(sha256_file(&p).is_err());
    }

    /// The update requests are answered across protocol versions, so their
    /// variant tags must never move.
    #[test]
    fn update_messages_keep_their_tags() {
        let tag = |buf: &[u8]| u32::from_le_bytes(buf[4..8].try_into().unwrap());
        let mut buf = Vec::new();
        let build = AgentBuild::current(HELPER, "h");
        write_frame(&mut buf, &CoordRequest::UpdateCheck { build, want: None }).unwrap();
        assert_eq!(tag(&buf), 7);
        buf.clear();
        let fetch = CoordRequest::UpdateFetch { program: HELPER.into(), version: "1.0.0".into(), target: "t".into() };
        write_frame(&mut buf, &fetch).unwrap();
        assert_eq!(tag(&buf), 8);
        buf.clear();
        write_frame(&mut buf, &CoordReply::Update(None)).unwrap();
        assert_eq!(tag(&buf), 4);
        buf.clear();
        write_frame(&mut buf, &CoordReply::UpdateData(vec![1])).unwrap();
        assert_eq!(tag(&buf), 5);
        buf.clear();
        write_frame(&mut buf, &CoordReply::UpdateNow).unwrap();
        assert_eq!(tag(&buf), 6);
    }
}
