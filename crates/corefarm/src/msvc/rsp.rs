//! Response files (`@file`) as `cl.exe` reads them: UTF-16 (MSBuild writes
//! those) or UTF-8, split into arguments with the Windows command line rules.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// Nested response files deeper than this are treated as a loop.
const MAX_DEPTH: usize = 16;

/// Text of a response file: UTF-16 with a byte order mark, else UTF-8
/// (with or without BOM); invalid bytes are replaced.
pub fn decode(bytes: &[u8]) -> String {
    let utf16 = |be: bool| {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| if be { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) })
            .collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xFF, 0xFE, ..] => utf16(false),
        [0xFE, 0xFF, ..] => utf16(true),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Splits text into arguments like the Microsoft C runtime does: whitespace
/// separates, double quotes group, `2n` backslashes before a quote become
/// `n` (and the quote toggles), `2n+1` become `n` and a literal quote, other
/// backslashes are literal, and `""` inside quotes is a literal quote.
pub fn split(text: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut chars = text.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            return args;
        }
        let mut arg = String::new();
        let mut quoted = false;
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    let mut n = 1;
                    while chars.next_if_eq(&'\\').is_some() {
                        n += 1;
                    }
                    if chars.peek() == Some(&'"') {
                        arg.extend(std::iter::repeat_n('\\', n / 2));
                        if n % 2 == 1 {
                            arg.push('"');
                            chars.next();
                        }
                    } else {
                        arg.extend(std::iter::repeat_n('\\', n));
                    }
                }
                '"' if quoted && chars.peek() == Some(&'"') => {
                    arg.push('"');
                    chars.next();
                }
                '"' => quoted = !quoted,
                c if c.is_whitespace() && !quoted => break,
                c => arg.push(c),
            }
        }
        args.push(arg);
    }
}

/// Quotes an argument so that `split` gives it back.
pub fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\r', '"']) {
        return arg.to_owned();
    }
    let mut out = String::from('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            c => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// Replaces every `@file` argument with the arguments in that file
/// (recursively), relative to the working directory like `cl.exe` does.
pub fn expand(args: &[String]) -> Result<Vec<String>> {
    expand_in(args, Path::new("."), 0)
}

fn expand_in(args: &[String], base: &Path, depth: usize) -> Result<Vec<String>> {
    if depth > MAX_DEPTH {
        bail!("response files nested too deeply");
    }
    let mut out = Vec::with_capacity(args.len());
    for a in args {
        match a.strip_prefix('@') {
            Some(file) if !file.is_empty() => {
                let path = base.join(file);
                let bytes = std::fs::read(&path).with_context(|| format!("read response file {}", path.display()))?;
                out.extend(expand_in(&split(&decode(&bytes)), base, depth + 1)?);
            }
            _ => out.push(a.clone()),
        }
    }
    Ok(out)
}

/// Writes `args` to a UTF-16 response file (understood by `cl.exe` and
/// `clang-cl`), for command lines longer than Windows allows.
pub fn write(path: &Path, args: &[String]) -> Result<()> {
    let text = args.iter().map(|a| quote(a)).collect::<Vec<_>>().join("\r\n");
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    std::fs::write(path, bytes).with_context(|| format!("write {}", path.display()))
}

/// A response file that is removed when dropped.
pub struct TempRsp(pub PathBuf);

impl Drop for TempRsp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_like_the_c_runtime() {
        assert_eq!(split("  /c  a.c\r\n/Ib "), ["/c", "a.c", "/Ib"]);
        assert_eq!(split(r#""/Fox64\Debug\\" /Fd"x\vc.pdb""#), [r"/Fox64\Debug\", r"/Fdx\vc.pdb"]);
        assert_eq!(split(r#"/D"A=\"x y\"""#), [r#"/DA="x y""#]);
        assert_eq!(split(r#"a\\\"b c\d "#), [r#"a\"b"#, r"c\d"]);
        assert_eq!(split(r#""say ""hi""" "#), [r#"say "hi""#]);
        assert_eq!(split(r#""" x"#), ["", "x"]);
    }

    #[test]
    fn quote_roundtrips() {
        for a in ["plain", "with space", r"C:\dir\", r#"q"uote"#, r#"\\"#, "", r#"/D"X=\"1\"""#, "tab\there"] {
            assert_eq!(split(&quote(a)), [a], "{a:?} -> {}", quote(a));
        }
    }

    #[test]
    fn decodes_encodings() {
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("/c ä.c".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(decode(&utf16), "/c ä.c");
        assert_eq!(decode("\u{feff}/c".as_bytes()), "/c");
        assert_eq!(decode(b"/c"), "/c");
    }

    #[test]
    fn expands_nested_files() {
        let d = std::env::temp_dir().join(format!("corefarm-rsp-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let inner = d.join("inner.rsp");
        write(&inner, &["/DX=1".into(), "b c.c".into()]).unwrap();
        let outer = d.join("outer.rsp");
        std::fs::write(&outer, format!("/c @{}\n", quote(&inner.to_string_lossy()))).unwrap();
        let got = expand(&["/nologo".into(), format!("@{}", outer.display())]).unwrap();
        assert_eq!(got, ["/nologo", "/c", "/DX=1", "b c.c"]);
        assert!(expand(&["@/definitely/missing.rsp".into()]).is_err());
        let looped = d.join("loop.rsp");
        std::fs::write(&looped, format!("@{}", looped.display())).unwrap();
        assert!(expand(&[format!("@{}", looped.display())]).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
