//! GCC response files (`@file`), expanded before a command line is analyzed,
//! so compiles that CMake, Ninja or IDE generators pass through response
//! files can be distributed like any other.
//!
//! Same rules as GCC (libiberty's `expandargv`): arguments are separated by
//! whitespace; single and double quotes group; a backslash escapes the next
//! character, also inside quotes; `@file` inside a response file is expanded
//! too; an `@file` that can't be read stays as it is. Paths are relative to
//! the working directory. (MSVC response files follow other rules, see
//! `msvc/rsp.rs`.)

/// Deeper nesting is left unexpanded (and then runs locally).
const MAX_DEPTH: usize = 16;

/// Splits response file contents into arguments.
pub fn split(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut in_arg, mut squote, mut dquote, mut escaped) = (false, false, false, false);
    for c in text.chars() {
        if escaped {
            cur.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
            in_arg = true;
        } else if squote {
            squote = c != '\'';
            if squote {
                cur.push(c);
            }
        } else if dquote {
            dquote = c != '"';
            if dquote {
                cur.push(c);
            }
        } else if c.is_whitespace() {
            if in_arg {
                out.push(std::mem::take(&mut cur));
                in_arg = false;
            }
        } else {
            squote = c == '\'';
            dquote = c == '"';
            if !squote && !dquote {
                cur.push(c);
            }
            in_arg = true;
        }
    }
    if in_arg {
        out.push(cur);
    }
    out
}

/// The command line with every readable `@file` replaced by its arguments.
pub fn expand(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    expand_into(args, 0, &mut out);
    out
}

fn expand_into(args: &[String], depth: usize, out: &mut Vec<String>) {
    for a in args {
        match a.strip_prefix('@').filter(|_| depth < MAX_DEPTH).and_then(read) {
            Some(text) => expand_into(&split(&text), depth + 1, out),
            None => out.push(a.clone()),
        }
    }
}

fn read(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    String::from_utf8(std::fs::read(path).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn splits_like_gcc() {
        assert_eq!(split("  -c\tfoo.c\n-o foo.o  "), v(&["-c", "foo.c", "-o", "foo.o"]));
        assert_eq!(split(r#"-DNAME="a b" 'x y' "q'q" ''"#), v(&["-DNAME=a b", "x y", "q'q", ""]));
        assert_eq!(split(r#"a\ b c\\d "e\"f" 'g\'h'"#), v(&["a b", r"c\d", r#"e"f"#, "g'h"]));
        assert_eq!(split("-I\"dir with space\"/inc"), v(&["-Idir with space/inc"]));
        assert_eq!(split(""), Vec::<String>::new());
        assert_eq!(split("\r\n"), Vec::<String>::new());
    }

    /// Path as written into a response file: a backslash escapes there, so
    /// Windows paths use forward slashes (as CMake writes them).
    fn rsp_path(p: &std::path::Path) -> String {
        p.display().to_string().replace('\\', "/")
    }

    #[test]
    fn expands_nested_files() {
        let dir = std::env::temp_dir().join(format!("cf-rsp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let inner = dir.join("inner.rsp");
        let outer = dir.join("outer.rsp");
        std::fs::write(&inner, "-DINNER \"-I/path with space\"\n").unwrap();
        std::fs::write(&outer, format!("-O2 @{} -c src/a.c", rsp_path(&inner))).unwrap();
        let got = expand(&v(&["-g", &format!("@{}", outer.display()), "-o", "a.o"]));
        assert_eq!(got, v(&["-g", "-O2", "-DINNER", "-I/path with space", "-c", "src/a.c", "-o", "a.o"]));
        // Unreadable files stay as they are, like GCC does.
        assert_eq!(expand(&v(&["@/nonexistent.rsp", "@"])), v(&["@/nonexistent.rsp", "@"]));
        // A file including itself stops at the depth limit.
        let selfref = dir.join("self.rsp");
        std::fs::write(&selfref, format!("-x1 @{}", rsp_path(&selfref))).unwrap();
        let got = expand(&v(&[&format!("@{}", selfref.display())]));
        assert_eq!(got.iter().filter(|a| *a == "-x1").count(), MAX_DEPTH);
        assert!(got.last().unwrap().starts_with('@'), "left unexpanded");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
