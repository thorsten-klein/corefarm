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
const MAX_REASON: usize = 400;

/// Why the current job runs locally after trying the farm.
static FALLBACK: Mutex<Option<String>> = Mutex::new(None);

/// When this wrapper started (ms since the epoch), for the build's peak
/// concurrency.
static STARTED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Notes the job's start; call early in the wrapper.
pub fn mark_start() {
    STARTED.get_or_init(now_ms);
}

/// Reason recorded for `Other` commands started by a ccache launcher.
const CCACHE: &str = "ccache";

/// Whether the parent process is ccache or sccache: a compiler launcher whose
/// own preprocessing runs show up as extra compiler calls.
#[cfg(target_os = "linux")]
fn launched_by_ccache() -> bool {
    let ppid = std::os::unix::process::parent_id();
    std::fs::read_to_string(format!("/proc/{ppid}/comm")).is_ok_and(|c| matches!(c.trim(), "ccache" | "sccache"))
}

#[cfg(not(target_os = "linux"))]
fn launched_by_ccache() -> bool {
    false
}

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
    let reason = match reason {
        None if kind == Kind::Other && launched_by_ccache() => CCACHE,
        r => r.unwrap_or(""),
    };
    let reason: String = reason.chars().map(|c| if c.is_control() { ' ' } else { c }).take(MAX_REASON).collect();
    let end = now_ms();
    let start = STARTED.get().copied().unwrap_or(end);
    let line = format!("{}\t{reason}\t{start}\t{end}\n", kind.as_str());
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
    /// `Other` commands started by a ccache launcher.
    pub ccache: usize,
    /// Most frequent first.
    pub reasons: Vec<(String, usize)>,
    /// Most jobs (not counting other commands) running at the same time.
    pub peak: usize,
}

/// Slots corefarmd offered when the build started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capacity {
    pub local: u32,
    pub remote: u32,
}

/// What `corefarm run` knows about the build, for hints.
#[derive(Debug, Default)]
pub struct Context {
    pub capacity: Option<Capacity>,
    /// The intercept list.
    pub intercepted: Vec<String>,
}

/// Most intervals overlapping at one instant. An interval ending when
/// another starts doesn't overlap it.
fn peak(intervals: &[(u64, u64)]) -> usize {
    let mut events: Vec<(u64, i32)> = intervals.iter().flat_map(|&(s, e)| [(s, 1), (e.max(s), -1)]).collect();
    events.sort_unstable();
    let (mut cur, mut max) = (0i32, 0i32);
    for (_, d) in events {
        cur += d;
        max = max.max(cur);
    }
    max as usize
}

fn interval(fields: &[&str]) -> Option<(u64, u64)> {
    Some((fields.first()?.parse().ok()?, fields.get(1)?.parse().ok()?))
}

impl Summary {
    pub fn parse(text: &str) -> Summary {
        let mut s = Summary::default();
        let mut reasons: HashMap<&str, usize> = HashMap::new();
        let mut intervals = Vec::new();
        for line in text.lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            let (kind, reason) = (fields[0], fields.get(1).copied().unwrap_or(""));
            let kind = Kind::parse(kind);
            if let Some(iv) =
                interval(&fields[fields.len().min(2)..]).filter(|_| kind.is_some_and(|k| k != Kind::Other))
            {
                intervals.push(iv);
            }
            match kind {
                Some(Kind::Remote) => s.remote += 1,
                Some(Kind::Local) => s.local += 1,
                Some(Kind::Cached) => s.cached += 1,
                Some(Kind::Fallback) => {
                    s.fallback += 1;
                    *reasons.entry(reason).or_default() += 1;
                }
                Some(Kind::Other) => {
                    s.other += 1;
                    s.ccache += usize::from(reason == CCACHE);
                }
                None => {}
            }
        }
        s.peak = peak(&intervals);
        let mut reasons: Vec<(String, usize)> = reasons.into_iter().map(|(r, n)| (r.to_owned(), n)).collect();
        reasons.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        s.reasons = reasons;
        s
    }

    fn jobs(&self) -> usize {
        self.remote + self.local + self.cached + self.fallback
    }

    #[cfg(test)]
    pub fn render(&self, wall: Duration) -> String {
        self.render_with(wall, &Context::default())
    }

    pub fn render_with(&self, wall: Duration, ctx: &Context) -> String {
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
            let _ = write!(
                out,
                "; {} other compiler calls ran locally (linking, preprocessing, compiler checks)",
                self.other
            );
        }
        if !self.reasons.is_empty() {
            let top: Vec<String> = self.reasons.iter().take(3).map(|(r, n)| format!("{n}x {r}")).collect();
            let _ = write!(out, "\n[corefarm] top fallback reasons: {}", top.join("; "));
        }
        for hint in self.hints(ctx) {
            let _ = write!(out, "\n[corefarm] hint: {hint}");
        }
        out
    }

    /// Advice for builds that didn't use the farm well.
    fn hints(&self, ctx: &Context) -> Vec<String> {
        let mut out = Vec::new();
        if self.jobs() == 0 && self.other == 0 {
            out.push(format!(
                "no compiler calls were intercepted (nothing to rebuild?). Intercepted: {}. Add other \
                 compilers with --intercept @compilers,NAME; statically linked build tools can't be intercepted",
                describe_intercepts(&ctx.intercepted)
            ));
        }
        if let Some(cap) = ctx.capacity.filter(|c| c.remote > 0) {
            let local = cap.local as usize;
            if self.peak > 0 && self.peak <= local && self.jobs() > self.peak {
                let n = cap.local + cap.remote;
                out.push(format!(
                    "never more than {} jobs ran at once, so the {} helper slots stayed idle; \
                     build with -j {n} (make -j{n}, ninja -j {n}, cmake --build . --parallel {n})",
                    self.peak, cap.remote
                ));
            }
        }
        if self.ccache > 0 {
            out.push(format!(
                "{} calls came from a ccache launcher, which preprocesses locally. corefarm has its own \
                 result cache ([cache] enabled = true); drop the launcher (e.g. CMAKE_C_COMPILER_LAUNCHER) to use it",
                self.ccache
            ));
        }
        out
    }
}

/// The intercept list for humans: `@compilers` spelled out.
fn describe_intercepts(names: &[String]) -> String {
    let list: Vec<&str> =
        names
            .iter()
            .map(|n| {
                if n == crate::run::ALL_COMPILERS { "cc, gcc, g++, clang, ... and *-gcc, *-g++, gcc-N, ..." } else { n }
            })
            .collect();
    list.join(", ")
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
    fn peak_and_parallelism_hint() {
        let s = Summary::parse("local\t\t0\t10\nlocal\t\t5\t20\nremote\t\t20\t30\nlocal\t\t21\t25\nother\t\t0\t99\n");
        assert_eq!(s.peak, 2);
        let ctx = Context { capacity: Some(Capacity { local: 2, remote: 6 }), intercepted: vec![] };
        let text = s.render_with(Duration::from_secs(1), &ctx);
        assert!(text.contains("never more than 2 jobs ran at once"), "{text}");
        assert!(text.contains("-j 8"), "{text}");
        let ctx = Context { capacity: Some(Capacity { local: 2, remote: 0 }), intercepted: vec![] };
        assert!(!s.render_with(Duration::from_secs(1), &ctx).contains("hint"));
    }

    #[test]
    fn zero_jobs_and_ccache_hints() {
        let ctx = Context { capacity: None, intercepted: vec!["@compilers".into(), "protoc".into()] };
        let text = Summary::default().render_with(Duration::from_secs(1), &ctx);
        assert!(text.contains("no compiler calls were intercepted"), "{text}");
        assert!(text.contains("*-gcc"), "{text}");
        assert!(text.contains("protoc"), "{text}");
        let s = Summary::parse("other\tccache\t1\t2\nremote\t\t1\t2\n");
        assert_eq!(s.ccache, 1);
        let text = s.render_with(Duration::from_secs(1), &ctx);
        assert!(text.contains("ccache launcher"), "{text}");
        assert!(!text.contains("no compiler calls"), "{text}");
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
