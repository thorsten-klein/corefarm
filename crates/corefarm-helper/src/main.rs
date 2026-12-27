//! `corefarm-helper`: compiles preprocessed sources sent by `corefarmd`.
//!
//! M0: the helper needs a compiler with the same name as the initiator's.
//! Target handling (any helper OS can serve any initiator OS):
//! - helper compiler targets the job's triple: compile as-is;
//! - otherwise, if both sides use clang: add `--target=<triple>`. The source is
//!   already preprocessed, so no target headers or SDK are needed;
//! - otherwise reject, and the initiator compiles locally.
//!
//! Each job runs in its own scratch directory, which is removed afterwards.
//!
//! SECURITY: M0 has no authentication and no TLS. Anyone who can reach the
//! listen address can make this machine run a compiler with chosen flags.
//! The argument checks below are a sanity filter, not a sandbox. Default
//! listen address is loopback; bind elsewhere only on a trusted network.

use std::collections::HashMap;
use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio, exit};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use corefarm_proto::{
    CompileJob, CompileResult, HelperReply, HelperRequest, PROTOCOL_VERSION, compiler_basename, exit_code,
    normalize_triple, read_frame, write_frame,
};

const USAGE: &str = "\
usage: corefarm-helper [--listen ADDR] [--slots N] [--workdir DIR]

  --listen ADDR   TCP address to listen on (default: 127.0.0.1:7700)
  --slots N       concurrent compile jobs (default: number of CPUs)
  --workdir DIR   scratch space for jobs (default: $TMPDIR/corefarm-helper)";

struct Config {
    listen: String,
    slots: usize,
    workdir: PathBuf,
}

fn parse_args() -> Result<Config> {
    let mut cfg = Config {
        listen: "127.0.0.1:7700".into(),
        slots: thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
        workdir: std::env::temp_dir().join("corefarm-helper"),
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut value = || it.next().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--listen" => cfg.listen = value()?,
            "--slots" => cfg.slots = value()?.parse().context("--slots")?,
            "--workdir" => cfg.workdir = value()?.into(),
            "-h" | "--help" => {
                println!("{USAGE}");
                exit(0);
            }
            other => bail!("unknown argument: {other}\n{USAGE}"),
        }
    }
    if cfg.slots == 0 {
        bail!("--slots must be at least 1");
    }
    Ok(cfg)
}

struct Slots {
    free: Mutex<usize>,
    cv: Condvar,
}

struct SlotGuard<'a>(&'a Slots);

impl Slots {
    fn acquire(&self) -> SlotGuard<'_> {
        let mut free = self.free.lock().unwrap();
        while *free == 0 {
            free = self.cv.wait(free).unwrap();
        }
        *free -= 1;
        SlotGuard(self)
    }
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap() += 1;
        self.0.cv.notify_one();
    }
}

/// What a compiler on this machine is, probed once per compiler name.
#[derive(Clone)]
struct CompilerInfo {
    triple: String,
    is_clang: bool,
}

struct Shared {
    slots: Slots,
    workdir: PathBuf,
    compilers: Mutex<HashMap<String, Option<CompilerInfo>>>,
}

impl Shared {
    fn compiler_info(&self, compiler: &str) -> Option<CompilerInfo> {
        if let Some(info) = self.compilers.lock().unwrap().get(compiler) {
            return info.clone();
        }
        let info = probe_compiler(compiler);
        self.compilers.lock().unwrap().insert(compiler.to_owned(), info.clone());
        info
    }

    /// Extra flags so that `compiler` produces objects for the job's target,
    /// or the reason why it can't.
    fn target_args(&self, job: &CompileJob) -> Result<Vec<String>, String> {
        let compiler = compiler_basename(&job.compiler);
        if job.target.is_empty() {
            return Err("job has no target triple".into());
        }
        let info = self.compiler_info(compiler).ok_or_else(|| format!("{compiler} is not usable on this helper"))?;
        if normalize_triple(&info.triple) == normalize_triple(&job.target) {
            return Ok(Vec::new());
        }
        // Only retarget when the initiator also uses clang: gcc flags may not
        // be accepted by clang, and that would surface as a build error.
        if info.is_clang && compiler.contains("clang") {
            let has_target = job.args.iter().any(|a| a == "-target" || a.starts_with("--target="));
            return Ok(if has_target { Vec::new() } else { vec![format!("--target={}", job.target)] });
        }
        Err(format!("{compiler} here targets {}, job needs {}", info.triple, job.target))
    }
}

fn probe_compiler(compiler: &str) -> Option<CompilerInfo> {
    let run = |arg: &str| {
        Command::new(compiler)
            .arg(arg)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let triple = run("-dumpmachine")?.trim().to_owned();
    let is_clang = run("--version")?.contains("clang");
    (!triple.is_empty()).then_some(CompilerInfo { triple, is_clang })
}

/// Accepts gcc/g++/cc/c++/clang/clang++ (any case), optionally with a target prefix
/// (`x86_64-linux-gnu-gcc`) and/or version suffix (`gcc-13`, `clang-17.0`).
fn is_allowed_compiler(name: &str) -> bool {
    let name = &name.to_ascii_lowercase();
    const NAMES: &[&str] = &["gcc", "g++", "cc", "c++", "clang", "clang++"];
    let base = match name.rsplit_once('-') {
        Some((b, v)) if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.') => b,
        _ => name,
    };
    NAMES.iter().any(|n| base == *n || base.strip_suffix(n).is_some_and(|p| p.ends_with('-')))
}

fn validate(job: &CompileJob) -> Result<(), String> {
    if !is_allowed_compiler(compiler_basename(&job.compiler)) {
        return Err(format!("compiler {:?} is not allowed", job.compiler));
    }
    const FORBIDDEN_PREFIXES: &[&str] =
        &["-fplugin", "-specs", "-B", "-wrapper", "--sysroot", "-save-temps", "-Xclang", "@"];
    for a in &job.args {
        if matches!(a.as_str(), "-o" | "-c" | "-x") || FORBIDDEN_PREFIXES.iter().any(|p| a.starts_with(p)) {
            return Err(format!("argument {a:?} is not allowed"));
        }
    }
    Ok(())
}

struct RemoveDirOnDrop<'a>(&'a Path);

impl Drop for RemoveDirOnDrop<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0);
    }
}

fn execute(workdir: &Path, job: &CompileJob, target_args: &[String]) -> Result<CompileResult> {
    static NEXT_JOB: AtomicU64 = AtomicU64::new(0);
    let dir = workdir.join(format!("job-{}-{}", std::process::id(), NEXT_JOB.fetch_add(1, Ordering::Relaxed)));
    fs::create_dir(&dir).with_context(|| format!("create {}", dir.display()))?;
    let _cleanup = RemoveDirOnDrop(&dir);

    let input = dir.join(format!("input.{}", job.lang.preprocessed_ext()));
    fs::write(&input, &job.preprocessed).context("write preprocessed input")?;
    let object = dir.join("output.o");

    let compiler = compiler_basename(&job.compiler);
    let out = Command::new(compiler)
        .args(target_args)
        .args(&job.args)
        .arg("-x")
        .arg(job.lang.preprocessed_x())
        .arg(&input)
        .arg("-c")
        .arg("-o")
        .arg(&object)
        // Debug info should name the initiator's directory, not our scratch dir.
        .arg(format!("-fdebug-prefix-map={}={}", dir.display(), job.cwd))
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot run {compiler}"))?;

    let exit_code = exit_code(out.status);
    let object = if exit_code == 0 { Some(fs::read(&object).context("read object file")?) } else { None };
    Ok(CompileResult { exit_code, stdout: out.stdout, stderr: out.stderr, object })
}

fn handle_conn(sh: &Shared, mut s: TcpStream) -> Result<()> {
    s.set_nodelay(true)?;
    let peer = s.peer_addr()?;
    let HelperRequest::Compile { version, job } = read_frame(&mut s)?;

    let reply = if version != PROTOCOL_VERSION {
        HelperReply::Rejected(format!("protocol version {version} not supported (helper speaks {PROTOCOL_VERSION})"))
    } else if let Err(why) = validate(&job).and_then(|()| sh.target_args(&job).map(|_| ())) {
        HelperReply::Rejected(why)
    } else {
        let target_args = sh.target_args(&job).unwrap_or_default();
        let _slot = sh.slots.acquire();
        let start = Instant::now();
        match execute(&sh.workdir, &job, &target_args) {
            Ok(res) => {
                eprintln!(
                    "[corefarm-helper] {peer} {} exit={} {}ms",
                    job.source,
                    res.exit_code,
                    start.elapsed().as_millis()
                );
                HelperReply::Done(res)
            }
            Err(e) => HelperReply::Rejected(format!("{e:#}")),
        }
    };
    if let HelperReply::Rejected(why) = &reply {
        eprintln!("[corefarm-helper] {peer} {} rejected: {why}", job.source);
    }
    write_frame(&mut s, &reply)
}

fn run() -> Result<()> {
    let cfg = parse_args()?;
    fs::create_dir_all(&cfg.workdir).with_context(|| format!("create {}", cfg.workdir.display()))?;
    let listener = TcpListener::bind(&cfg.listen).with_context(|| format!("bind {}", cfg.listen))?;
    let local = listener.local_addr()?;
    eprintln!("[corefarm-helper] listening on {local} (slots: {})", cfg.slots);
    if !local.ip().is_loopback() {
        eprintln!(
            "[corefarm-helper] WARNING: no authentication or TLS in M0. Anyone who can reach {local} \
             can run compilers on this machine. Use only on a trusted network."
        );
    }

    let shared = Arc::new(Shared {
        slots: Slots { free: Mutex::new(cfg.slots), cv: Condvar::new() },
        workdir: cfg.workdir,
        compilers: Mutex::new(HashMap::new()),
    });
    for conn in listener.incoming() {
        let s = match conn {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[corefarm-helper] accept: {e}");
                continue;
            }
        };
        let shared = Arc::clone(&shared);
        thread::spawn(move || {
            if let Err(e) = handle_conn(&shared, s) {
                eprintln!("[corefarm-helper] connection: {e:#}");
            }
        });
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("corefarm-helper: {e:#}");
        exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corefarm_proto::Lang;

    #[test]
    fn compiler_allowlist() {
        for ok in
            ["gcc", "g++", "cc", "c++", "clang", "clang++", "gcc-13", "clang-17.0", "x86_64-linux-gnu-gcc-12", "GCC"]
        {
            assert!(is_allowed_compiler(ok), "{ok}");
        }
        for bad in ["sh", "python3", "bash", "gccx", "evilgcc", "rm", "gcc-", "ld"] {
            assert!(!is_allowed_compiler(bad), "{bad}");
        }
    }

    fn job(compiler: &str, args: &[&str]) -> CompileJob {
        CompileJob {
            compiler: compiler.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            lang: Lang::C,
            source: "a.c".into(),
            cwd: "/src".into(),
            target: "x86_64-linux-gnu".into(),
            preprocessed: Vec::new(),
        }
    }

    #[test]
    fn rejects_dangerous_args() {
        assert!(validate(&job("/usr/bin/gcc", &["-O2", "-g", "-Wall"])).is_ok());
        assert!(validate(&job("sh", &[])).is_err());
        for bad in ["-o", "-fplugin=x.so", "-B/tmp", "-specs=x", "@rsp", "-wrapper"] {
            assert!(validate(&job("gcc", &[bad])).is_err(), "{bad}");
        }
    }

    /// Compiles one preprocessed function for each major target with the
    /// local clang and checks the object format. This is what lets a helper
    /// on any OS serve initiators on any OS. Skipped when clang is missing.
    #[test]
    fn clang_cross_targets() {
        let shared = Shared {
            slots: Slots { free: Mutex::new(1), cv: Condvar::new() },
            workdir: std::env::temp_dir().join(format!("corefarm-helper-test-{}", std::process::id())),
            compilers: Mutex::new(HashMap::new()),
        };
        if shared.compiler_info("clang").is_none() {
            eprintln!("clang not found, skipping");
            return;
        }
        fs::create_dir_all(&shared.workdir).unwrap();

        // (initiator triple, object file magic)
        let cases: &[(&str, &[u8])] = &[
            ("x86_64-linux-gnu", b"\x7fELF"),
            ("aarch64-linux-gnu", b"\x7fELF"),
            ("x86_64-pc-windows-msvc", &[0x64, 0x86]), // COFF machine AMD64
            ("arm64-apple-darwin", &[0xcf, 0xfa, 0xed, 0xfe]), // Mach-O 64-bit
        ];
        for (triple, magic) in cases {
            let mut j = job("clang", &["-O2"]);
            j.target = triple.to_string();
            j.preprocessed = b"# 1 \"add.c\"\nint add(int a, int b) { return a + b; }\n".to_vec();
            let target_args = shared.target_args(&j).unwrap();
            let res = execute(&shared.workdir, &j, &target_args).unwrap();
            assert_eq!(res.exit_code, 0, "{triple}: {}", String::from_utf8_lossy(&res.stderr));
            let obj = res.object.unwrap();
            assert!(obj.starts_with(magic), "{triple}: unexpected object header {:02x?}", &obj[..4]);
        }

        // gcc jobs are never retargeted.
        let mut j = job("gcc", &[]);
        j.target = "riscv64-unknown-elf".into();
        if shared.compiler_info("gcc").is_some() {
            assert!(shared.target_args(&j).is_err());
        }
        let _ = fs::remove_dir_all(&shared.workdir);
    }
}
