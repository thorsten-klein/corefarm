//! Content-addressed blob store on the helper's disk.
//!
//! Files fetched from initiators are stored under their BLAKE3 hash, so a
//! compiler binary or system header is transferred once per helper, not once
//! per job. Blobs are immutable; eviction removes the least recently used ones
//! once the store exceeds its size limit.
//!
//! PATENT BOUNDARY (US 11,687,362 B2 / EP 4327213 A1): This store caches raw
//! input file/block content for network deduplication only. Do not repurpose
//! it to cache and reuse task outputs identified via OS-call, FUSE, or
//! overlayfs monitoring.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use corefarm_proto::{Digest, digest, digest_hex};

pub struct Cas {
    dir: PathBuf,
    max_bytes: u64,
    /// Approximate size of the store, refreshed on every eviction scan.
    approx_bytes: AtomicU64,
    evicting: Mutex<()>,
    /// Blobs some job is fetching right now, so parallel jobs needing the
    /// same file wait for one transfer instead of starting their own.
    fetching: Mutex<HashSet<Digest>>,
    fetched: Condvar,
}

/// Claim on fetching one blob; see [`Cas::claim`].
pub struct Claim<'a> {
    cas: &'a Cas,
    digest: Digest,
}

/// Result of [`Cas::try_claim`].
pub enum TryClaim<'a> {
    Stored(PathBuf),
    Claimed(Claim<'a>),
    Busy,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.cas.fetching.lock().unwrap().remove(&self.digest);
        self.cas.fetched.notify_all();
    }
}

impl Cas {
    pub fn open(dir: PathBuf, max_bytes: u64) -> Result<Self> {
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let cas = Cas {
            dir,
            max_bytes,
            approx_bytes: AtomicU64::new(0),
            evicting: Mutex::new(()),
            fetching: Mutex::default(),
            fetched: Condvar::new(),
        };
        cas.evict()?;
        Ok(cas)
    }

    fn path_of(&self, d: &Digest) -> PathBuf {
        let hex = digest_hex(d);
        self.dir.join(&hex[..2]).join(&hex)
    }

    /// Path of a stored blob, marking it as recently used.
    pub fn get(&self, d: &Digest) -> Option<PathBuf> {
        let path = self.path_of(d);
        // futimens with explicit times only needs ownership, not write access.
        let f = fs::File::open(&path).ok()?;
        let _ = f.set_modified(SystemTime::now());
        Some(path)
    }

    /// Returns the stored blob, or a claim to fetch it. While another caller
    /// holds the claim for the same digest, this waits for it to finish.
    pub fn claim(&self, d: &Digest) -> std::result::Result<PathBuf, Claim<'_>> {
        let mut fetching = self.fetching.lock().unwrap();
        loop {
            if let Some(p) = self.get(d) {
                return Ok(p);
            }
            if fetching.insert(*d) {
                return Err(Claim { cas: self, digest: *d });
            }
            fetching = self.fetched.wait(fetching).unwrap();
        }
    }

    /// Like [`Cas::claim`], but never waits: `Busy` when another caller is
    /// fetching the blob. A job fetching several blocks takes what it can
    /// and waits for the rest only after releasing its own claims, so two
    /// jobs claiming overlapping sets can't wait on each other.
    pub fn try_claim(&self, d: &Digest) -> TryClaim<'_> {
        let mut fetching = self.fetching.lock().unwrap();
        if let Some(p) = self.get(d) {
            return TryClaim::Stored(p);
        }
        if fetching.insert(*d) { TryClaim::Claimed(Claim { cas: self, digest: *d }) } else { TryClaim::Busy }
    }

    /// Stores `data`, verifying it against `expected` when given.
    pub fn put(&self, data: &[u8], expected: Option<&Digest>) -> Result<(Digest, PathBuf)> {
        let d = digest(data);
        if let Some(e) = expected {
            if *e != d {
                bail!("content hash mismatch: expected {}, got {}", digest_hex(e), digest_hex(&d));
            }
        }
        let path = self.path_of(&d);
        if path.exists() {
            return Ok((d, path));
        }
        let parent = path.parent().expect("blob path has a parent");
        fs::create_dir_all(parent)?;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let tmp = parent.join(format!(".tmp-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let mut f = fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(data)?;
        drop(f);
        // Read-only: sandboxed processes see these bytes as the initiator's files.
        let mut perm = fs::metadata(&tmp)?.permissions();
        perm.set_readonly(true);
        fs::set_permissions(&tmp, perm)?;
        fs::rename(&tmp, &path)?;

        let total = self.approx_bytes.fetch_add(data.len() as u64, Ordering::Relaxed) + data.len() as u64;
        if total > self.max_bytes {
            self.evict()?;
        }
        Ok((d, path))
    }

    /// Removes least recently used blobs until the store is at 80% of its limit.
    pub fn evict(&self) -> Result<()> {
        let Ok(_guard) = self.evicting.try_lock() else { return Ok(()) };
        let mut blobs = Vec::new();
        let mut total = 0u64;
        for sub in fs::read_dir(&self.dir)?.flatten() {
            let Ok(entries) = fs::read_dir(sub.path()) else { continue };
            for e in entries.flatten() {
                let Ok(m) = e.metadata() else { continue };
                if !m.is_file() {
                    continue;
                }
                total += m.len();
                blobs.push((m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len(), e.path()));
            }
        }
        if total > self.max_bytes {
            blobs.sort();
            let target = self.max_bytes / 10 * 8;
            for (_, len, path) in blobs {
                if total <= target {
                    break;
                }
                if fs::remove_file(&path).is_ok() {
                    total -= len;
                }
            }
        }
        self.approx_bytes.store(total, Ordering::Relaxed);
        Ok(())
    }

    #[cfg(test)]
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }
}

// Exec mode (the only user) is Linux-only; blobs are read-only files, which
// Windows refuses to delete.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("corefarm-cas-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn put_get_and_verify() {
        let dir = tmp("basic");
        let cas = Cas::open(dir.clone(), 1 << 30).unwrap();
        let (d, p) = cas.put(b"hello", None).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"hello");
        assert_eq!(cas.get(&d), Some(p.clone()));
        assert!(cas.get(&digest(b"other")).is_none());
        // Same content again: same path, no error.
        assert_eq!(cas.put(b"hello", Some(&d)).unwrap().1, p);
        // Wrong expected hash is rejected and not stored.
        assert!(cas.put(b"evil", Some(&d)).is_err());
        assert!(cas.get(&digest(b"evil")).is_none());
        let _ = fs::remove_dir_all(cas.dir());
    }

    #[test]
    fn parallel_claims_fetch_once() {
        let dir = std::env::temp_dir().join(format!("corefarm-cas-claim-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cas = Cas::open(dir.clone(), 1 << 20).unwrap();
        let d = digest(b"blob");
        let fetches = AtomicU64::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| match cas.claim(&d) {
                    Ok(_) => {}
                    Err(_claim) => {
                        fetches.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        cas.put(b"blob", Some(&d)).unwrap();
                    }
                });
            }
        });
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn try_claim_never_waits() {
        let cas = Cas::open(tmp("try"), 1 << 20).unwrap();
        let d = digest(b"x");
        let TryClaim::Claimed(claim) = cas.try_claim(&d) else { panic!("first caller claims") };
        assert!(matches!(cas.try_claim(&d), TryClaim::Busy));
        cas.put(b"x", Some(&d)).unwrap();
        drop(claim);
        assert!(matches!(cas.try_claim(&d), TryClaim::Stored(_)));
        let _ = fs::remove_dir_all(cas.dir());
    }

    #[test]
    fn evicts_least_recently_used() {
        let dir = tmp("evict");
        let cas = Cas::open(dir.clone(), 2500).unwrap();
        let (old, _) = cas.put(&[1u8; 1000], None).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (mid, _) = cas.put(&[2u8; 1000], None).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (new, _) = cas.put(&[3u8; 1000], None).unwrap(); // 3000 > 2500: evict down to 2000
        assert!(cas.get(&old).is_none(), "oldest blob should be evicted");
        assert!(cas.get(&mid).is_some());
        assert!(cas.get(&new).is_some());
        let _ = fs::remove_dir_all(&dir);
    }
}
