//! Optional login for the web UI and API.
//!
//! Users and API tokens come from a TOML file (`--users`):
//!
//! ```toml
//! [[user]]
//! name = "alice"
//! role = "admin"            # or "viewer"
//! password = "pbkdf2-sha256$600000$<salt hex>$<hash hex>"   # corefarm-coordinator hash-password
//!
//! [[token]]
//! name = "ci"
//! role = "viewer"
//! sha256 = "<hex>"          # corefarm-coordinator gen-token
//! ```
//!
//! Passwords are stored as PBKDF2-HMAC-SHA256 hashes. API tokens are random
//! 256-bit values, so a plain SHA-256 of the token is enough to store them.
//! Browser sessions live in memory and end on restart.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use corefarm_proto::join::PasswordKey;
use corefarm_proto::pki;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

/// OWASP's 2023 recommendation for PBKDF2-HMAC-SHA256.
pub const DEFAULT_ITERATIONS: u32 = 600_000;
pub const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
pub const COOKIE: &str = "cf_session";
/// For new passwords. They can also add machines, so they should not be short.
pub const MIN_PASSWORD: usize = 8;
const SCHEME: &str = "pbkdf2-sha256";
static PBKDF2: ring::pbkdf2::Algorithm = ring::pbkdf2::PBKDF2_HMAC_SHA256;

#[derive(Deserialize, Serialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Viewer,
    Admin,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct User {
    pub name: String,
    pub role: Role,
    pub password: String,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Token {
    pub name: String,
    pub role: Role,
    pub sha256: String,
}

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct Users {
    pub user: Vec<User>,
    pub token: Vec<Token>,
}

/// Who made a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub user: String,
    pub role: Role,
    /// Authenticated by an `Authorization` header rather than a cookie, so
    /// the request can't be a cross-site forgery.
    pub bearer: bool,
}

impl Users {
    pub fn load(path: &Path) -> Result<Users> {
        Self::parse(path, &std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?)
    }

    fn parse(path: &Path, text: &str) -> Result<Users> {
        let users: Users = toml::from_str(text).with_context(|| format!("{}", path.display()))?;
        for u in &users.user {
            parse_hash(&u.password).with_context(|| format!("{}: user {}", path.display(), u.name))?;
        }
        if users.user.is_empty() && users.token.is_empty() {
            bail!("{}: no [[user]] or [[token]] entries", path.display());
        }
        Ok(users)
    }

    /// Changes a password in the users file; everything else in it stays as it
    /// is. With `create`, a missing user (and file) is added, as an admin.
    /// Returns the new content.
    pub fn set_password(path: &Path, name: &str, password: &str, create: bool) -> Result<Users> {
        if password.chars().count() < MIN_PASSWORD {
            bail!("the password must have at least {MIN_PASSWORD} characters");
        }
        let new = !path.exists();
        let text = if new && create { String::new() } else { std::fs::read_to_string(path)? };
        let users: Users = toml::from_str(&text).with_context(|| format!("{}", path.display()))?;
        let hash = hash_password(password, DEFAULT_ITERATIONS);
        let text = match users.user.iter().find(|u| u.name == name) {
            // Hashes are salted, so each is there only once.
            Some(u) if text.matches(&u.password).count() == 1 => text.replace(&u.password, &hash),
            Some(_) => bail!("{}: can't find the password of {name}", path.display()),
            None if !create => bail!("{}: no user {name}", path.display()),
            None if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) => {
                bail!("user names use letters, digits, '.', '_' and '-'")
            }
            None => format!("{text}\n[[user]]\nname = \"{name}\"\nrole = \"admin\"\npassword = \"{hash}\"\n"),
        };
        let users = Self::parse(path, &text)?;
        // Written next to it and renamed, so the file is never half there.
        let temp = path.with_extension("toml.new");
        let _ = std::fs::remove_file(&temp);
        pki::write_file(&temp, text.trim_start().as_bytes(), true)?;
        let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        pki::give_to_owner_of(if new { dir } else { path }, &temp)?;
        std::fs::rename(&temp, path).with_context(|| format!("replace {}", path.display()))?;
        Ok(users)
    }

    /// The password hash of an admin, to check a join with a password.
    pub fn join_key(&self, name: &str) -> Option<PasswordKey> {
        let u = self.user.iter().find(|u| u.name == name && u.role == Role::Admin)?;
        let (iterations, salt, key) = parse_hash(&u.password).ok()?;
        Some(PasswordKey { iterations: iterations.get(), salt: salt.to_owned(), key })
    }

    pub fn check_password(&self, name: &str, password: &str) -> Option<Identity> {
        let u = self.user.iter().find(|u| u.name == name)?;
        verify_password(password, &u.password).then(|| Identity { user: u.name.clone(), role: u.role, bearer: false })
    }

    pub fn check_token(&self, token: &str) -> Option<Identity> {
        let h = token_hash(token);
        let t = self.token.iter().find(|t| constant_time_eq(t.sha256.to_ascii_lowercase().as_bytes(), h.as_bytes()))?;
        Some(Identity { user: format!("token:{}", t.name), role: t.role, bearer: true })
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `bytes` random bytes as hex.
pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    SystemRandom::new().fill(&mut buf).expect("system random number generator");
    hex(&buf)
}

pub fn hash_password(password: &str, iterations: u32) -> String {
    let iterations = iterations.max(1);
    let salt = random_hex(16);
    let mut out = [0u8; 32];
    let n = NonZeroU32::new(iterations).expect("at least 1");
    ring::pbkdf2::derive(PBKDF2, n, salt.as_bytes(), password.as_bytes(), &mut out);
    format!("{SCHEME}${iterations}${salt}${}", hex(&out))
}

fn parse_hash(encoded: &str) -> Result<(NonZeroU32, &str, Vec<u8>)> {
    let mut parts = encoded.split('$');
    let (Some(SCHEME), Some(iter), Some(salt), Some(hash), None) =
        (parts.next(), parts.next(), parts.next(), parts.next(), parts.next())
    else {
        bail!("password must be a hash from `corefarm-coordinator hash-password`");
    };
    let iter = iter.parse::<u32>().ok().and_then(NonZeroU32::new).context("bad iteration count")?;
    let hash = unhex(hash).filter(|h| !h.is_empty()).context("bad hash")?;
    Ok((iter, salt, hash))
}

pub fn verify_password(password: &str, encoded: &str) -> bool {
    let Ok((iter, salt, hash)) = parse_hash(encoded) else { return false };
    ring::pbkdf2::verify(PBKDF2, iter, salt.as_bytes(), password.as_bytes(), &hash).is_ok()
}

pub fn token_hash(token: &str) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()).as_ref())
}

struct Session {
    user: String,
    role: Role,
    expires: Instant,
}

/// Browser sessions: random cookie value -> user.
#[derive(Default)]
pub struct Sessions {
    map: Mutex<HashMap<String, Session>>,
}

impl Sessions {
    pub fn create(&self, id: &Identity, now: Instant) -> String {
        let token = random_hex(32);
        let mut map = self.map.lock().unwrap();
        map.retain(|_, s| s.expires > now);
        map.insert(token.clone(), Session { user: id.user.clone(), role: id.role, expires: now + SESSION_TTL });
        token
    }

    pub fn lookup(&self, token: &str, now: Instant) -> Option<Identity> {
        let map = self.map.lock().unwrap();
        let s = map.get(token).filter(|s| s.expires > now)?;
        Some(Identity { user: s.user.clone(), role: s.role, bearer: false })
    }

    /// Ends all sessions of `user` but the one with this token.
    pub fn remove_others(&self, user: &str, keep: &str) {
        self.map.lock().unwrap().retain(|token, s| s.user != user || token == keep);
    }

    pub fn remove(&self, token: &str) {
        self.map.lock().unwrap().remove(token);
    }
}

/// The value of cookie `name` in a `Cookie` header.
pub fn cookie<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    header.split(';').filter_map(|c| c.trim().split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v)
}

pub fn session_cookie(token: &str) -> String {
    format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}", SESSION_TTL.as_secs())
}

pub fn clear_cookie() -> String {
    format!("{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords() {
        let h = hash_password("s3cret", 1000);
        assert!(h.starts_with("pbkdf2-sha256$1000$"));
        assert!(verify_password("s3cret", &h));
        assert!(!verify_password("s3cret ", &h));
        assert!(!verify_password("s3cret", "plain"));
        assert!(!verify_password("s3cret", "pbkdf2-sha256$0$aa$bb"));
        // Salted: the same password hashes differently each time.
        assert_ne!(h, hash_password("s3cret", 1000));
    }

    #[test]
    fn users_file() {
        let dir = std::env::temp_dir().join(format!("corefarm-users-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("users.toml");
        let token = "abc123";
        std::fs::write(
            &path,
            format!(
                "[[user]]\nname = \"ann\"\nrole = \"admin\"\npassword = \"{}\"\n\
                 [[token]]\nname = \"ci\"\nrole = \"viewer\"\nsha256 = \"{}\"\n",
                hash_password("pw", 100),
                token_hash(token)
            ),
        )
        .unwrap();
        let u = Users::load(&path).unwrap();
        assert_eq!(u.check_password("ann", "pw").unwrap().role, Role::Admin);
        assert!(u.check_password("ann", "nope").is_none());
        assert!(u.check_password("bob", "pw").is_none());
        let t = u.check_token(token).unwrap();
        assert_eq!((t.user.as_str(), t.role, t.bearer), ("token:ci", Role::Viewer, true));
        assert!(u.check_token("abc124").is_none());

        std::fs::write(&path, "[[user]]\nname = \"x\"\nrole = \"admin\"\npassword = \"hunter2\"\n").unwrap();
        assert!(Users::load(&path).is_err(), "plain-text passwords are refused");
        std::fs::write(&path, "").unwrap();
        assert!(Users::load(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_password() {
        let dir = std::env::temp_dir().join(format!("corefarm-setpw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("users.toml");
        assert!(Users::set_password(&path, "admin", "long enough", false).is_err(), "no file");
        assert!(Users::set_password(&path, "admin", "short", true).is_err());
        assert!(Users::set_password(&path, "a\"b", "long enough", true).is_err());
        Users::set_password(&path, "admin", "long enough", true).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("long enough"));
        std::fs::write(&path, format!("# keep me\n{text}")).unwrap();
        let u = Users::set_password(&path, "admin", "another one", false).unwrap();
        for u in [&u, &Users::load(&path).unwrap()] {
            assert_eq!(u.check_password("admin", "another one").unwrap().role, Role::Admin);
            assert!(u.check_password("admin", "long enough").is_none());
        }
        assert!(std::fs::read_to_string(&path).unwrap().starts_with("# keep me\n"));
        assert!(u.join_key("admin").is_some() && u.join_key("bob").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sessions_expire() {
        let s = Sessions::default();
        let id = Identity { user: "ann".into(), role: Role::Viewer, bearer: false };
        let t0 = Instant::now();
        let token = s.create(&id, t0);
        assert_eq!(token.len(), 64);
        assert_eq!(s.lookup(&token, t0 + Duration::from_secs(60)), Some(id.clone()));
        assert_eq!(s.lookup(&token, t0 + SESSION_TTL + Duration::from_secs(1)), None);
        assert_eq!(s.lookup("forged", t0), None);
        let t2 = s.create(&id, t0);
        s.remove(&t2);
        assert_eq!(s.lookup(&t2, t0), None);
    }

    #[test]
    fn cookies() {
        assert_eq!(cookie("a=1; cf_session=xyz; b=2", COOKIE), Some("xyz"));
        assert_eq!(cookie("cf_sessionx=1", COOKIE), None);
        assert!(session_cookie("t").contains("HttpOnly; SameSite=Strict"));
        assert!(Role::Admin > Role::Viewer);
    }
}
