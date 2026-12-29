//! Files served without a login: release archives and the documentation.
//!
//! The install scripts are for the commands in the "Add a machine" dialog. They
//! download an archive, check it and set the machine up. The setup scripts put their own archive into `downloads` next to
//! the state file. Archives in the update directory are served as well.
//!
//! No login is needed: a new machine has none, and the archives hold no
//! secrets.
//!
//! The documentation (HTML) is in `docs` next to this program, where the setup
//! scripts put it. Without it, `/docs/` leads to the public one.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use corefarm_proto::update::{UpdateOffer, Version, sha256_file, target_fit};

use crate::Coordinator;
use crate::http::{Request, Response};

/// Where they are served.
pub const PATH: &str = "/download/";
const DIR: &str = "downloads";
pub const DOCS_PATH: &str = "/docs/";
const PUBLIC_DOCS: &str = "https://thorsten-klein.github.io/corefarm/";
/// Targets with a setup script, and their kind of archive.
const TARGETS: [(&str, &str); 3] = [
    ("x86_64-unknown-linux-musl", ".tar.gz"),
    ("aarch64-unknown-linux-musl", ".tar.gz"),
    ("x86_64-pc-windows-msvc", ".zip"),
];

const INSTALL_SH: &str = include_str!("install.sh");
const INSTALL_PS1: &str = include_str!("install.ps1");

/// Where the request found this web UI. The address becomes part of a script,
/// so only plain ones are accepted.
fn base_url(req: &Request) -> Option<String> {
    let host = req.header("host")?;
    let plain = !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c));
    let https = req.header("x-forwarded-proto") == Some("https");
    plain.then(|| format!("{}://{host}", if https { "https" } else { "http" }))
}

/// The target of `corefarm-<target>.tar.gz` or `corefarm-<version>-<target>.tar.gz`.
fn target_of(name: &str) -> Option<&'static str> {
    // The name becomes part of a shell command.
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
        return None;
    }
    let rest = name.strip_prefix("corefarm-")?;
    TARGETS
        .iter()
        .find(|(target, ext)| {
            let stem = rest.strip_suffix(ext).and_then(|r| r.strip_suffix(target));
            stem.is_some_and(|version| version.is_empty() || version.ends_with('-'))
        })
        .map(|(target, _)| *target)
}

/// The file in `dir` for a path below `/docs/`. Only plain names are allowed,
/// so it can't leave `dir`.
fn docs_file(dir: &Path, path: &str) -> Option<PathBuf> {
    let mut file = dir.to_owned();
    for name in path.split('/').filter(|n| !n.is_empty()) {
        if name.starts_with('.') || !name.chars().all(|c| c.is_ascii_alphanumeric() || "._-+@".contains(c)) {
            return None;
        }
        file.push(name);
    }
    if path.is_empty() || path.ends_with('/') {
        file.push("index.html");
    }
    file.is_file().then_some(file)
}

fn content_type(file: &Path) -> &'static str {
    match file.extension().and_then(OsStr::to_str).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Serves the documentation; `path` is what follows `/docs/`.
pub fn docs(path: &str) -> Response {
    let dir = std::env::current_exe().map(|exe| exe.with_file_name("docs")).unwrap_or_default();
    if !dir.join("index.html").is_file() {
        return Response::redirect(PUBLIC_DOCS);
    }
    match docs_file(&dir, path).and_then(|f| Some((content_type(&f), std::fs::read(f).ok()?))) {
        Some((kind, body)) => Response::new(200, kind, body),
        None => Response::error(404, "no such page"),
    }
}

impl Coordinator {
    pub fn download_dir(&self) -> PathBuf {
        self.state_file.with_file_name(DIR)
    }

    /// The newest archive for each target: its name and path.
    fn downloads(&self) -> BTreeMap<&'static str, (String, PathBuf)> {
        let mut newest: BTreeMap<&str, (SystemTime, String, PathBuf)> = BTreeMap::new();
        let dirs = [Some(self.download_dir()), self.updates.dir().map(PathBuf::from)];
        for entry in dirs.into_iter().flatten().filter_map(|d| d.read_dir().ok()).flatten().flatten() {
            let Ok(name) = entry.file_name().into_string() else { continue };
            let Some(target) = target_of(&name) else { continue };
            let Some(modified) = entry.metadata().ok().filter(|m| m.is_file()).and_then(|m| m.modified().ok()) else {
                continue;
            };
            if newest.get(target).is_none_or(|(t, ..)| modified > *t) {
                newest.insert(target, (modified, name, entry.path()));
            }
        }
        newest.into_iter().map(|(target, (_, name, path))| (target, (name, path))).collect()
    }

    /// The archive for a machine with this target, for `corefarm upgrade`.
    pub fn package(&self, agent: &str) -> Option<(UpdateOffer, PathBuf)> {
        let found = self.downloads().into_iter().filter_map(|(t, d)| Some((target_fit(t, agent)?, t, d)));
        let (_, target, (name, path)) = found.max_by_key(|(fit, ..)| *fit)?;
        let version = name.strip_prefix("corefarm-")?.split_once(&format!("-{target}"))?.0;
        let version = Version::parse(version)?.to_string();
        let size = path.metadata().ok()?.len();
        let sha256 = sha256_file(&path).map_err(|e| eprintln!("[coordinator] package: {e:#}")).ok()?;
        Some((UpdateOffer { version, sha256, size, pinned: false }, path))
    }

    /// `{target: {file, sha256}}` for the dialog.
    pub fn downloads_json(&self) -> serde_json::Value {
        let list = self.downloads().into_iter().filter_map(|(target, (file, path))| {
            let sha256 = sha256_file(&path).map_err(|e| eprintln!("[coordinator] download: {e:#}")).ok()?;
            Some((target.to_owned(), serde_json::json!({ "file": file, "sha256": sha256 })))
        });
        serde_json::Value::Object(list.collect())
    }

    /// Serves `/install.sh` or `/install.ps1`, for this address and its archives.
    pub fn install_script(&self, req: &Request, windows: bool) -> Response {
        let Some(base) = base_url(req) else { return Response::error(400, "bad Host header") };
        let downloads = self.downloads_json();
        let package = |target: &str| {
            let d = &downloads[target];
            Some(format!("{} {}", d["file"].as_str()?, d["sha256"].as_str()?))
        };
        let script = if windows {
            INSTALL_PS1.replace("@WINDOWS@", &package(TARGETS[2].0).unwrap_or_default())
        } else {
            let line = |(target, _): &(&str, &str)| {
                let machine = target.split('-').next()?;
                Some(format!("        {machine}) echo \"{}\" ;;", package(target)?))
            };
            let lines: Vec<String> = TARGETS[..2].iter().filter_map(line).collect();
            INSTALL_SH.replace("@PACKAGES@", &lines.join("\n"))
        };
        Response::new(200, "text/plain; charset=utf-8", script.replace("@BASE@", &base).into_bytes())
    }

    /// Serves an archive from the listing, never a path from the request.
    pub fn download(&self, name: &str) -> Response {
        match self.downloads().into_values().find(|(file, _)| file == name) {
            Some((file, path)) => {
                Response::file(&path, &file).unwrap_or_else(|e| Response::error(404, format!("{e:#}")))
            }
            None => Response::error(404, "no such archive"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_scripts_only_take_plain_addresses() {
        let base = |host: &str, proto: &str| {
            let headers = vec![("Host".into(), host.into()), ("X-Forwarded-Proto".into(), proto.into())];
            base_url(&Request { method: "GET".into(), path: "/install.sh".into(), headers, body: Vec::new() })
        };
        assert_eq!(base("dev-s5:7680", "").unwrap(), "http://dev-s5:7680");
        assert_eq!(base("[fd00::1]:7680", "").unwrap(), "http://[fd00::1]:7680");
        assert_eq!(base("farm.example.com", "https").unwrap(), "https://farm.example.com");
        for bad in ["", "a$(id)", "a;b", "a\"b", "a'b", "a b", "a`b"] {
            assert_eq!(base(bad, ""), None, "{bad}");
        }
    }

    #[test]
    fn docs_stay_in_their_directory() {
        let dir = std::env::temp_dir().join(format!("corefarm-docs-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("docs/_static")).unwrap();
        for f in ["secret", "docs/index.html", "docs/.hidden", "docs/_static/a.css"] {
            std::fs::write(dir.join(f), f).unwrap();
        }
        let docs = dir.join("docs");
        for (path, file) in [("", "index.html"), ("index.html", "index.html"), ("_static/a.css", "_static/a.css")] {
            assert_eq!(docs_file(&docs, path), Some(docs.join(file)), "{path}");
        }
        for bad in
            ["../secret", "..%2fsecret", "_static/../../secret", "..\\secret", ".hidden", "C:/x", "_static", "no"]
        {
            assert_eq!(docs_file(&docs, bad), None, "{bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_names() {
        assert_eq!(target_of("corefarm-x86_64-unknown-linux-musl.tar.gz"), Some("x86_64-unknown-linux-musl"));
        assert_eq!(target_of("corefarm-v1.2.0-x86_64-pc-windows-msvc.zip"), Some("x86_64-pc-windows-msvc"));
        for bad in [
            "corefarm-x86_64-unknown-linux-musl.zip",
            "corefarm-1$(id)-x86_64-unknown-linux-musl.tar.gz",
            "corefarm-docs.pdf",
            "../corefarm-x86_64-unknown-linux-musl.tar.gz",
            "coordinator.json",
        ] {
            assert_eq!(target_of(bad), None, "{bad}");
        }
    }
}
