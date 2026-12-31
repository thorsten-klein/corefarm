//! What a helper may read from this machine, and serving those reads.
//!
//! A sandboxed job sees the initiator's whole tree as its root, but
//! `corefarmd` only serves paths under *export roots*: system directories,
//! the job's project root (see `workspace.rs`), the compiler's installation
//! (`toolchain.rs`) and anything given with `--export` or `COREFARM_EXPORT`. Ancestors of a
//! root (`/`, `/home`, ...) can be listed, but only show children that lead to
//! a root; other children are listed as `Denied`.
//!
//! When a job touches a path that exists here but is not exported, the job
//! is marked; its remote result is discarded and it runs locally instead,
//! since it may have depended on that file.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use corefarm_proto::chunk::{BlockRange, BlockRef, CHUNK_THRESHOLD, Chunker, MAX_BLOCK};
use corefarm_proto::{Blob, Digest, FileKind, FsReply, FsRequest, Meta, Output, digest};

pub const ENOENT: i32 = 2;
pub const EIO: i32 = 5;
pub const EACCES: i32 = 13;
pub const EINVAL: i32 = 22;
pub const ESTALE: i32 = 116;

/// Read-only system locations every job may use.
pub const SYSTEM_ROOTS: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib32",
    "/lib64",
    "/libx32",
    "/opt",
    "/nix/store",
    "/etc/alternatives",
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    // Programs read it with most locales: /usr/share/locale/locale.alias is a link to it on Debian.
    "/etc/locale.alias",
    // Anything that prints a local time reads it.
    "/etc/localtime",
];

#[derive(Debug, PartialEq, Eq)]
pub enum Access {
    Allowed,
    /// A parent directory of an export root.
    Ancestor,
    Denied,
}

/// Absolute, normalized path without `.`/`..` components, or `None`.
pub fn normalize(path: &str) -> Option<PathBuf> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return None;
    }
    let mut out = PathBuf::from("/");
    for c in p.components() {
        match c {
            Component::RootDir => {}
            Component::Normal(n) => out.push(n),
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// The real path of an export. If the export is a link, such as
/// `/etc/resolv.conf`, also the link itself and every link on the way:
/// a job looks up the link before it reads the file.
pub fn with_links(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    let real = fs::canonicalize(path)?;
    let mut out = Vec::new();
    let mut next = path.to_path_buf();
    // canonicalize worked, so the links have an end.
    while let (Some(name), Ok(target)) = (next.file_name(), fs::read_link(&next)) {
        let parent = match next.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let parent = fs::canonicalize(parent)?;
        out.push(parent.join(name));
        next = parent.join(target);
    }
    out.push(real);
    Ok(out)
}

pub struct Exports {
    roots: Vec<PathBuf>,
}

impl Exports {
    pub fn new(roots: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut roots: Vec<PathBuf> = roots.into_iter().collect();
        roots.sort();
        roots.dedup();
        Exports { roots }
    }

    pub fn classify(&self, path: &Path) -> Access {
        if self.roots.iter().any(|r| path.starts_with(r)) {
            Access::Allowed
        } else if self.roots.iter().any(|r| r.starts_with(path)) {
            Access::Ancestor
        } else {
            Access::Denied
        }
    }

    /// Whether outputs may be written to `path` (inside the project only).
    pub fn writable(project: &Path, path: &Path) -> bool {
        path.starts_with(project) && path != project
    }
}

/// Identity of a file version: device, inode, size, mtime and ctime (ns).
type FileKey = (u64, u64, u64, i64, i64);

/// What hashing a file version found: its content hash and, for files of at
/// least [`CHUNK_THRESHOLD`] bytes, its block list.
#[derive(Clone)]
pub struct FileInfo {
    pub hash: Digest,
    pub blocks: Option<Arc<Vec<BlockRef>>>,
}

impl FileInfo {
    /// Block list as served: small files are a single block, whose hash is
    /// the file's own, so they share content store entries with whole reads.
    pub fn block_list(&self, size: u64) -> Vec<BlockRef> {
        match &self.blocks {
            Some(b) => b.as_ref().clone(),
            None if size == 0 => Vec::new(),
            None => vec![BlockRef { len: size as u32, hash: self.hash }],
        }
    }
}

/// Content hashes keyed by file identity, so unchanged files are hashed once
/// per `corefarmd` lifetime.
#[derive(Default)]
pub struct HashCache {
    map: Mutex<HashMap<FileKey, FileInfo>>,
}

impl HashCache {
    fn get_or_compute(&self, path: &Path, m: &fs::Metadata) -> Option<Digest> {
        self.info(path, m).map(|i| i.hash)
    }

    /// Reads the file once, in pieces, for both the hash and the block list.
    pub fn info(&self, path: &Path, m: &fs::Metadata) -> Option<FileInfo> {
        let key = file_key(m);
        if let Some(i) = self.map.lock().unwrap().get(&key) {
            return Some(i.clone());
        }
        let mut f = fs::File::open(path).ok()?;
        let mut chunker = Chunker::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => chunker.update(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
        let (hash, blocks) = chunker.finish();
        let info = FileInfo { hash, blocks: (m.len() >= CHUNK_THRESHOLD).then(|| Arc::new(blocks)) };
        let mut map = self.map.lock().unwrap();
        if map.len() > 1_000_000 {
            map.clear();
        }
        map.insert(key, info.clone());
        Some(info)
    }
}

#[cfg(unix)]
fn file_key(m: &fs::Metadata) -> FileKey {
    (m.dev(), m.ino(), m.len(), m.mtime() * 1_000_000_000 + m.mtime_nsec(), m.ctime() * 1_000_000_000 + m.ctime_nsec())
}

#[cfg(not(unix))]
fn file_key(m: &fs::Metadata) -> FileKey {
    let mtime =
        m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as i64);
    (0, 0, m.len(), mtime, 0)
}

fn meta_of(path: &Path, m: &fs::Metadata, hashes: Option<&HashCache>) -> Meta {
    let ft = m.file_type();
    let kind = if ft.is_symlink() {
        FileKind::Symlink
    } else if ft.is_dir() {
        FileKind::Dir
    } else if ft.is_file() {
        FileKind::File
    } else {
        FileKind::Other
    };
    #[cfg(unix)]
    let (mode, uid, gid, mtime_ns) =
        (m.permissions().mode() & 0o7777, m.uid(), m.gid(), m.mtime() * 1_000_000_000 + m.mtime_nsec());
    #[cfg(not(unix))]
    let (mode, uid, gid, mtime_ns) = (if m.permissions().readonly() { 0o555 } else { 0o755 }, 0, 0, 0);
    Meta {
        kind,
        size: m.len(),
        mode,
        uid,
        gid,
        mtime_ns,
        target: if kind == FileKind::Symlink {
            fs::read_link(path).ok().map(|t| t.to_string_lossy().into_owned())
        } else {
            None
        },
        hash: if kind == FileKind::File { hashes.and_then(|h| h.get_or_compute(path, m)) } else { None },
    }
}

fn denied_meta() -> Meta {
    Meta { kind: FileKind::Denied, size: 0, mode: 0, uid: 0, gid: 0, mtime_ns: 0, target: None, hash: None }
}

fn errno(e: &std::io::Error) -> i32 {
    e.raw_os_error().unwrap_or(EIO)
}

/// Serves one job's file system requests.
pub struct JobFs<'a> {
    pub exports: Exports,
    pub hashes: &'a HashCache,
    /// Existing, unexported paths the job tried to use.
    pub denied: Vec<String>,
    /// File content served, before compression.
    pub bytes_served: u64,
    /// The same after compression: what actually crossed the network.
    pub wire_bytes: u64,
}

/// Most blocks one `ReadBlocks` may ask for, so a reply stays far below the
/// frame limit.
const MAX_BLOCKS_PER_READ: usize = 16;

impl<'a> JobFs<'a> {
    pub fn new(exports: Exports, hashes: &'a HashCache) -> Self {
        JobFs { exports, hashes, denied: Vec::new(), bytes_served: 0, wire_bytes: 0 }
    }

    fn deny(&mut self, path: &Path) -> i32 {
        if fs::symlink_metadata(path).is_ok() {
            if self.denied.len() < 100 {
                self.denied.push(path.display().to_string());
            }
            EACCES
        } else {
            ENOENT
        }
    }

    pub fn serve(&mut self, req: FsRequest) -> FsReply {
        match req {
            FsRequest::Stat(p) => FsReply::Stat(self.stat(&p)),
            FsRequest::ReadDir(p) => FsReply::ReadDir(self.read_dir(&p)),
            FsRequest::Read { path, hash } => FsReply::Read(self.read(&path, hash)),
            FsRequest::Blocks { path, hash } => FsReply::Blocks(self.blocks(&path, hash)),
            FsRequest::ReadBlocks { path, blocks } => FsReply::ReadBlocks(self.read_blocks(&path, &blocks)),
        }
    }

    /// Metadata of an exported regular file, or why it can't be served.
    fn exported_file(&mut self, p: &str) -> Result<(PathBuf, fs::Metadata), i32> {
        let path = normalize(p).ok_or(EINVAL)?;
        if self.exports.classify(&path) != Access::Allowed {
            return Err(self.deny(&path));
        }
        let m = fs::symlink_metadata(&path).map_err(|e| errno(&e))?;
        if !m.is_file() {
            return Err(EINVAL);
        }
        Ok((path, m))
    }

    fn pack(&mut self, data: &[u8]) -> Blob {
        let blob = Blob::pack(data);
        self.bytes_served += data.len() as u64;
        self.wire_bytes += blob.data.len() as u64;
        blob
    }

    fn blocks(&mut self, p: &str, hash: Digest) -> Result<Vec<BlockRef>, i32> {
        let (path, m) = self.exported_file(p)?;
        let info = self.hashes.info(&path, &m).ok_or(EIO)?;
        if info.hash != hash {
            return Err(ESTALE);
        }
        Ok(info.block_list(m.len()))
    }

    /// Reads just the requested blocks. Each is checked against its hash, so
    /// the helper assembles exactly the file version it was told about, even
    /// without rereading the whole file here.
    fn read_blocks(&mut self, p: &str, blocks: &[BlockRange]) -> Result<Vec<Blob>, i32> {
        if blocks.len() > MAX_BLOCKS_PER_READ || blocks.iter().any(|b| u64::from(b.len) > MAX_BLOCK) {
            return Err(EINVAL);
        }
        let (path, _) = self.exported_file(p)?;
        let f = fs::File::open(&path).map_err(|e| errno(&e))?;
        let mut out = Vec::with_capacity(blocks.len());
        for b in blocks {
            let mut data = vec![0u8; b.len as usize];
            read_exact_at(&f, &mut data, b.offset).map_err(|e| match e.kind() {
                std::io::ErrorKind::UnexpectedEof => ESTALE,
                _ => errno(&e),
            })?;
            if digest(&data) != b.hash {
                return Err(ESTALE);
            }
            out.push(self.pack(&data));
        }
        Ok(out)
    }

    fn stat(&mut self, p: &str) -> Result<Meta, i32> {
        let path = normalize(p).ok_or(EINVAL)?;
        let access = self.exports.classify(&path);
        if access == Access::Denied {
            // A directory can be passed through without revealing anything
            // but its existence; whatever the job looks up below it is
            // checked on its own.
            if let Ok(m) = fs::symlink_metadata(&path) {
                if m.is_dir() {
                    return Ok(Meta { kind: FileKind::Opaque, size: 0, mtime_ns: 0, ..meta_of(&path, &m, None) });
                }
                // The same for a link to one, such as ~/.nix-profile in PATH,
                // and for a broken link: there is nothing to read behind it.
                let passes = || match fs::metadata(&path) {
                    Ok(target) => target.is_dir(),
                    Err(e) => e.kind() != std::io::ErrorKind::PermissionDenied,
                };
                if m.is_symlink() && passes() {
                    return Ok(Meta { mtime_ns: 0, ..meta_of(&path, &m, None) });
                }
            }
            return Err(self.deny(&path));
        }
        let m = fs::symlink_metadata(&path).map_err(|e| errno(&e))?;
        let hashes = (access == Access::Allowed).then_some(self.hashes);
        Ok(meta_of(&path, &m, hashes))
    }

    fn read_dir(&mut self, p: &str) -> Result<Vec<(String, Meta)>, i32> {
        let path = normalize(p).ok_or(EINVAL)?;
        let access = self.exports.classify(&path);
        if access == Access::Denied {
            return Err(self.deny(&path));
        }
        let mut out = Vec::new();
        for e in fs::read_dir(&path).map_err(|e| errno(&e))?.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let child = path.join(&name);
            if access == Access::Ancestor && self.exports.classify(&child) == Access::Denied {
                out.push((name, denied_meta()));
                continue;
            }
            if let Ok(m) = fs::symlink_metadata(&child) {
                out.push((name, meta_of(&child, &m, None)));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    fn read(&mut self, p: &str, hash: Option<Digest>) -> Result<Blob, i32> {
        let (path, _) = self.exported_file(p)?;
        let data = fs::read(&path).map_err(|e| errno(&e))?;
        if let Some(h) = hash {
            if digest(&data) != h {
                return Err(ESTALE);
            }
        }
        Ok(self.pack(&data))
    }
}

#[cfg(unix)]
fn read_exact_at(f: &fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, offset)
}

// Exec mode is Linux-only; this keeps the daemon building elsewhere.
#[cfg(not(unix))]
fn read_exact_at(f: &fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom};
    let mut f = f;
    f.seek(SeekFrom::Start(offset))?;
    f.read_exact(buf)
}

/// Directories the sandbox keeps private to the job: whatever it writes there
/// is gone afterwards.
const PRIVATE_DIRS: &[&str] = &["/tmp", "/dev/shm"];

/// The first argument naming a path in a private directory outside the
/// project. Inside the sandbox such a path doesn't exist (`cc1: fatal error:
/// No such file`), and whatever the job writes there is dropped, so these
/// jobs run locally. A project that itself lives in `/tmp` stays visible.
/// Absolute paths count anywhere in an argument (`-o/tmp/x`, `--out=/tmp/x`),
/// relative ones with `..` are resolved against `cwd`.
pub fn private_path_arg<'a>(project: &Path, cwd: &Path, argv: &'a [String]) -> Option<&'a str> {
    let private = |p: &Path| {
        let p = lexical(p);
        PRIVATE_DIRS.iter().any(|d| p.starts_with(d)) && !p.starts_with(project)
    };
    argv.iter().skip(1).map(String::as_str).find(|a| {
        let absolute = a.find('/').is_some_and(|i| private(Path::new(&a[i..])));
        absolute || relative_value(a).is_some_and(|v| private(&cwd.join(v)))
    })
}

/// The relative path an argument names, when it climbs out with `..`.
fn relative_value(arg: &str) -> Option<&str> {
    const PREFIXES: &[&str] =
        &["-isystem", "-iquote", "-idirafter", "-include", "-imacros", "-MF", "-MT", "-MQ", "-I", "-L", "-o"];
    let value = match arg.split_once('=') {
        Some((_, v)) if arg.starts_with('-') => v,
        _ if arg.starts_with('-') => PREFIXES.iter().find_map(|p| arg.strip_prefix(p))?,
        _ => arg,
    };
    (!value.starts_with('/') && value.split('/').any(|c| c == "..")).then_some(value)
}

/// `path` with `.` and `..` resolved without looking at the file system.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Checks that every output of a job lies inside its project.
pub fn validate_outputs(project: &Path, outputs: &[Output]) -> Result<(), String> {
    for o in outputs {
        let path = normalize(o.path()).ok_or_else(|| format!("invalid output path {:?}", o.path()))?;
        // Directories leading to the project are copied up by overlayfs; they
        // need no action here and are dropped by `relevant_outputs`.
        if let Output::Dir { .. } = o {
            if project.starts_with(&path) {
                continue;
            }
        }
        if !Exports::writable(project, &path) {
            return Err(format!("output {} is outside project {}", path.display(), project.display()));
        }
    }
    Ok(())
}

/// Drops directory entries for the project's own ancestors.
pub fn relevant_outputs(project: &Path, outputs: Vec<Output>) -> Vec<Output> {
    outputs.into_iter().filter(|o| !matches!(o, Output::Dir { path, .. } if project.starts_with(path))).collect()
}

// Unix paths throughout; exec mode, which uses this module, is Linux-only.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn exports(roots: &[&str]) -> Exports {
        Exports::new(roots.iter().map(PathBuf::from))
    }

    #[test]
    fn normalize_rejects_traversal() {
        assert_eq!(normalize("/usr/include"), Some(PathBuf::from("/usr/include")));
        assert_eq!(normalize("/usr//include/"), Some(PathBuf::from("/usr/include")));
        assert_eq!(normalize("/usr/./include"), Some(PathBuf::from("/usr/include")));
        assert_eq!(normalize("/usr/../etc/shadow"), None);
        assert_eq!(normalize("relative"), None);
    }

    #[test]
    fn classification() {
        let e = exports(&["/usr", "/home/u/proj"]);
        assert_eq!(e.classify(Path::new("/usr")), Access::Allowed);
        assert_eq!(e.classify(Path::new("/usr/include/stdio.h")), Access::Allowed);
        assert_eq!(e.classify(Path::new("/home/u/proj/src/a.c")), Access::Allowed);
        assert_eq!(e.classify(Path::new("/")), Access::Ancestor);
        assert_eq!(e.classify(Path::new("/home")), Access::Ancestor);
        assert_eq!(e.classify(Path::new("/home/u")), Access::Ancestor);
        assert_eq!(e.classify(Path::new("/home/u/.ssh/id_rsa")), Access::Denied);
        assert_eq!(e.classify(Path::new("/home/u/project2")), Access::Denied);
        assert_eq!(e.classify(Path::new("/usrx")), Access::Denied);
        assert_eq!(e.classify(Path::new("/etc/shadow")), Access::Denied);
    }

    #[test]
    fn output_validation() {
        let proj = Path::new("/home/u/proj");
        let file = |p: &str| Output::File { path: p.into(), mode: 0o644, data: Blob::pack(b"") };
        let dir = |p: &str| Output::Dir { path: p.into(), mode: 0o755 };
        assert!(validate_outputs(proj, &[dir("/home"), dir("/home/u/proj"), file("/home/u/proj/a.o")]).is_ok());
        assert!(validate_outputs(proj, &[file("/home/u/.bashrc")]).is_err());
        assert!(validate_outputs(proj, &[file("/home/u/proj/../x")]).is_err());
        assert!(validate_outputs(proj, &[Output::Deleted { path: "/etc/passwd".into() }]).is_err());
        let kept = relevant_outputs(proj, vec![dir("/home"), dir("/home/u/proj/obj"), file("/home/u/proj/a.o")]);
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn private_path_args() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let home = Path::new("/home/u/p");
        let check = |argv: &[&str]| private_path_arg(home, home, &v(argv)).map(str::to_owned);
        assert_eq!(check(&["cc", "-c", "a.c", "-o", "/tmp/a.o"]).as_deref(), Some("/tmp/a.o"));
        assert_eq!(check(&["cc", "-o/tmp/a.o"]).as_deref(), Some("-o/tmp/a.o"));
        assert_eq!(check(&["cc", "-MF", "/dev/shm/a.d"]).as_deref(), Some("/dev/shm/a.d"));
        assert_eq!(check(&["cc", "-c", "a.c", "-I/tmpx", "-o", "a.o"]), None);
        assert_eq!(check(&["/tmp/bin/cc", "-c", "a.c"]), None);
        assert_eq!(check(&["cc", "-c", "../src/a.c", "-I../inc"]), None, "relative, but not private");
        assert_eq!(check(&["cc", "-I../../../tmp/x"]).as_deref(), Some("-I../../../tmp/x"));
    }

    #[test]
    fn private_paths_of_a_project_in_tmp() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let proj = Path::new("/tmp/b/build");
        let check = |argv: &[&str]| private_path_arg(proj, proj, &v(argv)).map(str::to_owned);
        // Inside the project: visible in the sandbox.
        assert_eq!(check(&["cc", "-c", "/tmp/b/build/a.c", "-o", "/tmp/b/build/a.o"]), None);
        assert_eq!(check(&["cc", "-c", "a.c", "-Isub/../inc"]), None);
        // Elsewhere in /tmp: not, however it is spelled.
        assert_eq!(check(&["cc", "-c", "/tmp/ws/a.c"]).as_deref(), Some("/tmp/ws/a.c"));
        assert_eq!(check(&["cc", "-c", "/tmp/b/build/../ws/a.c"]).as_deref(), Some("/tmp/b/build/../ws/a.c"));
        assert_eq!(check(&["cc", "-c", "../src/a.c"]).as_deref(), Some("../src/a.c"));
        assert_eq!(check(&["cc", "-I../inc", "-c", "a.c"]).as_deref(), Some("-I../inc"));
        assert_eq!(check(&["cc", "--sysroot=../sdk", "-c", "a.c"]).as_deref(), Some("--sysroot=../sdk"));
        assert_eq!(check(&["cc", "-DX=../y", "-c", "a.c"]).as_deref(), Some("-DX=../y"), "conservative");
    }

    #[test]
    fn serves_only_exports_and_records_denials() {
        let base = std::env::temp_dir().join(format!("corefarm-exports-{}", std::process::id()));
        let proj = base.join("proj");
        let secret = base.join("secret");
        fs::create_dir_all(proj.join("src")).unwrap();
        fs::create_dir_all(&secret).unwrap();
        fs::write(proj.join("src/a.c"), b"int a;").unwrap();
        fs::write(secret.join("key"), b"hunter2").unwrap();
        let hashes = HashCache::default();
        let mut j = JobFs::new(Exports::new([proj.clone()]), &hashes);

        // Allowed file: metadata with hash, content readable.
        let FsReply::Stat(Ok(m)) = j.serve(FsRequest::Stat(proj.join("src/a.c").display().to_string())) else {
            panic!()
        };
        assert_eq!(m.hash, Some(digest(b"int a;")));
        let FsReply::Read(Ok(b)) =
            j.serve(FsRequest::Read { path: proj.join("src/a.c").display().to_string(), hash: m.hash })
        else {
            panic!()
        };
        assert_eq!(b.unpack().unwrap(), b"int a;");

        // Stale hash.
        assert!(matches!(
            j.serve(FsRequest::Read { path: proj.join("src/a.c").display().to_string(), hash: Some(digest(b"x")) }),
            FsReply::Read(Err(ESTALE))
        ));

        // Ancestor listing hides the secret dir as Denied.
        let FsReply::ReadDir(Ok(entries)) = j.serve(FsRequest::ReadDir(base.display().to_string())) else { panic!() };
        let kinds: HashMap<_, _> = entries.into_iter().map(|(n, m)| (n, m.kind)).collect();
        assert_eq!(kinds["proj"], FileKind::Dir);
        assert_eq!(kinds["secret"], FileKind::Denied);
        assert!(j.denied.is_empty(), "listing alone is not a denial");

        // Touching the secret: refused and recorded. Missing paths are just ENOENT.
        let key = secret.join("key").display().to_string();
        assert!(matches!(j.serve(FsRequest::Stat(key.clone())), FsReply::Stat(Err(EACCES))));
        assert!(matches!(j.serve(FsRequest::Read { path: key.clone(), hash: None }), FsReply::Read(Err(EACCES))));
        assert!(matches!(
            j.serve(FsRequest::Stat(base.join("nope").display().to_string())),
            FsReply::Stat(Err(ENOENT))
        ));
        assert_eq!(j.denied, vec![key.clone(), key.clone()]);

        // An unexported directory can be passed through (opaque), not listed.
        let FsReply::Stat(Ok(m)) = j.serve(FsRequest::Stat(secret.display().to_string())) else { panic!() };
        assert_eq!(m.kind, FileKind::Opaque);
        assert_eq!(j.denied.len(), 2, "passing through is not a denial");
        assert!(matches!(
            j.serve(FsRequest::Stat(secret.join("bin/as").display().to_string())),
            FsReply::Stat(Err(ENOENT))
        ));
        assert!(matches!(j.serve(FsRequest::ReadDir(secret.display().to_string())), FsReply::ReadDir(Err(EACCES))));
        assert_eq!(j.denied.len(), 3);
        assert!(matches!(j.serve(FsRequest::Stat("/x/../etc/passwd".into())), FsReply::Stat(Err(EINVAL))));
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn links_to_directories_can_be_passed_through() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("corefarm-links-{}", std::process::id()));
        fs::create_dir_all(base.join("tools/bin")).unwrap();
        fs::write(base.join("key"), b"hunter2").unwrap();
        symlink("tools", base.join("profile")).unwrap();
        symlink("key", base.join("key-link")).unwrap();
        symlink("gone", base.join("broken")).unwrap();
        symlink("loop", base.join("loop")).unwrap();
        let hashes = HashCache::default();
        let mut j = JobFs::new(Exports::new([base.join("proj")]), &hashes);
        let mut stat = |p: &str| match j.serve(FsRequest::Stat(base.join(p).display().to_string())) {
            FsReply::Stat(r) => (r.map(|m| (m.kind, m.target)), j.denied.len()),
            _ => panic!(),
        };
        assert_eq!(stat("profile"), (Ok((FileKind::Symlink, Some("tools".into()))), 0));
        assert_eq!(stat("tools/bin/as"), (Err(ENOENT), 0), "a program that isn't there");
        assert_eq!(stat("broken"), (Ok((FileKind::Symlink, Some("gone".into()))), 0));
        assert_eq!(stat("gone"), (Err(ENOENT), 0));
        assert_eq!(stat("loop"), (Ok((FileKind::Symlink, Some("loop".into()))), 0));
        assert_eq!(stat("key-link"), (Err(EACCES), 1), "a link to a file");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn serves_large_files_block_by_block() {
        let base = std::env::temp_dir().join(format!("corefarm-blocks-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let big = base.join("big");
        let mut x = 7u64;
        let data: Vec<u8> = (0..(6u64 << 20))
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        fs::write(&big, &data).unwrap();
        fs::write(base.join("small"), b"tiny").unwrap();
        let hashes = HashCache::default();
        let mut j = JobFs::new(Exports::new([base.clone()]), &hashes);
        let p = big.display().to_string();

        let FsReply::Blocks(Ok(blocks)) = j.serve(FsRequest::Blocks { path: p.clone(), hash: digest(&data) }) else {
            panic!()
        };
        assert!(blocks.len() > 1);
        assert_eq!(blocks.iter().map(|b| u64::from(b.len)).sum::<u64>(), data.len() as u64);
        assert!(matches!(j.serve(FsRequest::Blocks { path: p.clone(), hash: [0; 32] }), FsReply::Blocks(Err(ESTALE))));

        // Fetch only the second block: only its bytes count as served.
        let off = u64::from(blocks[0].len);
        let want = BlockRange { offset: off, len: blocks[1].len, hash: blocks[1].hash };
        let FsReply::ReadBlocks(Ok(got)) = j.serve(FsRequest::ReadBlocks { path: p.clone(), blocks: vec![want] })
        else {
            panic!()
        };
        let end = (off + u64::from(blocks[1].len)) as usize;
        assert_eq!(got[0].clone().unpack().unwrap(), &data[off as usize..end]);
        assert_eq!(j.bytes_served, u64::from(blocks[1].len));

        // A block whose content changed is stale.
        let wrong = BlockRange { hash: blocks[0].hash, ..want };
        assert!(matches!(
            j.serve(FsRequest::ReadBlocks { path: p.clone(), blocks: vec![wrong] }),
            FsReply::ReadBlocks(Err(ESTALE))
        ));

        // Small files are a single block with the file's own hash.
        let small = base.join("small").display().to_string();
        let FsReply::Blocks(Ok(one)) = j.serve(FsRequest::Blocks { path: small, hash: digest(b"tiny") }) else {
            panic!()
        };
        assert_eq!(one, vec![BlockRef { len: 4, hash: digest(b"tiny") }]);
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn an_exported_link_can_be_followed() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("corefarm-exported-link-{}", std::process::id()));
        fs::create_dir_all(base.join("etc")).unwrap();
        fs::create_dir_all(base.join("run")).unwrap();
        let base = fs::canonicalize(base).unwrap();
        fs::write(base.join("run/real"), "x").unwrap();
        fs::write(base.join("etc/secret"), "x").unwrap();
        symlink("../run/real", base.join("run/second")).unwrap();
        symlink("../run/second", base.join("etc/first")).unwrap();

        let roots = with_links(&base.join("etc/first")).unwrap();
        assert_eq!(roots, [base.join("etc/first"), base.join("run/second"), base.join("run/real")]);
        let e = Exports::new(roots);
        assert_eq!(e.classify(&base.join("etc/first")), Access::Allowed);
        assert_eq!(e.classify(&base.join("etc/secret")), Access::Denied);
        assert_eq!(with_links(&base.join("run/real")).unwrap(), [base.join("run/real")]);
        assert!(with_links(&base.join("gone")).is_err());
        fs::remove_dir_all(base).unwrap();
    }
}
