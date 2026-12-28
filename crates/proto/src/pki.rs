//! The farm's certificate authority: create it, issue certificates from it,
//! list what it issued and revoke certificates.
//!
//! A CA directory (`corefarm certs init DIR`) looks like this:
//!
//! ```text
//! ca.pem, ca.key           the farm CA; keep ca.key offline
//! helper.pem, helper.key   first helper certificate (CN "helper")
//! initiator.pem, .key      first initiator certificate (CN "initiator")
//! issued/<serial>.pem      public copy of every certificate the CA issued
//! revoked.txt              fingerprints of revoked certificates
//! <name>/                  default output directory of `certs issue --name <name>`
//! ```
//!
//! Every output directory is a complete TLS directory for `--tls`: `ca.pem`
//! plus `<role>.pem` and `<role>.key`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SerialNumber,
};

use crate::tls::SERVER_NAME;

/// Validity of the CA certificate.
pub const CA_DAYS: u32 = 3650;
/// Default validity of helper and initiator certificates.
pub const DEFAULT_DAYS: u32 = 1095;
/// Name of the revocation list in a CA or TLS directory.
pub const REVOKED_FILE: &str = "revoked.txt";
/// Directory in a CA directory with a copy of every issued certificate.
pub const ISSUED_DIR: &str = "issued";

/// What a certificate is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Connects to helpers, the coordinator and the cache server.
    Initiator,
    /// Serves initiators (helper, coordinator, HTTPS cache server) and is a
    /// client of the coordinator.
    Helper,
}

impl Role {
    pub fn parse(s: &str) -> Result<Role> {
        match s {
            "initiator" => Ok(Role::Initiator),
            "helper" | "server" => Ok(Role::Helper),
            other => bail!("unknown role {other:?} (use initiator or helper)"),
        }
    }

    /// Also the file stem in a TLS directory: `initiator.pem`, `helper.pem`.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Initiator => "initiator",
            Role::Helper => "helper",
        }
    }

    fn purposes(self) -> Vec<ExtendedKeyUsagePurpose> {
        match self {
            Role::Initiator => vec![ExtendedKeyUsagePurpose::ClientAuth],
            Role::Helper => vec![ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth],
        }
    }
}

/// A certificate to issue.
#[derive(Clone, Debug)]
pub struct Leaf {
    pub role: Role,
    /// Common name: who this certificate belongs to (`alice`, `ci`, `buildbox1`).
    pub name: String,
    pub days: u32,
    /// Extra DNS names or IP addresses for helper certificates, so standard
    /// HTTPS clients can verify the cache server or coordinator by address.
    pub sans: Vec<String>,
}

/// What [`issue`] wrote.
#[derive(Debug)]
pub struct Issued {
    pub files: Vec<PathBuf>,
    pub info: CertInfo,
}

/// A certificate, as `certs list` shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct CertInfo {
    /// Common name.
    pub name: String,
    pub role: Role,
    /// Serial number, hex.
    pub serial: String,
    /// End of validity, seconds since the Unix epoch.
    pub not_after: i64,
    /// SHA-256 of the certificate (DER), lowercase hex: what `revoked.txt` lists.
    pub fingerprint: String,
    pub sans: Vec<String>,
    pub revoked: bool,
}

impl CertInfo {
    /// `YYYY-MM-DD` of the last day of validity.
    pub fn expires(&self) -> String {
        date(self.not_after)
    }

    /// Days until expiry; negative when expired.
    pub fn days_left(&self) -> i64 {
        (self.not_after - now_secs()).div_euclid(86_400)
    }

    /// How a peer shows up in logs: `alice (initiator)`.
    pub fn label(&self) -> String {
        format!("{} ({})", self.name, self.role.as_str())
    }
}

fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// `YYYY-MM-DD` of a Unix time.
pub fn date(secs: i64) -> String {
    let (y, m, d) = civil(secs.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

fn ymd(secs: i64) -> (i32, u8, u8) {
    let (y, m, d) = civil(secs.div_euclid(86_400));
    (y as i32, m as u8, d as u8)
}

/// SHA-256 fingerprint of a DER certificate, lowercase hex.
pub fn fingerprint(der: &[u8]) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, der);
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Normalizes a fingerprint as people paste it: `AB:CD:...`, `sha256:abcd...`.
pub fn normalize_fingerprint(s: &str) -> String {
    let s = s.trim();
    let s = s.strip_prefix("sha256:").or_else(|| s.strip_prefix("SHA256:")).unwrap_or(s);
    s.chars().filter(|c| *c != ':').flat_map(char::to_lowercase).collect()
}

fn general_name(n: &x509_parser::extensions::GeneralName<'_>) -> Option<String> {
    use x509_parser::extensions::GeneralName;
    match n {
        GeneralName::DNSName(d) => Some((*d).to_owned()),
        GeneralName::IPAddress(b) if b.len() == 4 => Some(std::net::Ipv4Addr::new(b[0], b[1], b[2], b[3]).to_string()),
        GeneralName::IPAddress(b) if b.len() == 16 => {
            let mut a = [0u8; 16];
            a.copy_from_slice(b);
            Some(std::net::Ipv6Addr::from(a).to_string())
        }
        _ => None,
    }
}

/// Reads name, role, validity and fingerprint of a DER certificate. Helper
/// certificates are the ones valid for server authentication.
pub fn info(der: &[u8]) -> Result<CertInfo> {
    let (_, cert) = x509_parser::parse_x509_certificate(der).map_err(|e| anyhow::anyhow!("parse certificate: {e}"))?;
    let name =
        cert.subject().iter_common_name().next().and_then(|cn| cn.as_str().ok()).unwrap_or("(no name)").to_owned();
    let server = cert.extended_key_usage().ok().flatten().is_some_and(|e| e.value.server_auth);
    let sans = cert
        .subject_alternative_name()
        .ok()
        .flatten()
        .map(|s| s.value.general_names.iter().filter_map(general_name).collect())
        .unwrap_or_default();
    Ok(CertInfo {
        name,
        role: if server { Role::Helper } else { Role::Initiator },
        serial: cert.raw_serial().iter().map(|b| format!("{b:02x}")).collect(),
        not_after: cert.validity().not_after.timestamp(),
        fingerprint: fingerprint(der),
        sans,
        revoked: false,
    })
}

/// The first certificate of a PEM file, as DER.
fn read_der(path: &Path) -> Result<Vec<u8>> {
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject;
    let cert = CertificateDer::from_pem_file(path).with_context(|| format!("read {}", path.display()))?;
    Ok(cert.as_ref().to_vec())
}

/// Info about the certificate in a PEM file.
pub fn info_file(path: &Path) -> Result<CertInfo> {
    info(&read_der(path)?).with_context(|| path.display().to_string())
}

/// Names usable as common names and directory names.
pub fn check_name(name: &str) -> Result<()> {
    let ok_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@');
    if name.is_empty() || name.len() > 64 || !name.chars().all(ok_char) || name.starts_with(['-', '.']) {
        bail!("invalid name {name:?}: use 1-64 letters, digits, '.', '_', '-' or '@', not starting with '-' or '.'");
    }
    if name == ISSUED_DIR {
        bail!("{name:?} is reserved");
    }
    Ok(())
}

fn random_serial() -> Result<SerialNumber> {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 16];
    ring::rand::SystemRandom::new().fill(&mut b).map_err(|_| anyhow::anyhow!("no random numbers"))?;
    // Positive and without a leading zero byte, as DER integers want.
    b[0] = (b[0] & 0x7f) | 0x40;
    Ok(SerialNumber::from_slice(&b))
}

fn set_validity(params: &mut CertificateParams, days: u32) -> Result<()> {
    if days == 0 {
        bail!("--days must be at least 1");
    }
    let now = now_secs();
    // A day of slack for clocks that are behind.
    let (y, m, d) = ymd(now - 86_400);
    params.not_before = rcgen::date_time_ymd(y, m, d);
    let (y, m, d) = ymd(now + i64::from(days) * 86_400 + 86_400);
    params.not_after = rcgen::date_time_ymd(y, m, d);
    params.serial_number = Some(random_serial()?);
    Ok(())
}

/// Signs a leaf certificate: returns the certificate PEM, key PEM and DER.
fn sign_leaf(leaf: &Leaf, issuer: &Issuer<'_, KeyPair>) -> Result<(String, String, Vec<u8>)> {
    let mut names = Vec::new();
    if leaf.role == Role::Helper {
        // The fixed name corefarm clients verify, plus whatever the user wants.
        names.push(SERVER_NAME.to_owned());
        names.extend(leaf.sans.iter().filter(|s| *s != SERVER_NAME).cloned());
    } else if !leaf.sans.is_empty() {
        bail!("--san is only for helper certificates");
    }
    let mut params = CertificateParams::new(names)?;
    params.distinguished_name.push(DnType::CommonName, leaf.name.as_str());
    params.distinguished_name.push(DnType::OrganizationalUnitName, leaf.role.as_str());
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = leaf.role.purposes();
    set_validity(&mut params, leaf.days)?;
    let key = KeyPair::generate()?;
    let cert = params.signed_by(&key, issuer)?;
    Ok((cert.pem(), key.serialize_pem(), cert.der().to_vec()))
}

fn load_ca(dir: &Path) -> Result<(Issuer<'static, KeyPair>, String)> {
    let pem_path = dir.join("ca.pem");
    let key_path = dir.join("ca.key");
    let pem = fs::read_to_string(&pem_path).with_context(|| format!("read {}", pem_path.display()))?;
    let key = fs::read_to_string(&key_path)
        .with_context(|| format!("read {} (issuing needs the CA key)", key_path.display()))?;
    let key = KeyPair::from_pem(&key).with_context(|| format!("parse {}", key_path.display()))?;
    let issuer = Issuer::from_ca_cert_pem(&pem, key).with_context(|| format!("parse {}", pem_path.display()))?;
    Ok((issuer, pem))
}

/// Keeps a public copy of an issued certificate, for `list` and `revoke`.
fn record(ca_dir: &Path, pem: &str, info: &CertInfo) -> Result<()> {
    let dir = ca_dir.join(ISSUED_DIR);
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    write_file(&dir.join(format!("{}.pem", info.serial)), pem.as_bytes(), false)
}

fn refuse_existing(paths: &[PathBuf]) -> Result<()> {
    if let Some(p) = paths.iter().find(|p| p.exists()) {
        bail!("{} already exists; refusing to overwrite", p.display());
    }
    Ok(())
}

/// Writes `ca.pem` into an output directory unless the same file is there.
fn place_ca(out: &Path, ca_pem: &str, files: &mut Vec<PathBuf>) -> Result<()> {
    let path = out.join("ca.pem");
    match fs::read_to_string(&path) {
        Ok(existing) if existing == ca_pem => Ok(()),
        Ok(_) => bail!("{} belongs to another CA; refusing to overwrite", path.display()),
        Err(_) => {
            write_file(&path, ca_pem.as_bytes(), false)?;
            files.push(path);
            Ok(())
        }
    }
}

/// Issues a certificate from the CA in `ca_dir` into `out`, which then is a
/// TLS directory: `ca.pem`, `<role>.pem`, `<role>.key`.
pub fn issue(ca_dir: &Path, leaf: &Leaf, out: &Path) -> Result<Issued> {
    check_name(&leaf.name)?;
    let (issuer, ca_pem) = load_ca(ca_dir)?;
    let cert_path = out.join(format!("{}.pem", leaf.role.as_str()));
    let key_path = out.join(format!("{}.key", leaf.role.as_str()));
    refuse_existing(&[cert_path.clone(), key_path.clone()])?;
    let (pem, key, der) = sign_leaf(leaf, &issuer)?;
    let info = info(&der)?;
    fs::create_dir_all(out).with_context(|| format!("create {}", out.display()))?;
    let mut files = Vec::new();
    place_ca(out, &ca_pem, &mut files)?;
    write_file(&cert_path, pem.as_bytes(), false)?;
    write_file(&key_path, key.as_bytes(), true)?;
    files.extend([cert_path, key_path]);
    record(ca_dir, &pem, &info)?;
    Ok(Issued { files, info })
}

/// Creates a farm CA plus a first helper and initiator certificate in `dir`
/// (see the module docs). Existing files are never overwritten.
pub fn init(dir: &Path, sans: &[String], days: u32) -> Result<Vec<PathBuf>> {
    let names = ["ca.pem", "ca.key", "helper.pem", "helper.key", "initiator.pem", "initiator.key"];
    refuse_existing(&names.map(|n| dir.join(n)))?;
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;

    let mut ca_params = CertificateParams::new(Vec::<String>::new())?;
    ca_params.distinguished_name.push(DnType::CommonName, "corefarm CA");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    set_validity(&mut ca_params, CA_DAYS.max(days))?;
    let ca_key = KeyPair::generate()?;
    let ca_key_pem = ca_key.serialize_pem();
    let ca = CertifiedIssuer::self_signed(ca_params, ca_key)?;
    let ca_pem = ca.pem();
    write_file(&dir.join("ca.pem"), ca_pem.as_bytes(), false)?;
    write_file(&dir.join("ca.key"), ca_key_pem.as_bytes(), true)?;
    let mut written = vec![dir.join("ca.pem"), dir.join("ca.key")];
    for role in [Role::Helper, Role::Initiator] {
        let sans = if role == Role::Helper { sans.to_vec() } else { Vec::new() };
        let leaf = Leaf { role, name: role.as_str().to_owned(), days, sans };
        let issued = issue(dir, &leaf, dir)?;
        written.extend(issued.files);
    }
    Ok(written)
}

/// Fingerprints listed in a revocation list: one per line, `#` starts a comment.
pub fn parse_revoked(text: &str) -> Result<std::collections::HashSet<String>> {
    let mut set = std::collections::HashSet::new();
    for (n, line) in text.lines().enumerate() {
        let entry = line.split('#').next().unwrap_or_default().trim();
        if entry.is_empty() {
            continue;
        }
        let fp = normalize_fingerprint(entry);
        if fp.len() != 64 || !fp.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("line {}: expected a SHA-256 fingerprint (64 hex digits), got {entry:?}", n + 1);
        }
        set.insert(fp);
    }
    Ok(set)
}

fn read_revoked(ca_dir: &Path) -> Result<std::collections::HashSet<String>> {
    let path = ca_dir.join(REVOKED_FILE);
    match fs::read_to_string(&path) {
        Ok(text) => parse_revoked(&text).with_context(|| path.display().to_string()),
        Err(_) => Ok(Default::default()),
    }
}

/// Certificates the CA issued (and, for directories made by older versions
/// without `issued/`, the certificates lying in it), with revocation status.
pub fn list(ca_dir: &Path) -> Result<Vec<CertInfo>> {
    if !ca_dir.join("ca.pem").is_file() {
        bail!("{} is not a CA directory (no ca.pem)", ca_dir.display());
    }
    let revoked = read_revoked(ca_dir)?;
    let issued = ca_dir.join(ISSUED_DIR);
    let mut paths: Vec<PathBuf> = match fs::read_dir(&issued) {
        Ok(rd) => rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "pem")).collect(),
        Err(_) => ["helper.pem", "initiator.pem"].iter().map(|n| ca_dir.join(n)).filter(|p| p.is_file()).collect(),
    };
    paths.sort();
    let mut out = Vec::new();
    for p in paths {
        let mut i = info_file(&p)?;
        i.revoked = revoked.contains(&i.fingerprint);
        out.push(i);
    }
    out.sort_by(|a, b| (&a.name, a.not_after).cmp(&(&b.name, b.not_after)));
    Ok(out)
}

/// Whether `what` (a name or a fingerprint, at least 8 hex digits of it)
/// selects this certificate.
fn selects(what: &str, c: &CertInfo) -> bool {
    let fp = normalize_fingerprint(what);
    c.name == what || (fp.len() >= 8 && c.fingerprint.starts_with(&fp))
}

/// Revokes every certificate whose name is `what`, or the one whose
/// fingerprint starts with `what`, by appending it to `revoked.txt` in the
/// CA directory. Returns the newly revoked certificates.
pub fn revoke(ca_dir: &Path, what: &str) -> Result<Vec<CertInfo>> {
    let all = list(ca_dir)?;
    let matching: Vec<CertInfo> = all.into_iter().filter(|c| selects(what, c)).collect();
    if matching.is_empty() {
        bail!("no certificate named {what:?} or with that fingerprint (see `corefarm certs list`)");
    }
    let new: Vec<CertInfo> = matching.into_iter().filter(|c| !c.revoked).collect();
    let mut text = String::new();
    for c in &new {
        text.push_str(&format!(
            "{}  # {} {} serial {} revoked {}\n",
            c.fingerprint,
            c.role.as_str(),
            c.name,
            c.serial,
            date(now_secs())
        ));
    }
    let path = ca_dir.join(REVOKED_FILE);
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    std::io::Write::write_all(&mut f, text.as_bytes()).with_context(|| format!("write {}", path.display()))?;
    Ok(new.into_iter().map(|c| CertInfo { revoked: true, ..c }).collect())
}

/// Gives `file` the owner of `like`: root creates files that a service's user
/// must read and replace.
#[cfg(unix)]
pub fn give_to_owner_of(like: &Path, file: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, lchown};
    let (l, f) = (fs::metadata(like)?, fs::symlink_metadata(file)?);
    if l.uid() != f.uid() {
        lchown(file, Some(l.uid()), Some(l.gid())).with_context(|| format!("change owner of {}", file.display()))?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn give_to_owner_of(_: &Path, _: &Path) -> Result<()> {
    Ok(()) // files inherit the directory's access rights
}

/// Writes a new file; secrets get mode 0600 on Unix. Never overwrites.
pub fn write_file(path: &Path, data: &[u8], secret: bool) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mode = if secret { 0o600 } else { 0o644 };
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(path)
            .with_context(|| format!("create {}", path.display()))?;
        f.write_all(data).with_context(|| format!("write {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = secret;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, data))
            .with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("corefarm-pki-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn dates() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(951_782_400), "2000-02-29");
        assert_eq!(date(1_798_675_200), "2026-12-31");
        assert_eq!(date(-86_400), "1969-12-31");
    }

    #[test]
    fn names_and_fingerprints() {
        assert!(check_name("alice").is_ok());
        assert!(check_name("ci@build-01.example").is_ok());
        for bad in ["", "-x", ".hidden", "a/b", "a b", "issued", &"x".repeat(65)] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
        assert_eq!(normalize_fingerprint("sha256:AB:cd"), "abcd");
        let fp = "ab".repeat(32);
        let list = parse_revoked(&format!("# header\n{fp}  # alice\n\n")).unwrap();
        assert!(list.contains(&fp));
        assert!(parse_revoked("not-a-fingerprint\n").is_err());
    }

    #[test]
    fn init_issue_list_revoke() {
        let ca = tmpdir("ca");
        init(&ca, &["cache.example.com".into(), "10.0.0.7".into()], 30).unwrap();
        assert!(init(&ca, &[], 30).is_err(), "must not overwrite");
        let helper = info_file(&ca.join("helper.pem")).unwrap();
        assert_eq!((helper.name.as_str(), helper.role), ("helper", Role::Helper));
        assert_eq!(helper.sans, ["corefarm-helper", "cache.example.com", "10.0.0.7"]);
        assert!((29..=31).contains(&helper.days_left()), "{}", helper.days_left());

        let out = ca.join("alice");
        let leaf = Leaf { role: Role::Initiator, name: "alice".into(), days: 10, sans: Vec::new() };
        let issued = issue(&ca, &leaf, &out).unwrap();
        assert_eq!(issued.info.role, Role::Initiator);
        assert!(out.join("ca.pem").is_file() && out.join("initiator.key").is_file());
        assert!(issue(&ca, &leaf, &out).is_err(), "must not overwrite");
        let with_san = Leaf { sans: vec!["x".into()], ..leaf.clone() };
        assert!(issue(&ca, &with_san, &ca.join("bob")).is_err(), "SANs only for helpers");

        let names: Vec<String> = list(&ca).unwrap().into_iter().map(|c| c.name).collect();
        assert_eq!(names, ["alice", "helper", "initiator"]);
        let revoked = revoke(&ca, "alice").unwrap();
        assert_eq!(revoked.len(), 1);
        assert!(revoke(&ca, "alice").unwrap().is_empty(), "already revoked");
        assert!(revoke(&ca, "nobody").is_err());
        let by_fp = revoke(&ca, &helper.fingerprint[..12]).unwrap();
        assert_eq!(by_fp[0].name, "helper");
        let listed = list(&ca).unwrap();
        let rev: Vec<&str> = listed.iter().filter(|c| c.revoked).map(|c| c.name.as_str()).collect();
        assert_eq!(rev, ["alice", "helper"]);
        let _ = fs::remove_dir_all(&ca);
    }

    #[test]
    fn foreign_ca_pem_is_not_overwritten() {
        let (a, b) = (tmpdir("a"), tmpdir("b"));
        init(&a, &[], 5).unwrap();
        init(&b, &[], 5).unwrap();
        let leaf = Leaf { role: Role::Initiator, name: "carol".into(), days: 5, sans: Vec::new() };
        assert!(issue(&a, &leaf, &b.join("sub")).is_ok());
        // A directory holding b's ca.pem: issuing from a into it must fail.
        let dir = a.join("mixed");
        fs::create_dir_all(&dir).unwrap();
        fs::copy(b.join("ca.pem"), dir.join("ca.pem")).unwrap();
        assert!(issue(&a, &Leaf { name: "dave".into(), ..leaf }, &dir).is_err());
        let _ = fs::remove_dir_all(&a);
        let _ = fs::remove_dir_all(&b);
    }
}
