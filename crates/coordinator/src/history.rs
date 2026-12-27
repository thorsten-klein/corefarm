//! Bounded JSON Lines files next to the state file: build history,
//! utilization samples and the audit log survive restarts.
//!
//! Each log holds at most `cap` lines in its current file. When full, the
//! file becomes `<name>.1` (replacing an older one) and a new file starts, so
//! disk use stays below two times `cap` lines and reading back the last `cap`
//! entries needs at most two files.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde::de::DeserializeOwned;

pub struct Jsonl {
    path: PathBuf,
    cap: usize,
    lines: usize,
    file: Option<File>,
}

impl Jsonl {
    /// Opens (or creates on first write) `path`, holding at most `cap` lines.
    pub fn open(path: PathBuf, cap: usize) -> Jsonl {
        let lines = File::open(&path).map(|f| BufReader::new(f).lines().count()).unwrap_or(0);
        Jsonl { path, cap: cap.max(1), lines, file: None }
    }

    fn rotated(path: &Path) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(".1");
        PathBuf::from(name)
    }

    /// Appends one entry. Errors are returned for logging; history is not
    /// worth failing a request for.
    pub fn append(&mut self, value: &impl Serialize) -> anyhow::Result<()> {
        if self.lines >= self.cap {
            self.file = None;
            std::fs::rename(&self.path, Self::rotated(&self.path))?;
            self.lines = 0;
        }
        if self.file.is_none() {
            if let Some(dir) = self.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            self.file = Some(OpenOptions::new().create(true).append(true).open(&self.path)?);
        }
        let mut line = serde_json::to_vec(value)?;
        line.push(b'\n');
        self.file.as_mut().expect("opened above").write_all(&line)?;
        self.lines += 1;
        Ok(())
    }

    /// The last `cap` entries of `path` (and its rotated file), oldest first.
    /// Lines that don't parse (a torn last line after a crash, say) are skipped.
    pub fn load<T: DeserializeOwned>(path: &Path, cap: usize) -> Vec<T> {
        let mut out: Vec<T> = Vec::new();
        for p in [Self::rotated(path), path.to_owned()] {
            let Ok(f) = File::open(&p) else { continue };
            out.extend(BufReader::new(f).lines().map_while(Result::ok).filter_map(|l| serde_json::from_str(&l).ok()));
        }
        let skip = out.len().saturating_sub(cap);
        out.drain(..skip);
        out
    }
}

/// `coordinator.json` -> `coordinator-<what>.jsonl` in the same directory.
pub fn sibling(state: &Path, what: &str) -> PathBuf {
    let stem = state.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "coordinator".into());
    state.with_file_name(format!("{stem}-{what}.jsonl"))
}

/// One CSV field, quoted when needed (RFC 4180). Fields starting with a
/// formula character get a leading quote so spreadsheets don't evaluate
/// job labels as formulas.
pub fn csv_field(s: &str) -> String {
    let s = if s.starts_with(['=', '+', '-', '@']) { format!("'{s}") } else { s.to_owned() };
    if s.contains([',', '"', '\n', '\r']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s }
}

pub fn csv_row(fields: &[String]) -> String {
    let mut row = fields.iter().map(|f| csv_field(f)).collect::<Vec<_>>().join(",");
    row.push_str("\r\n");
    row
}

/// Averages `values` into at most `max` buckets, keeping the time series'
/// shape for a chart without sending every sample.
pub fn downsample<T: Clone>(values: &[T], max: usize, merge: impl Fn(&[T]) -> T) -> Vec<T> {
    if values.len() <= max || max == 0 {
        return values.to_vec();
    }
    let per = values.len().div_ceil(max);
    values.chunks(per).map(merge).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_keeps_the_last_entries() {
        let dir = std::env::temp_dir().join(format!("corefarm-jsonl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("x-jobs.jsonl");
        let mut log = Jsonl::open(path.clone(), 3);
        for i in 0..8u32 {
            log.append(&i).unwrap();
        }
        // 0..2 in an old rotation (gone), 3..5 in `.1`, 6..7 current.
        assert_eq!(Jsonl::load::<u32>(&path, 3), [5, 6, 7]);
        assert_eq!(Jsonl::load::<u32>(&path, 100), [3, 4, 5, 6, 7]);
        // Reopening counts the lines already there.
        let mut log = Jsonl::open(path.clone(), 3);
        log.append(&8u32).unwrap();
        log.append(&9u32).unwrap();
        assert_eq!(Jsonl::load::<u32>(&path, 100), [6, 7, 8, 9]);
        // A torn line is skipped.
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"{\"bro").unwrap();
        assert_eq!(Jsonl::load::<u32>(&path, 100), [6, 7, 8, 9]);
        assert!(Jsonl::load::<u32>(&dir.join("missing"), 5).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_and_csv() {
        assert_eq!(sibling(Path::new("/s/coordinator.json"), "jobs"), Path::new("/s/coordinator-jobs.jsonl"));
        assert_eq!(csv_field("a.c"), "a.c");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_field("=cmd()"), "'=cmd()");
        assert_eq!(csv_row(&["1".into(), "x y".into()]), "1,x y\r\n");
    }

    #[test]
    fn downsampling() {
        let v: Vec<u32> = (0..10).collect();
        assert_eq!(downsample(&v, 20, |c| c[0]), v);
        assert_eq!(downsample(&v, 5, |c| c.iter().sum::<u32>() / c.len() as u32), [0, 2, 4, 6, 8]);
    }
}
