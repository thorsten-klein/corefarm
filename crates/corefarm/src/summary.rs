//! The summary `corefarm run` prints when the build ends.
//!
//! Every wrapper started by the build appends one line about its job to a
//! file named in [`FILE_ENV`]. Counting in the wrappers rather than asking
//! `corefarmd` keeps the summary right when the daemon isn't running, when
//! several builds share one daemon, and for jobs that never reach it.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// Where wrappers record their jobs; set by `corefarm run`.
pub const FILE_ENV: &str = "COREFARM_SUMMARY_FILE";
const MAX_REASON: usize = 160;

/// Why the current job runs locally after trying the farm.
static FALLBACK: Mutex<Option<String>> = Mutex::new(None);

pub fn note_fallback(reason: &str) {
    *FALLBACK.lock().unwrap() = Some(reason.to_owned());
}

pub fn take_fallback() -> Option<String> {
    FALLBACK.lock().unwrap().take()
}

/// How one job ran, as counted in the summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Remote,
    /// On a local slot of `corefarmd`.
    Local,
    Cached,
    Fallback,
    /// Not a job corefarm can distribute (linking, compiler probes).
    Other,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Remote => "remote",
            Kind::Local => "local",
            Kind::Cached => "cached",
            Kind::Fallback => "fallback",
            Kind::Other => "other",
        }
    }

    fn parse(s: &str) -> Option<Kind> {
        [Kind::Remote, Kind::Local, Kind::Cached, Kind::Fallback, Kind::Other].into_iter().find(|k| k.as_str() == s)
    }
}

/// Appends this job to the build's summary file, if there is one. One short
/// `write` with `O_APPEND`, so lines of parallel jobs don't mix.
pub fn record(kind: Kind, reason: Option<&str>) {
    let Some(path) = std::env::var_os(FILE_ENV).filter(|p| !p.is_empty()) else { return };
    let reason: String =
        reason.unwrap_or("").chars().map(|c| if c.is_control() { ' ' } else { c }).take(MAX_REASON).collect();
    let line = format!("{}\t{reason}\n", kind.as_str());
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Summary {
    pub remote: usize,
    pub local: usize,
    pub cached: usize,
    pub fallback: usize,
    pub other: usize,
    /// Most frequent first.
    pub reasons: Vec<(String, usize)>,
}

impl Summary {
    pub fn parse(text: &str) -> Summary {
        let mut s = Summary::default();
        let mut reasons: HashMap<&str, usize> = HashMap::new();
        for line in text.lines() {
            let (kind, reason) = line.split_once('\t').unwrap_or((line, ""));
            match Kind::parse(kind) {
                Some(Kind::Remote) => s.remote += 1,
                Some(Kind::Local) => s.local += 1,
                Some(Kind::Cached) => s.cached += 1,
                Some(Kind::Fallback) => {
                    s.fallback += 1;
                    *reasons.entry(reason).or_default() += 1;
                }
                Some(Kind::Other) => s.other += 1,
                None => {}
            }
        }
        let mut reasons: Vec<(String, usize)> = reasons.into_iter().map(|(r, n)| (r.to_owned(), n)).collect();
        reasons.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        s.reasons = reasons;
        s
    }

    fn jobs(&self) -> usize {
        self.remote + self.local + self.cached + self.fallback
    }

    pub fn render(&self, wall: Duration) -> String {
        let jobs = self.jobs();
        let mut out = format!(
            "[corefarm] build finished in {}: {jobs} jobs ({} remote, {} local, {} cached, {} fallback)",
            fmt_duration(wall),
            self.remote,
            self.local,
            self.cached,
            self.fallback
        );
        if jobs > 0 {
            let _ = write!(out, ", cache hits {:.0} %", 100.0 * self.cached as f64 / jobs as f64);
        }
        if self.other > 0 {
            let _ = write!(out, "; {} other commands ran locally", self.other);
        }
        if !self.reasons.is_empty() {
            let top: Vec<String> = self.reasons.iter().take(3).map(|(r, n)| format!("{n}x {r}")).collect();
            let _ = write!(out, "\n[corefarm] top fallback reasons: {}", top.join("; "));
        }
        out
    }
}

fn fmt_duration(d: Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 60.0 { format!("{secs:.1} s") } else { format!("{} min {:02} s", d.as_secs() / 60, d.as_secs() % 60) }
}

/// The summary file of one `corefarm run`, removed when dropped.
pub struct SummaryFile(PathBuf);

impl SummaryFile {
    /// `None` when `COREFARM_SUMMARY=0` or the file can't be created.
    pub fn create() -> Option<SummaryFile> {
        if std::env::var("COREFARM_SUMMARY").is_ok_and(|v| v == "0") {
            return None;
        }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!("corefarm-summary-{}-{nanos}.tsv", std::process::id()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        opts.open(&path).ok()?;
        Some(SummaryFile(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn summary(&self) -> Summary {
        Summary::parse(&std::fs::read_to_string(&self.0).unwrap_or_default())
    }
}

impl Drop for SummaryFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_reasons() {
        let s = Summary::parse(
            "remote\t\nremote\t\nlocal\t\ncached\t\nfallback\th:1 rejected job: busy\n\
             fallback\th:1 rejected job: busy\nfallback\tno corefarmd\nother\t\ngarbage\n",
        );
        assert_eq!((s.remote, s.local, s.cached, s.fallback, s.other), (2, 1, 1, 3, 1));
        assert_eq!(s.reasons[0], ("h:1 rejected job: busy".to_string(), 2));
        let text = s.render(Duration::from_millis(12_340));
        assert!(text.contains("12.3 s: 7 jobs (2 remote, 1 local, 1 cached, 3 fallback), cache hits 14 %"), "{text}");
        assert!(text.contains("top fallback reasons: 2x h:1 rejected job: busy; 1x no corefarmd"), "{text}");
        assert!(!Summary::default().render(Duration::from_secs(75)).contains("cache hits"));
        assert!(Summary::default().render(Duration::from_secs(75)).contains("1 min 15 s"));
    }

    #[test]
    fn file_roundtrip() {
        let f = SummaryFile::create().unwrap();
        // SAFETY: the test doesn't spawn threads that read the environment.
        unsafe { std::env::set_var(FILE_ENV, f.path()) };
        record(Kind::Remote, None);
        record(Kind::Fallback, Some("bad\nnews"));
        unsafe { std::env::remove_var(FILE_ENV) };
        let s = f.summary();
        assert_eq!((s.remote, s.fallback), (1, 1));
        assert_eq!(s.reasons[0].0, "bad news");
        let path = f.path().to_owned();
        drop(f);
        assert!(!path.exists());
    }
}
