//! Builds the LD_PRELOAD interception shim on Linux and embeds it into the
//! `corefarm` binary, so `corefarm run` works from a single file.
//!
//! The shim is a separate shared library loaded into the build tool's
//! processes (usually glibc-based), so it is compiled with the host C
//! compiler even when `corefarm` itself targets musl.

use std::path::PathBuf;
use std::process::Command;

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
    let status = Command::new(&cc)
        .args(["-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-o"])
        .arg(&out)
        .arg("shim/corefarm_shim.c")
        .arg("-ldl")
        .status();
    match status {
        Ok(s) if s.success() => println!("cargo::rustc-cfg=corefarm_shim"),
        Ok(s) => println!("cargo::warning=building the interception shim failed ({s}); `corefarm run` disabled"),
        Err(e) => println!("cargo::warning=no C compiler ({cc}: {e}); `corefarm run` disabled"),
    }
}
