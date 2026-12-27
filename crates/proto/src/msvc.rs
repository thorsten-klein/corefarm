//! MSVC-compatible toolchains: what helpers offer and what a job needs.
//!
//! An initiator that compiles with `cl.exe` or `clang-cl` preprocesses
//! locally and asks for a helper that can compile the result into a COFF
//! object for its target:
//!
//! - `cl.exe` of exactly the same version and target architecture produces
//!   the same object the initiator would have produced (required for `/GL`);
//! - `clang-cl`, on any OS, can compile for any Windows target with
//!   `--target=<arch>-pc-windows-msvc<version>`. It is link-compatible with
//!   `cl.exe` objects, but not byte-identical, so initiators can switch it off.

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolchainKind {
    ClangCl,
    Cl,
}

impl ToolchainKind {
    /// Driver name put into `CompileJob::compiler` once a helper is picked.
    pub fn driver(self) -> &'static str {
        match self {
            ToolchainKind::ClangCl => "clang-cl",
            ToolchainKind::Cl => "cl",
        }
    }
}

/// An MSVC-compatible compiler installed on a helper.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    pub kind: ToolchainKind,
    /// `19.38.33135` for `cl.exe`, `17.0.6` for `clang-cl`.
    pub version: String,
    /// Target triple of a `cl.exe` (each `cl.exe` binary targets one
    /// architecture). Empty for `clang-cl`, which targets any.
    pub target: String,
}

/// What an MSVC compile job accepts.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ToolchainNeed {
    /// Triple to compile for, e.g. `x86_64-pc-windows-msvc19.38.33135`.
    pub target: String,
    /// `cl.exe` version that may compile the job (the initiator's own).
    pub cl_version: Option<String>,
    /// Whether `clang-cl` may compile the job.
    pub clang_cl: bool,
}

impl ToolchainNeed {
    /// The toolchain to use among `available`: a matching `cl.exe` first,
    /// since it reproduces the local result exactly, then `clang-cl`.
    pub fn pick(&self, available: &[Toolchain]) -> Option<ToolchainKind> {
        let arch = |t: &str| t.split('-').next().map(normalize_arch).unwrap_or_default();
        let cl_matches = |t: &Toolchain| {
            t.kind == ToolchainKind::Cl
                && self.cl_version.as_deref() == Some(t.version.as_str())
                && arch(&t.target) == arch(&self.target)
        };
        if available.iter().any(cl_matches) {
            return Some(ToolchainKind::Cl);
        }
        (self.clang_cl && available.iter().any(|t| t.kind == ToolchainKind::ClangCl)).then_some(ToolchainKind::ClangCl)
    }
}

fn normalize_arch(a: &str) -> String {
    match a {
        "amd64" | "x64" => "x86_64".into(),
        "arm64" => "aarch64".into(),
        "i386" | "i486" | "i586" | "i686" | "x86" => "i686".into(),
        other => other.to_owned(),
    }
}

/// Whether a program name (as from `compiler_basename`) is an MSVC-style
/// driver: `cl`, `clang-cl`, `clang-cl-17` (any case).
pub fn is_msvc_driver(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    if name == "cl" {
        return true;
    }
    match name.strip_prefix("clang-cl") {
        Some("") => true,
        Some(v) => {
            v.strip_prefix('-').is_some_and(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.'))
        }
        None => false,
    }
}

/// Whether the driver is `clang-cl` rather than `cl.exe`.
pub fn is_clang_cl(name: &str) -> bool {
    is_msvc_driver(name) && !name.eq_ignore_ascii_case("cl")
}

/// Version and target triple from the banner `cl.exe` prints to stderr when
/// run without arguments, e.g.
/// `Microsoft (R) C/C++ Optimizing Compiler Version 19.38.33135 for x64`.
/// Localized banners differ in wording, so this only relies on the first
/// dotted number and the last word of the first line.
pub fn parse_cl_banner(banner: &str) -> Option<(String, String)> {
    let line = banner.lines().map(str::trim).find(|l| !l.is_empty())?;
    let version = line.split_whitespace().find(|w| {
        let parts: Vec<&str> = w.split('.').collect();
        parts.len() >= 3 && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    })?;
    let arch = match line.split_whitespace().last()?.to_ascii_lowercase().as_str() {
        "x64" | "amd64" => "x86_64",
        "x86" | "80x86" => "i686",
        "arm64" => "aarch64",
        "arm64ec" => "arm64ec",
        "arm" => "thumbv7",
        _ => return None,
    };
    Some((version.to_owned(), format!("{arch}-pc-windows-msvc")))
}

/// Version and default target from `clang-cl --version`.
pub fn parse_clang_cl_version(out: &str) -> Option<(String, String)> {
    let first = out.lines().next()?;
    let rest = &first[first.find("clang version ")? + "clang version ".len()..];
    let version = rest.split_whitespace().next()?.to_owned();
    let target = out.lines().find_map(|l| l.strip_prefix("Target: "))?.trim().to_owned();
    Some((version, target))
}

/// `cl.exe` prints the name of each file it compiles on stdout. When it
/// compiles a temporary file of preprocessed source, print the original
/// source's name instead, as a local compile would.
pub fn rename_input_line(stdout: &[u8], input: &str, source: &str) -> Vec<u8> {
    let name = source.rsplit(['/', '\\']).next().unwrap_or(source);
    // cl.exe prints the file name, or the path as given.
    let base = |p: &[u8]| -> Vec<u8> { p.rsplit(|&b| b == b'/' || b == b'\\').next().unwrap_or(p).to_vec() };
    let mut out = Vec::with_capacity(stdout.len());
    for line in stdout.split_inclusive(|&b| b == b'\n') {
        let text = line.strip_suffix(b"\n").unwrap_or(line);
        let eol = &line[text.len()..];
        let text_trimmed = text.strip_suffix(b"\r").unwrap_or(text);
        if base(text_trimmed) == base(input.as_bytes()) {
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&text[text_trimmed.len()..]);
            out.extend_from_slice(eol);
        } else {
            out.extend_from_slice(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_names() {
        for ok in ["cl", "CL", "clang-cl", "clang-cl-17", "Clang-CL"] {
            assert!(is_msvc_driver(ok), "{ok}");
        }
        for bad in ["clang", "gcc", "cl-", "clang-cl-", "clang-clx", "ccl", "link"] {
            assert!(!is_msvc_driver(bad), "{bad}");
        }
        assert!(is_clang_cl("clang-cl-14"));
        assert!(!is_clang_cl("cl"));
    }

    #[test]
    fn banners() {
        let b = "Microsoft (R) C/C++ Optimizing Compiler Version 19.38.33135 for x64\r\nCopyright (C) Microsoft Corporation.  All rights reserved.\r\n";
        assert_eq!(parse_cl_banner(b), Some(("19.38.33135".into(), "x86_64-pc-windows-msvc".into())));
        let de = "Microsoft (R) C/C++-Optimierungscompiler Version 19.29.30154 für ARM64\n";
        assert_eq!(parse_cl_banner(de), Some(("19.29.30154".into(), "aarch64-pc-windows-msvc".into())));
        assert_eq!(
            parse_cl_banner("\n Compiler Version 19.16.27051.0 for x86"),
            Some(("19.16.27051.0".into(), "i686-pc-windows-msvc".into()))
        );
        assert_eq!(parse_cl_banner("cl: command not found"), None);
        let v = "Ubuntu clang version 14.0.6\nTarget: x86_64-pc-windows-msvc\nThread model: posix\n";
        assert_eq!(parse_clang_cl_version(v), Some(("14.0.6".into(), "x86_64-pc-windows-msvc".into())));
    }

    #[test]
    fn input_line_renamed() {
        assert_eq!(rename_input_line(b"input.i\r\nwarning\r\n", "input.i", "C:\\src\\a.cpp"), b"a.cpp\r\nwarning\r\n");
        assert_eq!(rename_input_line(b"other\ninput.i", "input.i", "src/b.c"), b"other\nb.c");
        assert_eq!(rename_input_line(b"", "input.i", "a.c"), b"");
        assert_eq!(rename_input_line(b"input.ii\n", "C:\\t\\input.ii", "a.cpp"), b"a.cpp\n");
    }

    #[test]
    fn picking() {
        let cl = |v: &str, t: &str| Toolchain { kind: ToolchainKind::Cl, version: v.into(), target: t.into() };
        let clang = Toolchain { kind: ToolchainKind::ClangCl, version: "17.0.6".into(), target: String::new() };
        let need = ToolchainNeed {
            target: "x86_64-pc-windows-msvc19.38.33135".into(),
            cl_version: Some("19.38.33135".into()),
            clang_cl: true,
        };
        let x64 = cl("19.38.33135", "x86_64-pc-windows-msvc");
        assert_eq!(need.pick(&[clang.clone(), x64.clone()]), Some(ToolchainKind::Cl));
        assert_eq!(
            need.pick(&[clang.clone(), cl("19.38.33130", "x86_64-pc-windows-msvc")]),
            Some(ToolchainKind::ClangCl)
        );
        assert_eq!(need.pick(&[cl("19.38.33135", "aarch64-pc-windows-msvc")]), None, "wrong architecture");
        assert_eq!(need.pick(&[]), None);
        let strict = ToolchainNeed { clang_cl: false, ..need };
        assert_eq!(strict.pick(std::slice::from_ref(&clang)), None);
        assert_eq!(strict.pick(&[x64]), Some(ToolchainKind::Cl));
        let from_clang_cl = ToolchainNeed { target: "x86_64-pc-windows-msvc".into(), cl_version: None, clang_cl: true };
        assert_eq!(from_clang_cl.pick(&[clang]), Some(ToolchainKind::ClangCl));
    }
}
