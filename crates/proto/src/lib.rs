//! Wire protocol shared by `corefarm`, `corefarmd` and `corefarm-helper`.
//!
//! Every message is one frame: a big-endian `u32` length followed by that many
//! bytes of bincode-encoded payload.
//!
//! Conversations:
//!
//! ```text
//! stub  -> corefarmd    Acquire{source}
//! corefarmd  -> stub    RunLocal                      (stub runs compiler, holds socket open, EOF frees slot)
//!               |  RunRemote
//! stub  -> corefarmd    Compile(job)                  (only after RunRemote)
//! corefarmd  -> helper  HelperRequest::Compile{version, job}
//! helper-> corefarmd    HelperReply::Done(result) | Rejected(reason)
//! corefarmd  -> stub    Done(result) | Fallback(reason)   (Fallback: stub compiles locally)
//! ```

use std::io::{Read, Write};
use std::process::ExitStatus;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Bumped on any incompatible change to the helper protocol.
pub const PROTOCOL_VERSION: u32 = 1;

/// Upper bound for a single frame. Protects against garbage length headers.
const MAX_FRAME: usize = 1 << 30;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    C,
    Cxx,
}

impl Lang {
    /// Value for `-x` when compiling already-preprocessed source.
    pub fn preprocessed_x(self) -> &'static str {
        match self {
            Lang::C => "cpp-output",
            Lang::Cxx => "c++-cpp-output",
        }
    }

    /// Conventional file extension of preprocessed source.
    pub fn preprocessed_ext(self) -> &'static str {
        match self {
            Lang::C => "i",
            Lang::Cxx => "ii",
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CompileJob {
    /// Compiler as invoked on the initiator, e.g. `gcc` or `/usr/bin/g++-13`.
    /// The helper only uses its file name and resolves it via its own `PATH`.
    pub compiler: String,
    /// Flags for the compile phase only: no preprocessor flags, no input, no `-c`/`-o`.
    pub args: Vec<String>,
    pub lang: Lang,
    /// Source path as given on the command line. Used for logging only.
    pub source: String,
    /// Initiator working directory. Used to map debug-info paths back.
    pub cwd: String,
    /// Target triple of the initiator's compiler (`compiler -dumpmachine`),
    /// e.g. `x86_64-linux-gnu`. The helper must produce objects for it.
    pub target: String,
    /// Output of `compiler -E` on the initiator.
    pub preprocessed: Vec<u8>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CompileResult {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Object file contents. `None` when compilation failed.
    pub object: Option<Vec<u8>>,
}

/// Messages from `corefarm` to `corefarmd`.
#[derive(Serialize, Deserialize, Debug)]
pub enum StubMsg {
    Acquire { source: String },
    Compile(CompileJob),
}

/// Messages from `corefarmd` to `corefarm`.
#[derive(Serialize, Deserialize, Debug)]
pub enum DaemonMsg {
    RunLocal,
    RunRemote,
    Done(CompileResult),
    Fallback(String),
}

/// Messages from `corefarmd` to `corefarm-helper`. One request per TCP connection.
#[derive(Serialize, Deserialize, Debug)]
pub enum HelperRequest {
    Compile { version: u32, job: CompileJob },
}

/// Messages from `corefarm-helper` to `corefarmd`.
#[derive(Serialize, Deserialize, Debug)]
pub enum HelperReply {
    Done(CompileResult),
    /// The helper refused or could not run the job; the initiator should compile locally.
    Rejected(String),
}

pub fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> Result<()> {
    let buf = bincode::serialize(msg).context("encode frame")?;
    if buf.len() > MAX_FRAME {
        bail!("frame too large: {} bytes", buf.len());
    }
    w.write_all(&(buf.len() as u32).to_be_bytes())?;
    w.write_all(&buf)?;
    w.flush()?;
    Ok(())
}

pub fn read_frame<R: Read, T: DeserializeOwned>(r: &mut R) -> Result<T> {
    let mut header = [0u8; 4];
    r.read_exact(&mut header).context("read frame header")?;
    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_FRAME {
        bail!("frame too large: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).context("read frame body")?;
    bincode::deserialize(&buf).context("decode frame")
}

/// Local transport between `corefarm` and `corefarmd`.
///
/// Unix: a unix socket (path endpoint). Windows: loopback TCP (`host:port`
/// endpoint), because Rust's std has no unix sockets there.
pub mod ipc {
    use std::io;

    #[cfg(unix)]
    pub use std::os::unix::net::{UnixListener as LocalListener, UnixStream as LocalStream};

    #[cfg(not(unix))]
    pub use std::net::{TcpListener as LocalListener, TcpStream as LocalStream};

    pub fn connect(endpoint: &str) -> io::Result<LocalStream> {
        LocalStream::connect(endpoint)
    }

    pub fn bind(endpoint: &str) -> io::Result<LocalListener> {
        LocalListener::bind(endpoint)
    }

    /// `$COREFARM_SOCKET` if set. Otherwise, on unix `$XDG_RUNTIME_DIR/corefarm.sock`
    /// (a per-user 0700 directory) or `/tmp/corefarm-<uid>.sock`; on Windows
    /// `127.0.0.1:7799`.
    pub fn default_endpoint() -> String {
        if let Some(p) = std::env::var("COREFARM_SOCKET").ok().filter(|p| !p.is_empty()) {
            return p;
        }
        default_platform_endpoint()
    }

    #[cfg(unix)]
    fn default_platform_endpoint() -> String {
        use std::os::unix::fs::MetadataExt;
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
            return std::path::Path::new(&dir).join("corefarm.sock").to_string_lossy().into_owned();
        }
        let uid = std::fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(0);
        format!("/tmp/corefarm-{uid}.sock")
    }

    #[cfg(not(unix))]
    fn default_platform_endpoint() -> String {
        "127.0.0.1:7799".into()
    }
}

/// Exit code of a finished process; on unix, death by signal N maps to 128+N
/// like a shell does.
pub fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    status.code().unwrap_or(1)
}

/// File name of a compiler path from any OS, without `.exe`:
/// `C:\mingw\bin\gcc.exe` and `/usr/bin/gcc` both give `gcc`.
pub fn compiler_basename(compiler: &str) -> &str {
    let name = compiler.rsplit(['/', '\\']).next().unwrap_or(compiler);
    match name.len().checked_sub(4) {
        Some(i) if name.is_char_boundary(i) && name[i..].eq_ignore_ascii_case(".exe") => &name[..i],
        _ => name,
    }
}

/// Canonical form of a target triple, so spellings of the same target compare
/// equal: `x86_64-pc-linux-gnu` = `x86_64-linux-gnu`,
/// `arm64-apple-darwin23.4.0` = `aarch64-apple-macosx14.0`.
pub fn normalize_triple(triple: &str) -> String {
    let mut parts = triple.trim().split('-');
    let arch = match parts.next().unwrap_or("") {
        "arm64" => "aarch64",
        "amd64" => "x86_64",
        a => a,
    };
    let mut out = vec![arch.to_owned()];
    for p in parts {
        if matches!(p, "pc" | "unknown" | "apple" | "none") {
            continue;
        }
        let p = p.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
        out.push(if matches!(p, "macos" | "macosx") { "darwin".into() } else { p.to_owned() });
    }
    out.join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        let job = CompileJob {
            compiler: "gcc".into(),
            args: vec!["-O2".into()],
            lang: Lang::C,
            source: "a.c".into(),
            cwd: "/src".into(),
            target: "x86_64-linux-gnu".into(),
            preprocessed: b"int x;".to_vec(),
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &StubMsg::Compile(job)).unwrap();
        let back: StubMsg = read_frame(&mut buf.as_slice()).unwrap();
        match back {
            StubMsg::Compile(j) => {
                assert_eq!(j.args, ["-O2"]);
                assert_eq!(j.preprocessed, b"int x;");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn rejects_oversized_header() {
        let buf = u32::MAX.to_be_bytes();
        assert!(read_frame::<_, DaemonMsg>(&mut buf.as_slice()).is_err());
    }

    #[test]
    fn compiler_basename_any_os() {
        assert_eq!(compiler_basename("gcc"), "gcc");
        assert_eq!(compiler_basename("/usr/bin/g++-13"), "g++-13");
        assert_eq!(compiler_basename(r"C:\LLVM\bin\clang.exe"), "clang");
        assert_eq!(compiler_basename(r"C:\mingw64\bin\GCC.EXE"), "GCC");
    }

    #[test]
    fn triple_normalization() {
        let same = |a: &str, b: &str| assert_eq!(normalize_triple(a), normalize_triple(b), "{a} vs {b}");
        same("x86_64-linux-gnu", "x86_64-pc-linux-gnu");
        same("x86_64-linux-gnu", "x86_64-unknown-linux-gnu");
        same("arm64-apple-darwin23.4.0", "aarch64-apple-macosx14.0");
        assert_ne!(normalize_triple("x86_64-linux-gnu"), normalize_triple("aarch64-linux-gnu"));
        assert_ne!(normalize_triple("x86_64-linux-gnu"), normalize_triple("x86_64-pc-windows-msvc"));
        assert_ne!(normalize_triple("x86_64-apple-darwin"), normalize_triple("aarch64-apple-darwin"));
    }

    /// Locks the wire format: initiators and helpers on different OSes and
    /// CPU architectures must produce identical bytes. If this fails, the
    /// protocol changed: bump PROTOCOL_VERSION and update the expected bytes.
    #[test]
    fn wire_format_is_stable() {
        let req = HelperRequest::Compile {
            version: 1,
            job: CompileJob {
                compiler: "cc".into(),
                args: vec!["-O2".into()],
                lang: Lang::Cxx,
                source: "a.c".into(),
                cwd: "/w".into(),
                target: "x".into(),
                preprocessed: vec![0xAB],
            },
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &req).unwrap();
        let hex: String = buf.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, GOLDEN_HELPER_REQUEST);
    }

    const GOLDEN_HELPER_REQUEST: &str = "00000050000000000100000002000000000000006363010000000000000003000000000000002d4f32010000000300000000000000612e6302000000000000002f770100000000000000780100000000000000ab";
}
