//! MSVC compile jobs: preprocessed source from a `cl.exe` or `clang-cl`
//! initiator, compiled to a COFF object with `clang-cl` (any OS) or
//! `cl.exe` (Windows, same version as the initiator's; `corefarmd` checks).
//!
//! The helper advertises what it found at startup (`HelperInfo::toolchains`);
//! `corefarmd` picks a helper whose toolchain fits the job and sets
//! `CompileJob::compiler` to `cl` or `clang-cl` accordingly.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use corefarm_proto::msvc::{Toolchain, ToolchainKind, parse_cl_banner, parse_clang_cl_version, rename_input_line};
use corefarm_proto::{CompileJob, CompileResult, Lang, exit_code};

use crate::control::Cancel;

/// A toolchain and the binary that runs it.
#[derive(Debug, Clone)]
pub struct Tool {
    pub path: PathBuf,
    pub info: Toolchain,
}

/// The MSVC-compatible compilers of this helper.
#[derive(Debug, Clone, Default)]
pub struct Tools {
    pub clang_cl: Option<Tool>,
    pub cl: Option<Tool>,
}

/// How to find a compiler: `None` searches `PATH`, `"none"` disables it,
/// anything else is the compiler's path.
pub fn detect(clang_cl: Option<&str>, cl: Option<&str>) -> Tools {
    let pick = |setting: Option<&str>, auto: &dyn Fn() -> Option<PathBuf>| match setting {
        Some("none") => None,
        Some(p) => Some(PathBuf::from(p)),
        None => auto(),
    };
    let clang_cl = pick(clang_cl, &find_clang_cl).and_then(|p| probe(&p, ToolchainKind::ClangCl));
    // cl.exe only runs on Windows; elsewhere only an explicit path counts
    // (a wrapper around Wine, say).
    let cl = pick(cl, &|| if cfg!(windows) { find_in_path("cl.exe") } else { None })
        .and_then(|p| probe(&p, ToolchainKind::Cl));
    Tools { clang_cl, cl }
}

impl Tools {
    pub fn advertised(&self) -> Vec<Toolchain> {
        [&self.cl, &self.clang_cl].into_iter().flatten().map(|t| t.info.clone()).collect()
    }

    /// One line for the startup log.
    pub fn describe(&self) -> String {
        let list: Vec<String> = [&self.cl, &self.clang_cl]
            .into_iter()
            .flatten()
            .map(|t| format!("{} {}", t.info.kind.driver(), t.info.version))
            .collect();
        if list.is_empty() { "none".into() } else { list.join(", ") }
    }

    fn get(&self, job: &CompileJob) -> Option<&Tool> {
        match job.compiler.as_str() {
            "clang-cl" => self.clang_cl.as_ref(),
            "cl" => self.cl.as_ref(),
            _ => None,
        }
    }

    /// Checks a job before running it; the error is the rejection reason.
    pub fn check(&self, job: &CompileJob) -> Result<(), String> {
        if self.get(job).is_none() {
            return Err(format!("no {} on this helper", job.compiler));
        }
        if job.target.is_empty() {
            return Err("job has no target triple".into());
        }
        match job.args.iter().find(|a| forbidden(a)) {
            Some(a) => Err(format!("argument {a:?} is not allowed")),
            None => Ok(()),
        }
    }

    /// Compiles the job's preprocessed source in a scratch directory below `workdir`.
    pub fn execute(&self, workdir: &Path, job: &CompileJob, cancel: &Cancel) -> Result<CompileResult> {
        let tool = self.get(job).context("toolchain disappeared")?;
        static NEXT_JOB: AtomicU64 = AtomicU64::new(0);
        let dir = workdir.join(format!("msvc-{}-{}", std::process::id(), NEXT_JOB.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&dir).with_context(|| format!("create {}", dir.display()))?;
        let _cleanup = RemoveDir(&dir);
        let input = if job.lang == Lang::C { "input.i" } else { "input.ii" };
        fs::write(dir.join(input), &job.preprocessed).context("write preprocessed input")?;

        let mut cmd = Command::new(&tool.path);
        cmd.args(command_args(tool.info.kind, job, input)).current_dir(&dir).stdin(Stdio::null());
        let out = cancel.output(&mut cmd).with_context(|| format!("cannot run {}", tool.path.display()))?;
        let exit_code = exit_code(out.status);
        let object = if exit_code == 0 { Some(fs::read(dir.join(OBJECT)).context("read object file")?) } else { None };
        let stdout = if tool.info.kind == ToolchainKind::Cl {
            rename_input_line(&out.stdout, input, &job.source)
        } else {
            out.stdout
        };
        Ok(CompileResult { exit_code, stdout, stderr: out.stderr, object })
    }
}

const OBJECT: &str = "output.obj";

/// Command line for compiling `input` (in the current directory) to `OBJECT`.
fn command_args(kind: ToolchainKind, job: &CompileJob, input: &str) -> Vec<String> {
    let mut args = Vec::new();
    if kind == ToolchainKind::ClangCl {
        let has_target =
            job.args.iter().any(|a| matches!(a.as_str(), "-target" | "-m32" | "-m64") || a.starts_with("--target="));
        if !has_target {
            args.push(format!("--target={}", job.target));
        }
        // Debug info should name the initiator's directory, not ours.
        args.push(format!("-fdebug-compilation-dir={}", job.cwd));
    }
    args.extend(job.args.iter().cloned());
    let lang = if job.lang == Lang::C { "/Tc" } else { "/Tp" };
    args.extend(["/nologo".into(), "/c".into(), format!("{lang}{input}"), format!("/Fo{OBJECT}")]);
    args
}

/// Options a job may not carry: they name files (to read or write) on this
/// machine, load code, or pass raw options past the driver. The initiator
/// never sends these; they would only come from a hostile client.
fn forbidden(a: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "/F",
        "/Y",
        "/I",
        "/imsvc",
        "/isystem",
        "/include",
        "/external:I",
        "/external:env",
        "/AI",
        "/B1",
        "/B2",
        "/Bx",
        "/Bk",
        "/Bl",
        "/link",
        "/clang:",
        "/Xclang",
        "/Xparser",
        "/fplugin",
        "/fprofile",
        "/fsanitize-ignorelist",
        "/fsanitize-blacklist",
        "/fcrash-diagnostics",
        "/ftime-trace",
        "/analyze",
        "/sourceDependencies",
        "/scanDependencies",
        "/doc",
        "/ifc",
        "/reference",
        "/headerUnit",
        "/MJ",
        "/winsysroot",
        "/vctoolsdir",
        "/winsdkdir",
        "/Tc",
        "/Tp",
        "/clr",
    ];
    // Still allowed although they start like the ones above: no file names.
    const ALLOWED: &[&str] = &["/FC", "/FS", "/analyze-"];
    if a.starts_with('@') || a == "--" {
        return true;
    }
    if !a.starts_with(['/', '-']) {
        // A second input file.
        return true;
    }
    let norm = format!("/{}", &a[1..]);
    if ALLOWED.contains(&norm.as_str()) {
        return false;
    }
    matches!(norm.as_str(), "/E" | "/P" | "/EP" | "/o" | "/c" | "/target")
        || PREFIXES.iter().any(|p| norm.starts_with(p))
}

/// Runs the compiler to learn its version (and, for `cl.exe`, its target).
fn probe(path: &Path, kind: ToolchainKind) -> Option<Tool> {
    let mut cmd = Command::new(path);
    if kind == ToolchainKind::ClangCl {
        cmd.arg("--version");
    }
    let out = cmd.stdin(Stdio::null()).output().ok()?;
    let (version, target) = match kind {
        ToolchainKind::ClangCl => {
            let (v, _) = parse_clang_cl_version(&String::from_utf8_lossy(&out.stdout))?;
            (v, String::new())
        }
        // cl.exe prints its banner to stderr when run without arguments.
        ToolchainKind::Cl => parse_cl_banner(&String::from_utf8_lossy(&out.stderr))?,
    };
    Some(Tool { path: path.to_path_buf(), info: Toolchain { kind, version, target } })
}

fn find_in_path(file: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(file)).find(|p| p.is_file())
}

/// `clang-cl`, else the newest versioned one (`clang-cl-18`, as Debian
/// and Ubuntu install it).
fn find_clang_cl() -> Option<PathBuf> {
    let exe = std::env::consts::EXE_SUFFIX;
    if let Some(p) = find_in_path(&format!("clang-cl{exe}")) {
        return Some(p);
    }
    let mut best: Option<(u32, PathBuf)> = None;
    for dir in std::env::split_paths(&std::env::var_os("PATH")?) {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(v) = name.strip_suffix(exe).unwrap_or(&name).strip_prefix("clang-cl-") else { continue };
            if let Ok(v) = v.parse::<u32>() {
                if best.as_ref().is_none_or(|(b, _)| v > *b) {
                    best = Some((v, e.path()));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

struct RemoveDir<'a>(&'a Path);

impl Drop for RemoveDir<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(compiler: &str, args: &[&str], lang: Lang) -> CompileJob {
        CompileJob {
            compiler: compiler.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            lang,
            source: "C:\\src\\a.cpp".into(),
            cwd: "C:\\src".into(),
            target: "x86_64-pc-windows-msvc19.38.33135".into(),
            preprocessed: b"int add(int a, int b) { return a + b; }\n".to_vec(),
            toolchain: None,
        }
    }

    #[test]
    fn rejects_file_options() {
        for bad in [
            "/FIx.h",
            "/Fo..\\x",
            "/Fd:x",
            "/Yupch.h",
            "/I",
            "-IC:\\x",
            "/B1",
            "/clang:-load",
            "-Xclang",
            "@rsp",
            "/link",
            "evil.c",
            "/Tcother.c",
            "-fplugin=x.so",
            "/external:I",
            "/c",
            "--",
        ] {
            assert!(forbidden(bad), "{bad}");
        }
        for ok in ["/O2", "/Z7", "/EHsc", "/std:c++20", "/FC", "-W4", "/MD", "/GL", "/analyze-", "/utf-8", "/DNDEBUG"] {
            assert!(!forbidden(ok), "{ok}");
        }
    }

    #[test]
    fn command_lines() {
        let j = job("clang-cl", &["/O2", "/Z7"], Lang::Cxx);
        assert_eq!(
            command_args(ToolchainKind::ClangCl, &j, "input.ii"),
            [
                "--target=x86_64-pc-windows-msvc19.38.33135",
                "-fdebug-compilation-dir=C:\\src",
                "/O2",
                "/Z7",
                "/nologo",
                "/c",
                "/Tpinput.ii",
                "/Fooutput.obj"
            ]
        );
        let j = job("cl", &["/O2"], Lang::C);
        assert_eq!(
            command_args(ToolchainKind::Cl, &j, "input.i"),
            ["/O2", "/nologo", "/c", "/Tcinput.i", "/Fooutput.obj"]
        );
        let j = job("clang-cl", &["-m32"], Lang::C);
        assert!(!command_args(ToolchainKind::ClangCl, &j, "input.i")[0].starts_with("--target"));
    }

    #[test]
    fn checks_toolchain_and_args() {
        let tools = Tools {
            clang_cl: Some(Tool {
                path: "clang-cl".into(),
                info: Toolchain { kind: ToolchainKind::ClangCl, version: "17".into(), target: String::new() },
            }),
            cl: None,
        };
        assert!(tools.check(&job("clang-cl", &["/O2"], Lang::C)).is_ok());
        assert!(tools.check(&job("cl", &["/O2"], Lang::C)).unwrap_err().contains("no cl"));
        assert!(tools.check(&job("clang-cl", &["/FIx.h"], Lang::C)).is_err());
        assert!(tools.check(&job("gcc", &[], Lang::C)).is_err());
        assert_eq!(tools.advertised().len(), 1);
    }

    /// Compiles with the real clang-cl when installed (skipped otherwise).
    #[test]
    fn clang_cl_compiles_coff() {
        let tools = detect(None, Some("none"));
        let Some(tool) = &tools.clang_cl else {
            eprintln!("clang-cl not found, skipping");
            return;
        };
        assert!(!tool.info.version.is_empty());
        let workdir = std::env::temp_dir().join(format!("corefarm-helper-msvc-{}", std::process::id()));
        fs::create_dir_all(&workdir).unwrap();
        for (target, magic) in
            [("x86_64-pc-windows-msvc19.38.33135", [0x64, 0x86]), ("aarch64-pc-windows-msvc19.38.33135", [0x64, 0xaa])]
        {
            let mut j = job("clang-cl", &["/O2", "/Z7"], Lang::Cxx);
            j.target = target.into();
            let res = tools.execute(&workdir, &j, &Cancel::default()).unwrap();
            assert_eq!(res.exit_code, 0, "{target}: {}", String::from_utf8_lossy(&res.stderr));
            assert_eq!(&res.object.unwrap()[..2], &magic, "{target}");
        }
        let res = tools.execute(&workdir, &job("clang-cl", &["/WX"], Lang::C), &Cancel::default()).unwrap();
        assert_eq!(res.exit_code, 0);
        let mut broken = job("clang-cl", &[], Lang::C);
        broken.preprocessed = b"int x = ;\n".to_vec();
        let res = tools.execute(&workdir, &broken, &Cancel::default()).unwrap();
        assert_ne!(res.exit_code, 0);
        assert!(res.object.is_none());
        let _ = fs::remove_dir_all(&workdir);
    }
}
