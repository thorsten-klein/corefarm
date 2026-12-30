//! Sandbox child for `Exec` jobs (Linux only).
//!
//! Started by the helper as `/proc/self/exe sandbox <jobdir>`, so it begins
//! single-threaded, which `unshare(CLONE_NEWUSER)` requires. It talks to the
//! helper over stdin/stdout (`ParentMsg` / `ChildMsg` frames).
//!
//! Layout inside a new user + mount namespace:
//!
//! ```text
//! <jobdir>/lower  FUSE: the initiator's file tree, read-only, fetched lazily
//! <jobdir>/rw     tmpfs holding the overlay's upper and work dirs
//! <jobdir>/root   overlayfs(lower, rw/upper): what the job sees as "/"
//!   root/dev, root/proc, root/sys   bind mounts of the helper's own
//!   root/tmp                        private tmpfs
//! ```
//!
//! Unless the job may use the network (see `proxy::network_allowed`), it also
//! gets a network namespace of its own in which only loopback is up: it can
//! talk to itself on 127.0.0.1, but not to the helper's network, the
//! internet, or services listening on the helper's own loopback. If that
//! namespace can't be created, the job fails instead of running unisolated.
//!
//! The command runs chrooted into `root`, in the initiator's working directory,
//! without privileges (`no_new_privs`, capabilities dropped by `execve` since
//! the job's uid is not 0). Every file it writes lands in `rw/upper`; those
//! become the job's outputs.

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use corefarm_proto::{Blob, ExecJob, ExecResult, Output, exit_code, read_frame, write_frame};

use crate::proxy::{ChildMsg, ParentMsg};
use crate::vfs::Vfs;

/// Request/response channel to the helper parent.
pub struct Link {
    io: Mutex<(BufReader<File>, File)>,
}

impl Link {
    fn stdio() -> Self {
        // Own fds 0 and 1 directly; nothing else in this process prints to stdout.
        let input = unsafe { File::from_raw_fd(libc::dup(0)) };
        let output = unsafe { File::from_raw_fd(libc::dup(1)) };
        Link { io: Mutex::new((BufReader::new(input), output)) }
    }

    pub fn call(&self, msg: &ChildMsg) -> Result<ParentMsg> {
        let mut io = self.io.lock().unwrap();
        let (r, w) = &mut *io;
        write_frame(w, msg)?;
        read_frame(r)
    }

    fn send(&self, msg: &ChildMsg) -> Result<()> {
        let mut io = self.io.lock().unwrap();
        write_frame(&mut io.1, msg)
    }

    fn recv(&self) -> Result<ParentMsg> {
        let mut io = self.io.lock().unwrap();
        read_frame(&mut io.0)
    }
}

/// Entry point of `corefarm-helper sandbox <jobdir>`. Never returns.
pub fn main(jobdir: &Path) -> ! {
    let link = Arc::new(Link::stdio());
    let msg = match link.recv() {
        Ok(ParentMsg::Job(job)) => {
            run(&link, jobdir, &job).map_or_else(|e| ChildMsg::Failed(format!("sandbox: {e:#}")), ChildMsg::Done)
        }
        Ok(_) => ChildMsg::Failed("sandbox: expected a job".into()),
        Err(e) => ChildMsg::Failed(format!("sandbox: {e:#}")),
    };
    let _ = link.send(&msg);
    // Skip destructors: the FUSE session would wait for an unmount that only
    // happens when this process (and its namespace) is gone.
    std::process::exit(0);
}

fn cstr(s: impl AsRef<str>) -> CString {
    CString::new(s.as_ref()).expect("no NUL in path")
}

fn check(ret: libc::c_int, what: &str) -> Result<()> {
    if ret != 0 {
        bail!("{what}: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

fn mount(src: &str, target: &Path, fstype: Option<&str>, flags: libc::c_ulong, data: Option<&str>) -> Result<()> {
    let src = cstr(src);
    let target_c = cstr(target.to_string_lossy());
    let fstype = fstype.map(cstr);
    let data = data.map(cstr);
    let ret = unsafe {
        libc::mount(
            src.as_ptr(),
            target_c.as_ptr(),
            fstype.as_ref().map_or(std::ptr::null(), |f| f.as_ptr()),
            flags,
            data.as_ref().map_or(std::ptr::null(), |d| d.as_ptr().cast()),
        )
    };
    check(ret, &format!("mount {}", target.display()))
}

/// New user + mount namespace in which the current uid/gid map to themselves.
pub fn enter_namespaces() -> Result<(u32, u32)> {
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    check(unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) }, "unshare(user, mount)")?;
    fs::write("/proc/self/setgroups", "deny").context("setgroups")?;
    fs::write("/proc/self/uid_map", format!("{uid} {uid} 1")).context("uid_map")?;
    fs::write("/proc/self/gid_map", format!("{gid} {gid} 1")).context("gid_map")?;
    mount("none", Path::new("/"), None, libc::MS_REC | libc::MS_PRIVATE, None)?;
    Ok((uid, gid))
}

/// Moves this process into a new network namespace and brings its loopback
/// interface up. Needs the capabilities gained with the user namespace, so
/// it comes after [`enter_namespaces`].
pub fn isolate_network() -> Result<()> {
    check(unsafe { libc::unshare(libc::CLONE_NEWNET) }, "unshare(net)")?;
    loopback_up().context("bring up loopback")
}

/// `ip link set lo up`, with the classic interface ioctls: a new network
/// namespace starts with `lo` down, and tools rightly expect 127.0.0.1.
fn loopback_up() -> Result<()> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        bail!("socket: {}", std::io::Error::last_os_error());
    }
    let sock = unsafe { OwnedFd::from_raw_fd(fd) };
    let fd = std::os::fd::AsRawFd::as_raw_fd(&sock);
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (dst, src) in req.ifr_name.iter_mut().zip(b"lo\0") {
        *dst = *src as libc::c_char;
    }
    check(unsafe { libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut req) }, "SIOCGIFFLAGS lo")?;
    unsafe { req.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short };
    check(unsafe { libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &req) }, "SIOCSIFFLAGS lo")
}

fn run(link: &Arc<Link>, jobdir: &Path, job: &ExecJob) -> Result<ExecResult> {
    if job.argv.is_empty() || !job.argv[0].starts_with('/') || !job.cwd.starts_with('/') {
        bail!("argv[0] and cwd must be absolute");
    }
    let lower = jobdir.join("lower");
    let rw = jobdir.join("rw");
    let root = jobdir.join("root");
    for d in [&lower, &rw, &root] {
        fs::create_dir_all(d)?;
    }

    let (uid, gid) = enter_namespaces()?;
    if !job.allow_network {
        isolate_network().context("network isolation")?;
    }
    // Programs of the job whose parent ends stay below this process, so that
    // the helper finds them when it stops the job.
    check(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) }, "prctl(subreaper)")?;

    // FUSE: the initiator's tree.
    let fuse = fs::OpenOptions::new().read(true).write(true).open("/dev/fuse").context("open /dev/fuse")?;
    let fuse: OwnedFd = fuse.into();
    let fd = std::os::fd::AsRawFd::as_raw_fd(&fuse);
    mount(
        "corefarm",
        &lower,
        Some("fuse.corefarm"),
        libc::MS_NOSUID | libc::MS_NODEV | libc::MS_RDONLY,
        Some(&format!("fd={fd},rootmode=40000,user_id={uid},group_id={gid},default_permissions")),
    )?;
    let vfs = Vfs::new(Arc::clone(link), job, uid, gid);
    let mut config = fuser::Config::default();
    config.acl = fuser::SessionACL::All;
    let session = fuser::Session::from_fd(vfs, fuse, fuser::SessionACL::All, config).context("FUSE handshake")?;
    let _fuse_session = session.spawn().context("FUSE session")?;

    // Overlay: writes go to a private tmpfs.
    mount("tmpfs", &rw, Some("tmpfs"), libc::MS_NOSUID | libc::MS_NODEV, Some("mode=0755"))?;
    let upper = rw.join("upper");
    let work = rw.join("work");
    fs::create_dir(&upper)?;
    fs::create_dir(&work)?;
    mount(
        "overlay",
        &root,
        Some("overlay"),
        0,
        Some(&format!(
            "lowerdir={},upperdir={},workdir={},userxattr",
            lower.display(),
            upper.display(),
            work.display()
        )),
    )?;
    for d in ["dev", "proc", "sys"] {
        mount(&format!("/{d}"), &root.join(d), None, libc::MS_BIND | libc::MS_REC, None)?;
    }
    // A private /tmp, except that a project living under /tmp stays visible
    // (and writable through the overlay) at its usual path.
    let project_in_tmp = job.project.strip_prefix("/tmp/").filter(|p| !p.is_empty() && !p.contains(".."));
    let held = jobdir.join("project");
    if let Some(rel) = project_in_tmp {
        fs::create_dir_all(&held)?;
        mount(&root.join("tmp").join(rel).to_string_lossy(), &held, None, libc::MS_BIND | libc::MS_REC, None)?;
    }
    mount("tmpfs", &root.join("tmp"), Some("tmpfs"), libc::MS_NOSUID | libc::MS_NODEV, Some("mode=1777"))?;
    if let Some(rel) = project_in_tmp {
        let target = root.join("tmp").join(rel);
        fs::create_dir_all(&target)?;
        mount(&held.to_string_lossy(), &target, None, libc::MS_BIND | libc::MS_REC, None)?;
    }

    // Run the job.
    let root_c = cstr(root.to_string_lossy());
    let cwd_c = cstr(&job.cwd);
    let umask = job.umask as libc::mode_t;
    let mut cmd = Command::new(&job.argv[0]);
    cmd.args(&job.argv[1..])
        .env_clear()
        .envs(job.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        cmd.pre_exec(move || {
            if libc::chroot(root_c.as_ptr()) != 0 || libc::chdir(cwd_c.as_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::umask(umask);
            libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    let out = cmd.output().with_context(|| format!("run {}", job.argv[0]))?;

    let mut outputs = Vec::new();
    collect(&upper, "", &mut outputs)?;
    Ok(ExecResult { exit_code: exit_code(out.status), stdout: out.stdout, stderr: out.stderr, outputs })
}

fn has_xattr(path: &Path, name: &str) -> bool {
    let p = cstr(path.to_string_lossy());
    let n = cstr(name);
    unsafe { libc::lgetxattr(p.as_ptr(), n.as_ptr(), std::ptr::null_mut(), 0) >= 0 }
}

/// Turns the overlay's upper dir into a list of changes.
///
/// PATENT BOUNDARY (US 11,687,362 B2 / EP 4327213 A1): Outputs collected here
/// are only for transferring a remote job's writes back to the initiator. Do
/// not store these discovered outputs in a result cache to skip and reuse
/// outputs of subsequent tasks.
pub fn collect(dir: &Path, rel: &str, out: &mut Vec<Output>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.flatten().collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = e.path();
        let rel_path = format!("{rel}/{name}");
        let m = fs::symlink_metadata(&path)?;
        let ft = m.file_type();
        let mode = m.permissions().mode() & 0o7777;
        if ft.is_char_device() && m.rdev() == 0 {
            out.push(Output::Deleted { path: rel_path });
        } else if ft.is_dir() {
            if has_xattr(&path, "user.overlay.opaque") {
                // Directory was removed and recreated: drop the old contents first.
                out.push(Output::Deleted { path: rel_path.clone() });
            }
            out.push(Output::Dir { path: rel_path.clone(), mode });
            collect(&path, &rel_path, out)?;
        } else if ft.is_symlink() {
            let target = fs::read_link(&path)?.to_string_lossy().into_owned();
            out.push(Output::Symlink { path: rel_path, target });
        } else if ft.is_file() {
            if m.len() == 0 && has_xattr(&path, "user.overlay.whiteout") {
                out.push(Output::Deleted { path: rel_path });
                continue;
            }
            let mut data = Vec::with_capacity(m.len() as usize);
            File::open(&path)?.read_to_end(&mut data)?;
            out.push(Output::File { path: rel_path, mode, data: Blob::pack(&data) });
        }
    }
    Ok(())
}

/// `corefarm-helper sandbox-probe <dir>`: checks that this machine allows
/// everything `run` needs, without running a job. Exit code 0 means yes, 2
/// that all but the network namespace works. The caller removes `dir`
/// afterwards.
pub fn probe(dir: &Path) -> ! {
    let r = (|| -> Result<()> {
        let (lower, rw, root) = (dir.join("lower"), dir.join("rw"), dir.join("root"));
        for d in [&lower, &rw, &root] {
            fs::create_dir_all(d)?;
        }
        (|| -> Result<()> {
            enter_namespaces()?;
            fs::OpenOptions::new().read(true).write(true).open("/dev/fuse").context("open /dev/fuse")?;
            mount("tmpfs", &rw, Some("tmpfs"), 0, None)?;
            fs::create_dir(rw.join("u"))?;
            fs::create_dir(rw.join("w"))?;
            mount(
                "overlay",
                &root,
                Some("overlay"),
                0,
                Some(&format!(
                    "lowerdir={},upperdir={},workdir={},userxattr",
                    lower.display(),
                    rw.join("u").display(),
                    rw.join("w").display()
                )),
            )?;
            Ok(())
        })()
    })();
    if let Err(e) = r {
        let _ = writeln!(std::io::stderr(), "{e:#}");
        std::process::exit(1)
    }
    match isolate_network() {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "{e:#}");
            std::process::exit(2)
        }
    }
}
