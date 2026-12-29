//! The full command of a distributed job, as one line for the web UI.

/// Longer commands are cut.
const MAX: usize = 64 * 1024;

/// `argv` started in `cwd`, ready to paste into a shell (Windows: `cmd`).
pub fn line<'a>(cwd: &str, argv: impl IntoIterator<Item = &'a str>, windows: bool) -> String {
    let mut out = format!("cd {}{} &&", if windows { "/d " } else { "" }, quote(cwd, windows));
    for arg in argv {
        out.push(' ');
        out += &quote(arg, windows);
        if out.len() > MAX {
            out.truncate((0..=MAX).rev().find(|&i| out.is_char_boundary(i)).unwrap_or(0));
            out += " … (cut)";
            break;
        }
    }
    out
}

fn quote(arg: &str, windows: bool) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-+=:,./@%".contains(c) || (windows && c == '\\');
    if !arg.is_empty() && arg.chars().all(plain) {
        arg.to_owned()
    } else if windows {
        format!("\"{}\"", arg.replace('"', "\\\""))
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_what_the_shell_would_change() {
        let argv = ["/usr/bin/gcc", "-DNAME=\"a b\"", "-DQ='", "", "-c", "a.c"];
        assert_eq!(
            line("/w/my app", argv, false),
            r#"cd '/w/my app' && /usr/bin/gcc '-DNAME="a b"' '-DQ='\''' '' -c a.c"#
        );
        assert_eq!(line(r"C:\w", ["cl", "/DN=\"a b\"", r"src\a.c"], true), r#"cd /d C:\w && cl "/DN=\"a b\"" src\a.c"#);
    }

    #[test]
    fn cuts_long_commands() {
        let long = "ä".repeat(MAX);
        let cut = line("/", ["gcc", &long, "end"], false);
        assert!(cut.len() < MAX + 20 && cut.ends_with("(cut)"));
    }
}
