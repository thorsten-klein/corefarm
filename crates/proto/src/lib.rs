//! Wire protocol shared by `corefarm`, `corefarmd` and `corefarm-helper`.
//!
//! Every message is one frame: a big-endian `u32` length followed by that many
//! bytes of bincode-encoded payload (little-endian, fixed-width integers).
//!
//! Conversations:
//!
//! ```text
//! stub      -> corefarmd  Acquire{label, modes} | AcquireMsvc{..} | AcquireGcc{label, modes, need}
//! corefarmd -> stub       RunLocal | RunLocalBecause(reason)
//!                                                  (stub runs locally, holds socket; EOF frees slot)
//!                       | RunRemote(mode)
//! stub      -> corefarmd  Compile(job) | Exec(job) | ExecScoped{job, scope} (matching mode)
//! corefarmd -> stub       Done(result) | ExecDone(result) | Fallback(reason)
//!                       | Speculate(reason), then one of the above later: the
//!                         stub also starts the job locally and keeps whichever
//!                         result comes first (it sends LocalDone if local won)
//!
//! stub      -> corefarmd  Capacity  -> DaemonMsg::Capacity{local, remote}
//!
//! (from `corefarm run` builds, the first stub message is wrapped in Tagged{build, msg})
//!
//! doctor    -> corefarmd  Status{cwd, paths}       -> Status(daemon status)
//!
//! corefarmd -> helper     Hello{version}                       -> HelperReply::Hello(info)
//! corefarmd -> helper     Compile{version, job}                -> HelperReply::Working (repeated)
//!                                                                 then Done | Rejected
//! corefarmd -> helper     Exec{version, job}
//! helper    -> corefarmd  ExecEvent::Fs(req)  ... corefarmd -> helper FsReply   (repeated)
//!                       | ExecEvent::Working                   (repeated)
//! helper    -> corefarmd  ExecEvent::Done(result) | Rejected(reason)
//! ```
//!
//! One helper request per TCP connection. While a job runs, the helper sends
//! `Working` at least every [`HEARTBEAT`], so `corefarmd` notices a stopped
//! or unreachable helper within seconds instead of waiting for the job timeout.

use std::io::{Read, Write};
use std::process::ExitStatus;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub mod chunk;
pub mod cli;
pub mod config;
pub mod failover;
pub mod gcc;
#[cfg(feature = "tls")]
pub mod join;
pub mod machine;
pub mod msvc;
#[cfg(feature = "tls")]
pub mod names;
pub mod pki;
#[cfg(feature = "tls")]
pub mod revocation;
#[cfg(feature = "service")]
pub mod service;
pub mod status;
#[cfg(feature = "tls")]
pub mod tls;
pub mod update;
#[cfg(feature = "tls")]
pub mod updater;

/// Prefix of a helper's rejection while it doesn't take jobs (schedule, load,
/// disabled), so initiators skip it for a while instead of retrying each job.
pub const PAUSED_PREFIX: &str = "paused: ";

/// Version of this build, for example `0.2.0` or `0.2.1-dev.57.gabc1234`. It
/// comes from the git tags, see `build.rs` and `packaging/version.sh`.
pub const VERSION: &str = env!("COREFARM_VERSION");

/// Bumped on any incompatible change to the helper protocol.
pub const PROTOCOL_VERSION: u32 = 7;

/// How often a helper says it is still working on a job (protocol 5).
pub const HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(2);

/// Upper bound for a single frame. Protects against garbage length headers.
const MAX_FRAME: usize = 1 << 30;

/// Content hash (BLAKE3) used for the helper's content-addressed cache.
pub type Digest = [u8; 32];

pub fn digest(data: &[u8]) -> Digest {
    *blake3::hash(data).as_bytes()
}

pub fn digest_hex(d: &Digest) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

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

// ---------------------------------------------------------------------------
// Mode 1 (M0): preprocessed compile. Works across OSes and architectures.
// ---------------------------------------------------------------------------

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
    /// GCC jobs (protocol 6): the toolchain to compile with. The helper runs
    /// its matching toolchain by path instead of looking `compiler` up.
    pub toolchain: Option<gcc::GccNeed>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CompileResult {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Object file contents. `None` when compilation failed.
    pub object: Option<Vec<u8>>,
}

// ---------------------------------------------------------------------------
// Mode 2 (M1+): sandboxed exec. The helper runs the initiator's own command
// and binaries inside a sandbox whose root file system is served, file by
// file, by the initiator. Requires same OS and architecture on both sides.
// ---------------------------------------------------------------------------

/// How a remote job is run.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Preprocess locally, compile remotely (any OS/arch combination).
    Compile,
    /// Run the original command in a sandbox on the helper (same OS/arch).
    Exec,
}

/// Which modes a stub can offer for one job.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modes {
    pub compile: bool,
    pub exec: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub arch: String,
}

impl Platform {
    pub fn current() -> Self {
        Platform { os: std::env::consts::OS.into(), arch: std::env::consts::ARCH.into() }
    }
}

/// Helper capabilities, the answer to `HelperRequest::Hello`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct HelperInfo {
    pub version: u32,
    pub platform: Platform,
    /// Whether this helper can run `Exec` jobs (Linux with user namespaces,
    /// FUSE and overlayfs available).
    pub sandbox: bool,
    pub slots: u32,
    /// MSVC-compatible compilers (`clang-cl`, `cl.exe`) for MSVC compile jobs.
    pub toolchains: Vec<msvc::Toolchain>,
    /// GCC toolchains for compile jobs (protocol 6).
    pub gcc_toolchains: Vec<gcc::GccToolchain>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ExecJob {
    /// Command line. `argv[0]` is an absolute path on the initiator.
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Absolute working directory on the initiator.
    pub cwd: String,
    /// Initiator user and group. Files they own appear owned by the sandbox user.
    pub uid: u32,
    pub gid: u32,
    pub umask: u32,
    /// Short description for logs.
    pub label: String,
    /// Identifies one `corefarmd` instance. Metadata of `immutable` paths may
    /// be cached by the helper across jobs of the same session.
    pub session: u64,
    /// Path prefixes whose contents don't change during a session (system dirs).
    pub immutable: Vec<String>,
    /// The job's project root on the initiator; outputs may only land below it.
    pub project: String,
    /// The initiator asks for network access. The sandbox otherwise runs the
    /// job in its own network namespace with only loopback; the helper grants
    /// the request only if its own `allow_network` setting permits it.
    pub allow_network: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    File,
    Dir,
    Symlink,
    /// Sockets, FIFOs, devices: not served.
    Other,
    /// Exists on the initiator but is not exported. Only appears in listings,
    /// so a helper can tell `corefarmd` when a job tries to use it.
    Denied,
    /// An unexported directory the job may pass through but not list, so
    /// lookups of paths below it (`$PATH` entries under `/home`, say) can be
    /// answered one by one: missing paths are harmless, existing ones are
    /// denied.
    Opaque,
}

/// File metadata as seen on the initiator (`lstat`, symlinks not followed).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Meta {
    pub kind: FileKind,
    pub size: u64,
    /// Permission bits (`st_mode & 0o7777`).
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime_ns: i64,
    /// Symlink target.
    pub target: Option<String>,
    /// Content hash of regular files.
    pub hash: Option<Digest>,
}

/// File content, zstd-compressed when that saves space.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    pub raw_len: u64,
    pub compressed: bool,
    pub data: Vec<u8>,
}

impl Blob {
    pub fn pack(raw: &[u8]) -> Blob {
        if raw.len() >= 256 {
            if let Ok(c) = zstd::bulk::compress(raw, 1) {
                if c.len() < raw.len() {
                    return Blob { raw_len: raw.len() as u64, compressed: true, data: c };
                }
            }
        }
        Blob { raw_len: raw.len() as u64, compressed: false, data: raw.to_vec() }
    }

    pub fn unpack(self) -> Result<Vec<u8>> {
        if !self.compressed {
            return Ok(self.data);
        }
        let len = usize::try_from(self.raw_len).context("blob too large")?;
        if len > MAX_FRAME * 4 {
            bail!("blob too large: {len} bytes");
        }
        let out = zstd::bulk::decompress(&self.data, len).context("decompress blob")?;
        if out.len() != len {
            bail!("blob length mismatch: {} != {len}", out.len());
        }
        Ok(out)
    }
}

/// File system requests from the helper's sandbox to the initiator.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum FsRequest {
    Stat(String),
    ReadDir(String),
    /// Read a whole regular file. `hash` is what `Stat` reported; the reply
    /// fails with `ESTALE` if the content changed since.
    Read {
        path: String,
        hash: Option<Digest>,
    },
    /// Block list of a large file (see [`chunk`]). `hash` is the whole-file
    /// hash from `Stat`; the reply fails with `ESTALE` if it changed.
    Blocks {
        path: String,
        hash: Digest,
    },
    /// Some blocks of a file. Each must still hash to the given value, or the
    /// reply fails with `ESTALE`.
    ReadBlocks {
        path: String,
        blocks: Vec<chunk::BlockRange>,
    },
}

/// Errors are `errno` values.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum FsReply {
    Stat(Result<Meta, i32>),
    ReadDir(Result<Vec<(String, Meta)>, i32>),
    Read(Result<Blob, i32>),
    Blocks(Result<Vec<chunk::BlockRef>, i32>),
    /// One blob per requested block, in request order.
    ReadBlocks(Result<Vec<Blob>, i32>),
}

/// A file system change made by a sandboxed job, applied on the initiator.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum Output {
    File { path: String, mode: u32, data: Blob },
    Dir { path: String, mode: u32 },
    Symlink { path: String, target: String },
    Deleted { path: String },
}

impl Output {
    pub fn path(&self) -> &str {
        match self {
            Output::File { path, .. }
            | Output::Dir { path, .. }
            | Output::Symlink { path, .. }
            | Output::Deleted { path } => path,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub outputs: Vec<Output>,
}

/// Messages from the helper to `corefarmd` while an `Exec` job runs.
#[derive(Serialize, Deserialize, Debug)]
pub enum ExecEvent {
    Fs(FsRequest),
    Done(ExecResult),
    Rejected(String),
    /// Heartbeat: the job is still running (protocol 5).
    Working,
}

// ---------------------------------------------------------------------------
// Envelopes
// ---------------------------------------------------------------------------

/// Messages from `corefarm` to `corefarmd`.
#[derive(Serialize, Deserialize, Debug)]
pub enum StubMsg {
    Acquire {
        label: String,
        modes: Modes,
    },
    Compile(CompileJob),
    Exec(ExecJob),
    /// Sent instead of `Acquire` after a result cache hit, for logs and stats.
    CacheHit {
        label: String,
    },
    /// `Acquire` for an MSVC compile: only helpers with a suitable toolchain qualify.
    AcquireMsvc {
        label: String,
        modes: Modes,
        need: msvc::ToolchainNeed,
    },
    /// Sent before closing the connection after a job ran on a local slot,
    /// so the daemon can report whether it succeeded.
    LocalDone {
        exit_code: i32,
    },
    /// `Acquire` for a GCC compile (protocol 6): compile mode only on helpers
    /// with a matching toolchain.
    AcquireGcc {
        label: String,
        modes: Modes,
        need: gcc::GccNeed,
    },
    /// `Exec` plus per-build settings from the stub's environment.
    ExecScoped {
        job: ExecJob,
        scope: JobScope,
    },
    /// Asks for the slots this daemon can use; answered with `DaemonMsg::Capacity`.
    Capacity,
    /// Any of the messages above, from a wrapper started by `corefarm run`:
    /// the job belongs to this build.
    Tagged {
        build: status::BuildTag,
        msg: Box<StubMsg>,
    },
    /// From `corefarm doctor`: answered with [`DaemonMsg::Status`]. `paths`
    /// are checked against what sandboxed jobs started in `cwd` may read.
    Status {
        cwd: String,
        paths: Vec<String>,
    },
}

/// Sent behind [`StubMsg::ExecScoped`] (see [`write_frame_with`]).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExecRules {
    /// A test (`remote_tests`): never started a second time because it failed or is slow.
    pub test: bool,
}

/// Per-build settings a stub sends with an exec job (`COREFARM_PROJECT_ROOT`,
/// `COREFARM_EXPORT`). The daemon only accepts them from its own user (the
/// local socket is private).
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct JobScope {
    /// Project root to use instead of the detected one.
    pub project: Option<String>,
    /// Extra directories the job may read.
    pub exports: Vec<String>,
}

/// Messages from `corefarmd` to `corefarm`.
#[derive(Serialize, Deserialize, Debug)]
pub enum DaemonMsg {
    RunLocal,
    RunRemote(Mode),
    Done(CompileResult),
    ExecDone(ExecResult),
    Fallback(String),
    /// The remote job is late (slow or vanished helper): start it locally as
    /// well and use whichever result comes first. The remote result, or a
    /// `Fallback`, may still follow.
    Speculate(String),
    /// `RunLocal`, because no helper can take the job (protocol 6), e.g. none
    /// has a matching toolchain. The stub reports the reason.
    RunLocalBecause(String),
    /// Slots: local ones, and those of helpers that are up right now.
    Capacity {
        local: u32,
        remote: u32,
    },
    Status(Box<status::DaemonStatus>),
}

/// Messages from `corefarmd` to `corefarm-helper`. One request per TCP connection.
/// `Compile` must stay the first variant (golden wire test).
#[derive(Serialize, Deserialize, Debug)]
pub enum HelperRequest {
    Compile { version: u32, job: CompileJob },
    Hello { version: u32 },
    Exec { version: u32, job: ExecJob },
}

/// Messages from `corefarm-helper` to `corefarmd`.
#[derive(Serialize, Deserialize, Debug)]
pub enum HelperReply {
    Done(CompileResult),
    /// The helper refused or could not run the job; the initiator should compile locally.
    Rejected(String),
    Hello(HelperInfo),
    /// Heartbeat while a compile job waits or runs (protocol 5).
    Working,
}

// ---------------------------------------------------------------------------
// Coordinator protocol
// ---------------------------------------------------------------------------

/// How a job ended, as reported to the coordinator.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum JobOutcome {
    Local,
    Remote {
        helper: String,
        mode: Mode,
    },
    Cached,
    Fallback(String),
    /// A remote attempt on `helper` failed; the job then ran locally.
    FallbackFrom {
        helper: String,
        reason: String,
    },
}

/// One finished job, reported by `corefarmd` to the coordinator (protocol 3;
/// still decoded by the coordinator, see [`JobReport`]).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct JobRecord {
    pub label: String,
    pub outcome: JobOutcome,
    pub millis: u64,
    /// File content served to the helper (exec mode).
    pub served_bytes: u64,
    /// Seconds since the Unix epoch, when the job finished.
    pub finished: u64,
}

/// One finished job with what the build monitor's timeline needs.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct JobReport {
    pub label: String,
    pub outcome: JobOutcome,
    /// Milliseconds since the Unix epoch, when the job got its slot.
    pub started_ms: u64,
    pub millis: u64,
    /// File content served to the helper (exec mode).
    pub served_bytes: u64,
    /// Slot index on the machine that ran the job: a local slot of the
    /// initiator, or a slot of the helper in `outcome`. `None` for cache hits.
    pub lane: Option<u32>,
    /// Exit code 0. Local jobs whose wrapper didn't say count as successful.
    pub success: bool,
    /// The `corefarm run` build the job belongs to (protocol 5).
    pub build: Option<status::BuildTag>,
}

impl JobReport {
    /// Seconds since the Unix epoch, when the job finished.
    pub fn finished(&self) -> u64 {
        (self.started_ms + self.millis) / 1000
    }
}

/// How much work an initiator would like to give to helpers right now.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Demand {
    /// Jobs running on helpers.
    pub remote: u32,
    /// Jobs waiting for a helper slot, or running locally beyond the local
    /// slots because no helper could take them.
    pub waiting: u32,
}

impl Demand {
    pub fn total(&self) -> u32 {
        self.remote + self.waiting
    }
}

/// What a helper reports about itself every few seconds.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct HelperStatus {
    /// Jobs running right now.
    pub running: u32,
    /// Slots the helper currently offers (after coordinator settings).
    pub slots: u32,
    /// Load average per CPU, not counting the helper's own jobs.
    pub load: f64,
    /// Available memory, when the platform reports it.
    pub free_mem_mb: Option<u64>,
    /// Whether the helper takes new jobs (schedule, load, enabled).
    pub accepting: bool,
    /// Why not, when it doesn't.
    pub paused_reason: Option<String>,
}

/// A job a helper runs right now. The list goes along with `HelperStatus`; the
/// reply carries the ids of the jobs to cancel. See [`write_frame_with`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct RunningJob {
    /// Never used twice, not even after a restart of the helper.
    pub id: u64,
    pub label: String,
    /// Who sent it.
    pub peer: String,
    pub millis: u64,
}

/// A helper as listed to initiators.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct HelperEntry {
    pub name: String,
    pub addr: String,
    pub slots: u32,
    pub info: HelperInfo,
}

/// Requests to the coordinator. A connection starts with a `*Hello`.
#[derive(Serialize, Deserialize, Debug)]
pub enum CoordRequest {
    /// From a helper. `port` is where it listens; the coordinator combines it
    /// with the connection's source address unless `advertise` is set.
    HelperHello {
        version: u32,
        name: String,
        port: u16,
        advertise: Option<String>,
        info: HelperInfo,
    },
    HelperStatus(HelperStatus),
    /// From an initiator's `corefarmd`.
    DaemonHello {
        version: u32,
        name: String,
    },
    /// Asks for the current helper list, delivering finished jobs.
    DaemonPoll {
        reports: Vec<JobRecord>,
    },
    // Protocol 4. Appended so the hellos above keep their encoding and older
    // peers still get a readable version error.
    /// `HelperHello` with the helper's pools, with commas (`None`: `default`).
    HelperRegister {
        version: u32,
        name: String,
        port: u16,
        advertise: Option<String>,
        info: HelperInfo,
        pool: Option<String>,
    },
    /// `DaemonHello` with the initiator's pool, priority and local slots.
    DaemonRegister {
        version: u32,
        name: String,
        pool: Option<String>,
        priority: Option<u32>,
        local_slots: u32,
    },
    /// Replaces `DaemonPoll`: finished jobs plus current demand. Answered
    /// with `Helpers`, whose `max_remote` is this initiator's fair share.
    /// Newer daemons add the command of each job (`Vec<Option<String>>`), see
    /// [`write_frame_with`].
    DaemonReport {
        reports: Vec<JobReport>,
        demand: Demand,
    },
    // Updates (see `update`): answered whatever the protocol version, so
    // these variants must keep their position and encoding.
    /// A helper or initiator daemon asks for a build of itself. `want`: a
    /// version pinned on the agent. Answered with `Update`.
    UpdateCheck {
        build: update::AgentBuild,
        want: Option<String>,
    },
    /// Downloads an offered build: answered with `UpdateData` chunks, the
    /// last one empty, or `Rejected`.
    UpdateFetch {
        program: String,
        version: String,
        target: String,
    },
}

/// Replies from the coordinator.
#[derive(Serialize, Deserialize, Debug)]
pub enum CoordReply {
    Welcome,
    Rejected(String),
    /// Reply to `HelperStatus`: what the helper should offer.
    HelperSettings {
        enabled: bool,
        slots: Option<u32>,
    },
    /// Reply to `DaemonPoll`.
    Helpers {
        helpers: Vec<HelperEntry>,
        max_remote: Option<u32>,
    },
    /// Reply to `UpdateCheck`: the build the coordinator has for the agent.
    Update(Option<update::UpdateOffer>),
    /// Part of the file asked for with `UpdateFetch`; empty at the end.
    UpdateData(Vec<u8>),
    /// Reply to `HelperStatus` or `DaemonReport` instead of the usual one:
    /// install the offered build now. Older agents only connect again.
    UpdateNow,
}

/// A byte stream to a helper or daemon: plain TCP or TLS.
pub trait Conn: Read + Write + Send {}
impl<T: Read + Write + Send> Conn for T {}

pub fn write_frame<W: Write + ?Sized, T: Serialize>(w: &mut W, msg: &T) -> Result<()> {
    let buf = bincode::serialize(msg).context("encode frame")?;
    if buf.len() > MAX_FRAME {
        bail!("frame too large: {} bytes", buf.len());
    }
    w.write_all(&(buf.len() as u32).to_be_bytes())?;
    w.write_all(&buf)?;
    w.flush()?;
    Ok(())
}

/// `write_frame` with `extra` behind the message. Older versions ignore it, so
/// this adds data without a new protocol version. Read it with [`read_frame_with`].
pub fn write_frame_with<W: Write + ?Sized, T: Serialize, E: Serialize>(w: &mut W, msg: &T, extra: &E) -> Result<()> {
    write_frame(w, &(msg, extra))
}

pub fn read_frame<R: Read + ?Sized, T: DeserializeOwned>(r: &mut R) -> Result<T> {
    bincode::deserialize(&read_body(r)?).context("decode frame")
}

/// Also reads frames of [`write_frame`]: `extra` is empty then.
pub fn read_frame_with<R, T, E>(r: &mut R) -> Result<(T, E)>
where
    R: Read + ?Sized,
    T: Serialize + DeserializeOwned,
    E: DeserializeOwned + Default,
{
    let buf = read_body(r)?;
    let msg: T = bincode::deserialize(&buf).context("decode frame")?;
    let len = bincode::serialized_size(&msg).context("decode frame")? as usize;
    let extra = match buf.get(len..) {
        Some(rest) if !rest.is_empty() => bincode::deserialize(rest).context("decode frame")?,
        _ => E::default(),
    };
    Ok((msg, extra))
}

fn read_body<R: Read + ?Sized>(r: &mut R) -> Result<Vec<u8>> {
    let mut header = [0u8; 4];
    r.read_exact(&mut header).context("read frame header")?;
    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_FRAME {
        bail!("frame too large: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).context("read frame body")?;
    Ok(buf)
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

    /// `$COREFARM_SOCKET` if set, else `[daemon] socket` from the config file. Otherwise, on unix `$XDG_RUNTIME_DIR/corefarm.sock`
    /// (a per-user 0700 directory) or `/tmp/corefarm-<uid>.sock`; on Windows
    /// `127.0.0.1:7799`.
    pub fn default_endpoint() -> String {
        if let Some(p) = std::env::var("COREFARM_SOCKET").ok().filter(|p| !p.is_empty()) {
            return p;
        }
        if let Some(p) = crate::config::Config::load().daemon.socket.filter(|p| !p.is_empty()) {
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

/// Accepts gcc/g++/cc/c++/clang/clang++ (any case), optionally with a target prefix
/// (`x86_64-linux-gnu-gcc`) and/or version suffix (`gcc-13`, `clang-17.0`).
pub fn is_compiler_name(name: &str) -> bool {
    let name = &name.to_ascii_lowercase();
    const NAMES: &[&str] = &["gcc", "g++", "cc", "c++", "clang", "clang++"];
    let base = match name.rsplit_once('-') {
        Some((b, v)) if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.') => b,
        _ => name,
    };
    NAMES.iter().any(|n| base == *n || base.strip_suffix(n).is_some_and(|p| p.ends_with('-')))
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
    fn extra_data_works_with_older_versions() {
        let msg = || CoordRequest::DaemonReport { reports: Vec::new(), demand: Demand { remote: 3, waiting: 4 } };
        let is_msg = |m| matches!(m, CoordRequest::DaemonReport { demand: Demand { remote: 3, waiting: 4 }, .. });
        let commands = vec![Some("gcc -c a.c".to_owned()), None];

        let mut new = Vec::new();
        write_frame_with(&mut new, &msg(), &commands).unwrap();
        let (m, extra): (_, Vec<Option<String>>) = read_frame_with(&mut new.as_slice()).unwrap();
        assert!(is_msg(m) && extra == commands);
        assert!(is_msg(read_frame(&mut new.as_slice()).unwrap()), "an old coordinator ignores it");

        let mut old = Vec::new();
        write_frame(&mut old, &msg()).unwrap();
        let (m, extra): (_, Vec<Option<String>>) = read_frame_with(&mut old.as_slice()).unwrap();
        assert!(is_msg(m) && extra.is_empty(), "an old daemon sends none");
    }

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
            toolchain: None,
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
                toolchain: None,
            },
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &req).unwrap();
        let hex: String = buf.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, GOLDEN_HELPER_REQUEST);
    }

    #[test]
    fn blob_roundtrip() {
        for raw in
            [Vec::new(), b"short".to_vec(), vec![b'x'; 100_000], (0..5000u32).flat_map(|i| i.to_le_bytes()).collect()]
        {
            let packed = Blob::pack(&raw);
            assert_eq!(packed.raw_len as usize, raw.len());
            if raw.len() == 100_000 {
                assert!(packed.compressed && packed.data.len() < 1000);
            }
            assert_eq!(packed.unpack().unwrap(), raw);
        }
    }

    #[test]
    fn blob_rejects_bad_length() {
        let mut b = Blob::pack(&vec![b'y'; 10_000]);
        b.raw_len = 9_999;
        assert!(b.unpack().is_err());
    }

    #[test]
    fn exec_messages_roundtrip() {
        let job = ExecJob {
            argv: vec!["/usr/bin/gcc".into(), "-c".into(), "a.c".into()],
            env: vec![("PATH".into(), "/usr/bin".into())],
            cwd: "/src".into(),
            uid: 1000,
            gid: 1000,
            umask: 0o022,
            label: "a.c".into(),
            session: 7,
            immutable: vec!["/usr".into()],
            project: "/src".into(),
            allow_network: true,
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &HelperRequest::Exec { version: PROTOCOL_VERSION, job }).unwrap();
        let back: HelperRequest = read_frame(&mut buf.as_slice()).unwrap();
        assert!(matches!(back, HelperRequest::Exec { job, .. }
            if job.argv[0] == "/usr/bin/gcc" && job.session == 7 && job.allow_network));

        let ev = ExecEvent::Done(ExecResult {
            exit_code: 0,
            stdout: vec![],
            stderr: b"warn".to_vec(),
            outputs: vec![
                Output::File { path: "/src/a.o".into(), mode: 0o644, data: Blob::pack(b"obj") },
                Output::Deleted { path: "/src/old".into() },
            ],
        });
        let mut buf = Vec::new();
        write_frame(&mut buf, &ev).unwrap();
        match read_frame::<_, ExecEvent>(&mut buf.as_slice()).unwrap() {
            ExecEvent::Done(r) => {
                assert_eq!(r.outputs.len(), 2);
                assert_eq!(r.outputs[1].path(), "/src/old");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn digest_is_blake3() {
        assert_eq!(digest_hex(&digest(b"")), "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262");
    }

    const GOLDEN_HELPER_REQUEST: &str = "00000051000000000100000002000000000000006363010000000000000003000000000000002d4f32010000000300000000000000612e6302000000000000002f770100000000000000780100000000000000ab00";
}
