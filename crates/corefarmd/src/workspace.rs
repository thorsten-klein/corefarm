//! Which directory is a job's project: what its exec jobs may read and write.
//!
//! Walking up from the job's working directory, the first rule that matches
//! wins:
//!
//! 1. `COREFARM_PROJECT_ROOT` from the build's environment, if it contains
//!    the working directory;
//! 2. the nearest directory holding a `.corefarm-root` file;
//! 3. the nearest directory holding one of `[daemon] project_markers`;
//! 4. a multi-repository workspace (`[daemon] detect_workspace`, on by
//!    default), see [`Rules::workspace`];
//! 5. the nearest directory holding `.git`;
//! 6. the working directory itself.
//!
//! The home directory, its ancestors and `/` are never a project root.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Marks a project root explicitly; wins over everything but the environment.
pub const ROOT_MARKER: &str = ".corefarm-root";

/// How long a detected root is reused for the same working directory.
const CACHE_FOR: Duration = Duration::from_secs(10);

pub struct Rules {
    pub markers: Vec<String>,
    pub detect_workspace: bool,
    pub home: Option<PathBuf>,
}

/// The detected root and the rule that found it, for logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub root: PathBuf,
    pub why: &'static str,
}

impl Rules {
    /// Whether `dir` may be a project root at all.
    fn allowed(&self, dir: &Path) -> bool {
        dir.parent().is_some() && self.home.as_deref().is_none_or(|h| !h.starts_with(dir))
    }

    /// Ancestors of `cwd` (itself first) that may be project roots.
    fn candidates<'a>(&'a self, cwd: &'a Path) -> impl Iterator<Item = &'a Path> + 'a {
        cwd.ancestors().filter(move |d| self.allowed(d))
    }

    pub fn find(&self, cwd: &Path, requested: Option<&Path>) -> Found {
        if let Some(r) = requested.filter(|r| cwd.starts_with(r) && self.allowed(r)) {
            return Found { root: r.to_path_buf(), why: "COREFARM_PROJECT_ROOT" };
        }
        if let Some(d) = self.candidates(cwd).find(|d| d.join(ROOT_MARKER).exists()) {
            return Found { root: d.to_path_buf(), why: ROOT_MARKER };
        }
        if let Some(d) = self.candidates(cwd).find(|d| self.markers.iter().any(|m| d.join(m).exists())) {
            return Found { root: d.to_path_buf(), why: "project marker" };
        }
        let repo = self.candidates(cwd).find(|d| is_repo(d));
        if self.detect_workspace {
            if let Some(ws) = self.workspace(cwd, repo) {
                return Found { root: ws, why: "workspace of several repositories" };
            }
        }
        match repo {
            Some(r) => Found { root: r.to_path_buf(), why: ".git" },
            None => Found { root: cwd.to_path_buf(), why: "working directory" },
        }
    }

    /// The multi-repository workspace around `cwd`, if any.
    ///
    /// A *workspace directory* has no `.git` of its own and at least two
    /// direct subdirectories that are git repositories. The search starts at
    /// the parent of the enclosing repository (or, outside any repository, at
    /// the working directory and its ancestors, taking the first match). From
    /// there it moves up while the parent is a workspace directory too, and
    /// stops at a workspace directory holding a hidden directory other than
    /// `.git`, where manifest tools keep their state.
    pub fn workspace(&self, cwd: &Path, repo: Option<&Path>) -> Option<PathBuf> {
        let mut ws = match repo {
            Some(r) => r.parent().filter(|p| self.allowed(p) && is_workspace_dir(p))?,
            None => self.candidates(cwd).find(|d| is_workspace_dir(d))?,
        };
        while !has_state_dir(ws) {
            match ws.parent().filter(|p| self.allowed(p) && is_workspace_dir(p)) {
                Some(p) => ws = p,
                None => break,
            }
        }
        Some(ws.to_path_buf())
    }
}

fn is_repo(d: &Path) -> bool {
    d.join(".git").exists()
}

fn subdirs(d: &Path) -> impl Iterator<Item = (String, PathBuf)> {
    std::fs::read_dir(d)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
}

fn is_workspace_dir(d: &Path) -> bool {
    !is_repo(d) && subdirs(d).filter(|(_, p)| is_repo(p)).take(2).count() == 2
}

/// A hidden directory other than `.git`, such as a manifest tool's state.
fn has_state_dir(d: &Path) -> bool {
    subdirs(d).any(|(n, _)| n.starts_with('.') && n != ".git")
}

/// Working directory and requested root.
type Key = (PathBuf, Option<PathBuf>);

/// [`Rules::find`] with results reused for a few seconds per directory.
pub struct Projects {
    pub rules: Rules,
    cache: Mutex<HashMap<Key, (Instant, Found)>>,
}

impl Projects {
    pub fn new(rules: Rules) -> Self {
        Projects { rules, cache: Mutex::new(HashMap::new()) }
    }

    pub fn find(&self, cwd: &Path, requested: Option<&Path>) -> Found {
        let key = (cwd.to_path_buf(), requested.map(Path::to_path_buf));
        if let Some((at, f)) = self.cache.lock().unwrap().get(&key) {
            if at.elapsed() < CACHE_FOR {
                return f.clone();
            }
        }
        let found = self.rules.find(cwd, requested);
        let mut cache = self.cache.lock().unwrap();
        if cache.len() > 10_000 {
            cache.clear();
        }
        cache.insert(key, (Instant::now(), found.clone()));
        found
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str) -> Tree {
            let base = std::env::temp_dir().join(format!("corefarm-ws-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            fs::create_dir_all(&base).unwrap();
            Tree(base)
        }
        fn dir(&self, rel: &str) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(&p).unwrap();
            p
        }
        fn repo(&self, rel: &str) -> PathBuf {
            let p = self.dir(rel);
            fs::create_dir_all(p.join(".git")).unwrap();
            p
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn rules(home: &Path) -> Rules {
        Rules { markers: vec![], detect_workspace: true, home: Some(home.to_path_buf()) }
    }

    #[test]
    fn multi_repo_workspace() {
        let t = Tree::new("multi");
        let ws = t.dir("home/ws");
        for r in ["app", "os", "modules/hal", "modules/lib"] {
            t.repo(&format!("home/ws/{r}"));
        }
        let r = rules(&t.0.join("home"));
        let app_build = t.dir("home/ws/app/build");
        let ws_build = t.dir("home/ws/build");
        let hal_build = t.dir("home/ws/modules/hal/build");
        assert_eq!(r.find(&app_build, None), Found { root: ws.clone(), why: "workspace of several repositories" });
        assert_eq!(r.find(&ws_build, None).root, ws);
        // Without a manifest state dir, moving up from modules/ reaches ws/.
        assert_eq!(r.find(&hal_build, None).root, ws);
        // The home directory is never the root, however many repos it holds.
        t.repo("home/other1");
        t.repo("home/other2");
        assert_eq!(r.find(&app_build, None).root, ws);
    }

    #[test]
    fn state_dir_stops_the_climb() {
        let t = Tree::new("state");
        for r in ["ws/a", "ws/b", "ws/mods/x", "ws/mods/y", "p1", "p2"] {
            t.repo(&format!("home/work/{r}"));
        }
        let r = rules(&t.0.join("home"));
        let a = t.dir("home/work/ws/a/build");
        let x = t.dir("home/work/ws/mods/x/build");
        // work/ holds p1 and p2 directly, so without a state dir the climb
        // goes past ws/ (documented; `.corefarm-root` pins it).
        assert_eq!(r.find(&a, None).root, t.0.join("home/work"));
        assert_eq!(r.find(&x, None).root, t.0.join("home/work"));
        t.dir("home/work/ws/.manifest");
        assert_eq!(r.find(&a, None).root, t.0.join("home/work/ws"));
        assert_eq!(r.find(&x, None).root, t.0.join("home/work/ws"));
    }

    #[test]
    fn explicit_rules_win() {
        let t = Tree::new("explicit");
        let ws = t.dir("home/ws");
        t.repo("home/ws/a");
        t.repo("home/ws/b");
        let build = t.dir("home/ws/a/build");
        let mut r = rules(&t.0.join("home"));
        fs::write(t.0.join("home/ws/a/.corefarm-root"), "").unwrap();
        assert_eq!(r.find(&build, None), Found { root: t.0.join("home/ws/a"), why: ROOT_MARKER });
        assert_eq!(r.find(&build, Some(&ws)).root, ws, "environment wins");
        assert_eq!(r.find(&build, Some(Path::new("/elsewhere"))).root, t.0.join("home/ws/a"), "must contain cwd");
        fs::remove_file(t.0.join("home/ws/a/.corefarm-root")).unwrap();
        r.detect_workspace = false;
        assert_eq!(r.find(&build, None).root, t.0.join("home/ws/a"));
        r.markers = vec!["manifest.yml".into()];
        fs::write(ws.join("manifest.yml"), "").unwrap();
        assert_eq!(r.find(&build, None), Found { root: ws, why: "project marker" });
    }

    #[test]
    fn plain_repos_and_dirs() {
        let t = Tree::new("plain");
        let p = t.repo("home/src/p");
        let r = rules(&t.0.join("home"));
        let sub = t.dir("home/src/p/x");
        assert_eq!(r.find(&sub, None).root, p);
        let loose = t.dir("home/loose/dir");
        assert_eq!(r.find(&loose, None), Found { root: loose.clone(), why: "working directory" });
        // A marker in home is ignored.
        fs::write(t.0.join("home/.corefarm-root"), "").unwrap();
        assert_eq!(r.find(&loose, None).root, loose);
    }
}
