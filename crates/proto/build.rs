//! Sets the version of all programs, see `VERSION` in `lib.rs`.

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=COREFARM_BUILD_VERSION");
    println!("cargo:rerun-if-changed=../../packaging/version.sh");
    // These change with every commit and tag. Cargo always runs this again for missing files.
    for file in ["logs/HEAD", "packed-refs", "refs/tags"] {
        if let Some(path) = output("git", &["rev-parse", "--git-path", file]).filter(|p| Path::new(p).exists()) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    let given = std::env::var("COREFARM_BUILD_VERSION").ok().filter(|v| !v.is_empty());
    let version = given.or_else(|| output("sh", &["../../packaging/version.sh"]));
    // Without git, for example from a source archive: 0.0.0.
    println!("cargo:rustc-env=COREFARM_VERSION={}", version.unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned()));
}

/// What a command prints, if it works.
fn output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok().filter(|o| o.status.success())?;
    let text = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}
