//! Asks GitHub every hour whether there is a new release. The web UI then shows
//! a note with an "Upgrade" button.
//!
//! It only sends a plain request, nothing about the farm. `release_check = false`
//! in the config file turns it off. Without internet access, nothing happens.

use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use corefarm_proto::update::{Version, agent_version};
use serde::{Deserialize, Serialize};

use crate::Coordinator;

const LATEST: &str = "https://api.github.com/repos/thorsten-klein/corefarm/releases/latest";
/// For tests only: asked instead of GitHub.
const URL_ENV: &str = "COREFARM_RELEASE_URL";
/// GitHub allows 60 requests per hour and address without a login.
const INTERVAL: Duration = Duration::from_secs(60 * 60);
const PACKAGE_END: &str = "-all-systems.tar.gz";

/// A release that is newer than this coordinator.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Release {
    pub version: String,
    /// The package for all systems.
    pub url: String,
    /// The page with the release notes.
    pub notes: String,
}

/// GitHub's answer. Without any release, it only has a `message`.
#[derive(Deserialize)]
struct Answer {
    tag_name: Option<String>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<Asset>,
    message: Option<String>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// The release in `answer`, if it is newer than `running` and has its package:
/// GitHub builds that after the release is published.
fn newer(answer: &[u8], running: &str) -> Result<Option<Release>> {
    let a: Answer = serde_json::from_slice(answer).context("unexpected answer")?;
    let Some(tag) = a.tag_name else {
        return match a.message.as_deref() {
            Some("Not Found") => Ok(None),
            other => bail!("{}", other.unwrap_or("unexpected answer")),
        };
    };
    let Some(version) = Version::parse(&tag) else { return Ok(None) };
    if Version::parse(running).is_some_and(|r| version <= r) {
        return Ok(None);
    }
    let web = |url: &str| url.starts_with("https://") || url.starts_with("http://");
    let package = a.assets.into_iter().find(|f| f.name.ends_with(PACKAGE_END) && web(&f.browser_download_url));
    Ok(package.filter(|_| web(&a.html_url)).map(|p| Release {
        version: version.to_string(),
        url: p.browser_download_url,
        notes: a.html_url,
    }))
}

fn ask(url: &str) -> Result<Vec<u8>> {
    let out = Command::new("curl")
        .args(["-sSL", "--proto", "=https,http", "--proto-redir", "=https,http", "--connect-timeout", "20"])
        .args(["--max-time", "60", "--max-filesize", "4000000", "-A", "corefarm", "--url", url])
        .output()
        .context("run curl")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

/// Checks now and then every [`INTERVAL`], in the background.
pub fn watch(coord: &Arc<Coordinator>) {
    let coord = Arc::clone(coord);
    let url = std::env::var(URL_ENV).unwrap_or_else(|_| LATEST.to_owned());
    thread::spawn(move || {
        let mut last_error = String::new();
        loop {
            match ask(&url).and_then(|answer| newer(&answer, &agent_version())) {
                Ok(found) => {
                    last_error.clear();
                    let mut release = coord.release.lock().unwrap();
                    if let Some(r) = found.as_ref().filter(|_| *release != found) {
                        eprintln!("[coordinator] release {} is available: {}", r.version, r.notes);
                    }
                    *release = found;
                }
                Err(e) => {
                    // Once is enough, for example without internet access.
                    let e = format!("{e:#}");
                    if e != last_error {
                        eprintln!("[coordinator] can't check for a new release: {e}");
                        last_error = e;
                    }
                }
            }
            thread::sleep(INTERVAL);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_newer_releases_with_a_package() {
        let answer = |tag: &str, file: &str| {
            serde_json::json!({
                "tag_name": tag, "html_url": "https://example.com/notes",
                "assets": [
                    { "name": "SHA256SUMS", "browser_download_url": "https://example.com/sums" },
                    { "name": file, "browser_download_url": "https://example.com/file" },
                ],
            })
            .to_string()
        };
        let package = "corefarm-0.2.0-all-systems.tar.gz";
        let find = |tag: &str, file: &str, running: &str| newer(answer(tag, file).as_bytes(), running).unwrap();
        let r = find("v0.2.0", package, "0.2.0-dev.5.gabc").unwrap();
        assert_eq!((r.version.as_str(), r.url.as_str()), ("0.2.0", "https://example.com/file"));
        assert!(find("v0.2.0", package, "0.1.9").is_some());
        assert_eq!(find("v0.2.0", package, "0.2.0"), None);
        assert_eq!(find("v0.2.0", package, "0.2.1-dev.1.gabc"), None);
        assert_eq!(find("v0.2.0", "other.zip", "0.1.0"), None, "still building");
        assert_eq!(find("nightly", package, "0.1.0"), None);
    }

    #[test]
    fn no_release_is_no_error() {
        assert_eq!(newer(br#"{"message": "Not Found", "status": "404"}"#, "0.1.0").unwrap(), None);
        let e = newer(br#"{"message": "API rate limit exceeded"}"#, "0.1.0").unwrap_err();
        assert!(e.to_string().contains("rate limit"));
        assert!(newer(b"<html>", "0.1.0").is_err());
        let bad = br#"{"tag_name": "v9.0.0", "html_url": "javascript:alert(1)", "assets":
            [{"name": "corefarm-9.0.0-all-systems.tar.gz", "browser_download_url": "https://example.com/f"}]}"#;
        assert_eq!(newer(bad, "0.1.0").unwrap(), None);
    }
}
