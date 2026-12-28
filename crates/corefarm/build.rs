//! Builds the LD_PRELOAD interception shim on Linux and embeds it into the
//! `corefarm` binary, so `corefarm run` works from a single file.
//!
//! The shim is a separate shared library loaded into the build tool's
//! processes, so it is compiled with the host C compiler even when `corefarm`
//! itself targets musl. It must load into any libc, old or new: it is linked
//! without libc and finds its symbols in the process at run time.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

fn main() {
    println!("cargo::rustc-check-cfg=cfg(corefarm_shim)");
    println!("cargo::rerun-if-changed=shim/corefarm_shim.c");
    println!("cargo::rerun-if-env-changed=COREFARM_SHIM_CC");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let host = std::env::var("HOST").unwrap_or_default();
    let target = std::env::var("TARGET").unwrap_or_default();
    if target_os != "linux" {
        return;
    }
    // Only native builds: the shim must match the CPU of the machine it runs on.
    let arch = |t: &str| t.split('-').next().unwrap_or_default().to_owned();
    if arch(&host) != arch(&target) {
        println!("cargo::warning=cross-compiling: `corefarm run` (interception shim) disabled");
        return;
    }

    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("libcorefarm_shim.so");
    let cc = std::env::var("COREFARM_SHIM_CC").unwrap_or_else(|_| "cc".into());
    match build_shim(&cc, &out) {
        Ok(s) if s.success() => println!("cargo::rustc-cfg=corefarm_shim"),
        Ok(s) => println!("cargo::warning=building the interception shim failed ({s}); `corefarm run` disabled"),
        Err(e) => println!("cargo::warning=no C compiler ({cc}: {e}); `corefarm run` disabled"),
    }
}

fn build_shim(cc: &str, out: &Path) -> std::io::Result<ExitStatus> {
    // dlsym() lives in libdl.so.2 before glibc 2.34, and the build tool may not
    // have loaded it. Linking an empty library of that name makes the shim load
    // it, without a symbol version. Newer glibc still ships the file, and musl
    // maps the name to itself.
    let empty = out.with_file_name("empty.c");
    let libdl = out.with_file_name("libdl.so.2");
    std::fs::write(&empty, "")?;
    let status = Command::new(cc)
        .args(["-shared", "-fPIC", "-nostdlib", "-Wl,-soname,libdl.so.2", "-o"])
        .args([&libdl, &empty])
        .status()?;
    if !status.success() {
        return Ok(status);
    }
    Command::new(cc)
        .args(["-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-nostdlib"])
        // Both would call glibc-only helpers (__memcpy_chk, __stack_chk_fail).
        .args(["-U_FORTIFY_SOURCE", "-fno-stack-protector", "-o"])
        .arg(out)
        .args(["shim/corefarm_shim.c", "-Wl,--no-as-needed"])
        .arg(&libdl)
        .status()
}
