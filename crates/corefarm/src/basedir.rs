//! Base directories: cache hits across checkout paths and machines.
//!
//! Like ccache's `base_dir`. Absolute paths end up in the preprocessed
//! source (line markers such as `# 1 "/home/alice/ws/src/a.c"`), in debug
//! info and in `__FILE__`, so two developers compiling the same sources in
//! different directories get different cache keys. With base directories
//! configured (`[cache] base_dir`, `COREFARM_CACHE_BASEDIR`):
//!
//! - every cacheable compile also gets `-ffile-prefix-map=<base>=.` for each
//!   base directory, so the object file (debug info, `__FILE__`) contains
//!   `./src/a.c` instead of the absolute path, wherever it was built;
//! - for the key, the base prefix is replaced by `.` in the compile options,
//!   in the line markers of the preprocessed source and in the working
//!   directory recorded by debug info, which is exactly what the prefix map
//!   does to the object.
//!
//! So the same key means the same object, and objects built in
//! `/home/alice/ws` and `/ci/builds/42/ws` are interchangeable. The build
//! itself is unchanged: it still passes absolute paths, and dependency files
//! (`-MD`) keep them. Compilers without `-ffile-prefix-map` (GCC before 8,
//! Clang before 10) are detected once and compile as before, without base
//! directories.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Configured base directories, longest first (the most specific one wins,
/// as with the compiler, which gets them shortest first: the last matching
/// map wins in GCC and Clang).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BaseDirs(Vec<String>);

/// `~/x` and `~` with the home directory.
fn expand_home(p: &str) -> Option<String> {
    let rest = match p.strip_prefix('~') {
        None => return Some(p.to_owned()),
        Some(r) if r.is_empty() || r.starts_with('/') || r.starts_with('\\') => r,
        Some(_) => return None,
    };
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(format!("{}{rest}", home.to_string_lossy()))
}

impl BaseDirs {
    /// From `COREFARM_CACHE_BASEDIR` (a path list, `:`-separated; `;` on
    /// Windows), else the config file's `[cache] base_dir`.
    pub fn from_env(config: &[String]) -> BaseDirs {
        let from_env: Option<Vec<String>> = std::env::var_os("COREFARM_CACHE_BASEDIR")
            .filter(|v| !v.is_empty())
            .map(|v| std::env::split_paths(&v).map(|p| p.to_string_lossy().into_owned()).collect());
        BaseDirs::new(from_env.as_deref().unwrap_or(config))
    }

    /// Absolute directories only; `/` would map everything and is ignored.
    /// A directory reached through a symlink is added in both spellings.
    pub fn new(dirs: &[String]) -> BaseDirs {
        let mut out: Vec<String> = Vec::new();
        for d in dirs {
            let Some(d) = expand_home(d.trim()) else { continue };
            let d = d.trim_end_matches(['/', '\\']).to_owned();
            if d.is_empty() || !Path::new(&d).is_absolute() {
                continue;
            }
            if let Ok(real) = std::fs::canonicalize(&d) {
                let real = real.to_string_lossy().into_owned();
                if real != d && !out.contains(&real) {
                    out.push(real);
                }
            }
            if !out.contains(&d) {
                out.push(d);
            }
        }
        out.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        BaseDirs(out)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Options added to every cacheable compile: shortest first.
    pub fn compiler_flags(&self) -> Vec<String> {
        self.0.iter().rev().map(|b| format!("-ffile-prefix-map={b}=.")).collect()
    }

    /// Whether `arg` is one of the options [`compiler_flags`] adds.
    pub fn is_added_flag(&self, arg: &str) -> bool {
        arg.strip_prefix("-ffile-prefix-map=")
            .and_then(|m| m.strip_suffix("=."))
            .is_some_and(|b| self.0.iter().any(|x| x == b))
    }

    /// `bytes` with every base prefix replaced by `.`, or `None` if no base
    /// occurs. A prefix counts at the start or after a separator (`=`, a
    /// quote, a space, `,`, `:`, `;`) and only when a path separator, a
    /// quote or the end follows: `/home/ws` doesn't match `/home/ws2`.
    pub fn strip(&self, bytes: &[u8]) -> Option<Vec<u8>> {
        let mut cur = Cow::Borrowed(bytes);
        let mut changed = false;
        for base in &self.0 {
            if let Some(next) = replace_base(&cur, base.as_bytes()) {
                cur = Cow::Owned(next);
                changed = true;
            }
        }
        changed.then(|| cur.into_owned())
    }

    /// An option for the key.
    pub fn strip_arg<'a>(&self, arg: &'a str) -> Cow<'a, str> {
        match self.strip(arg.as_bytes()) {
            Some(b) => Cow::Owned(String::from_utf8_lossy(&b).into_owned()),
            None => Cow::Borrowed(arg),
        }
    }

    /// The preprocessed source for the key: base prefixes removed from line
    /// markers (`# 12 "/base/x.h" 1`, `#line 12 "..."`), nothing else.
    pub fn normalize_preprocessed<'a>(&self, pre: &'a [u8]) -> Cow<'a, [u8]> {
        if self.is_empty() {
            return Cow::Borrowed(pre);
        }
        let mut out: Option<Vec<u8>> = None;
        let mut start = 0;
        for line in pre.split_inclusive(|&b| b == b'\n') {
            let stripped = if is_line_marker(line) { self.strip(line) } else { None };
            match (stripped, &mut out) {
                (Some(s), Some(o)) => o.extend_from_slice(&s),
                (Some(s), None) => {
                    let mut o = pre[..start].to_vec();
                    o.extend_from_slice(&s);
                    out = Some(o);
                }
                (None, Some(o)) => o.extend_from_slice(line),
                (None, None) => {}
            }
            start += line.len();
        }
        out.map_or(Cow::Borrowed(pre), Cow::Owned)
    }

    /// The working directory as the prefix map leaves it in debug info:
    /// `./build` for `/base/build`; `None` outside every base directory.
    pub fn mapped_cwd(&self, cwd: &Path) -> Option<String> {
        let s = cwd.to_string_lossy();
        self.0.iter().find_map(|b| {
            let rest = s.strip_prefix(b.as_str())?;
            (rest.is_empty() || rest.starts_with(['/', '\\'])).then(|| format!(".{rest}"))
        })
    }
}

fn is_line_marker(line: &[u8]) -> bool {
    match line {
        [b'#', b' ', d, ..] => d.is_ascii_digit(),
        _ => line.starts_with(b"#line "),
    }
}

fn boundary_before(b: u8) -> bool {
    matches!(b, b'=' | b'"' | b'\'' | b' ' | b',' | b':' | b';' | b'\t')
}

fn boundary_after(b: Option<&u8>) -> bool {
    matches!(b, None | Some(b'/' | b'\\' | b'"' | b'\'' | b'\n' | b'\r' | b' ' | b'=' | b',' | b':' | b';'))
}

fn replace_base(s: &[u8], base: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut last = 0;
    let mut found = false;
    while i + base.len() <= s.len() {
        let here = &s[i..i + base.len()] == base
            && (i == 0 || boundary_before(s[i - 1]))
            && boundary_after(s.get(i + base.len()));
        if here {
            out.extend_from_slice(&s[last..i]);
            out.push(b'.');
            i += base.len();
            last = i;
            found = true;
        } else {
            i += 1;
        }
    }
    if !found {
        return None;
    }
    out.extend_from_slice(&s[last..]);
    Some(out)
}

/// Whether the compiler accepts `-ffile-prefix-map`. Asked once per compiler
/// identity; the answer is kept in the cache directory.
pub fn compiler_supports_map(compiler: &str, id_hex: &str, cache_dir: &Path) -> bool {
    let marker: PathBuf = cache_dir.join(format!("probe-prefix-map-{}", &id_hex[..id_hex.len().min(16)]));
    if let Ok(answer) = std::fs::read(&marker) {
        return answer == b"1";
    }
    let ok = Command::new(compiler)
        .args(["-ffile-prefix-map=/corefarm-probe=.", "-E", "-x", "c", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let _ = std::fs::create_dir_all(cache_dir);
    let _ = std::fs::write(&marker, if ok { b"1" } else { b"0" });
    ok
}

// Unix paths: base_dir is only used with GCC-style compilers on Unix so far.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn bases(d: &[&str]) -> BaseDirs {
        BaseDirs::new(&d.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn configured_dirs() {
        let b = bases(&["/w/sdk/", "relative", "/", "/w"]);
        assert_eq!(b.0, ["/w/sdk", "/w"], "longest first; relative and / dropped");
        assert_eq!(b.compiler_flags(), ["-ffile-prefix-map=/w=.", "-ffile-prefix-map=/w/sdk=."]);
        assert!(b.is_added_flag("-ffile-prefix-map=/w=."));
        assert!(!b.is_added_flag("-ffile-prefix-map=/other=."));
        assert!(bases(&[]).is_empty());
    }

    #[test]
    fn stripping_respects_boundaries() {
        let b = bases(&["/home/a/ws", "/home/a/sdk-1.0"]);
        assert_eq!(b.strip_arg("-I/home/a/ws/inc"), "-I/home/a/ws/inc", "joined -I has no separator");
        assert_eq!(b.strip_arg("-fsanitize-ignorelist=/home/a/ws/x.txt"), "-fsanitize-ignorelist=./x.txt");
        assert_eq!(b.strip_arg("/home/a/ws"), ".");
        assert_eq!(b.strip_arg("/home/a/ws2/x"), "/home/a/ws2/x");
        assert_eq!(b.strip_arg("-ffile-prefix-map=/home/a/ws=."), "-ffile-prefix-map=.=.");
        assert_eq!(b.strip_arg("--sysroot=/home/a/sdk-1.0/sysroot"), "--sysroot=./sysroot");
    }

    #[test]
    fn line_markers_only() {
        let a = bases(&["/home/a/ws"]);
        let b = bases(&["/ci/42/ws"]);
        let pre_a = b"# 1 \"/home/a/ws/src/a.c\"\n# 1 \"/home/a/ws/build//\"\nconst char *p = \"/home/a/ws/x\";\n";
        let pre_b = b"# 1 \"/ci/42/ws/src/a.c\"\n# 1 \"/ci/42/ws/build//\"\nconst char *p = \"/ci/42/ws/x\";\n";
        let na = a.normalize_preprocessed(pre_a);
        let nb = b.normalize_preprocessed(pre_b);
        assert!(na.starts_with(b"# 1 \"./src/a.c\"\n# 1 \"./build//\"\n"));
        // Paths in the code itself are real differences.
        assert_ne!(na, nb);
        let same_code = b"# 1 \"/ci/42/ws/src/a.c\"\n# 1 \"/ci/42/ws/build//\"\nint x;\n";
        let same_code_a = b"# 1 \"/home/a/ws/src/a.c\"\n# 1 \"/home/a/ws/build//\"\nint x;\n";
        assert_eq!(a.normalize_preprocessed(same_code_a), b.normalize_preprocessed(same_code));
        assert!(matches!(a.normalize_preprocessed(b"int x;\n"), Cow::Borrowed(_)));
    }

    #[test]
    fn working_directory() {
        let b = bases(&["/home/a/ws"]);
        assert_eq!(b.mapped_cwd(Path::new("/home/a/ws/build")).as_deref(), Some("./build"));
        assert_eq!(b.mapped_cwd(Path::new("/home/a/ws")).as_deref(), Some("."));
        assert_eq!(b.mapped_cwd(Path::new("/home/a/ws2")), None);
    }
}
