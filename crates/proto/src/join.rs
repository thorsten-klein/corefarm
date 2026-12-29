//! Join codes: a new machine gets its certificate from the coordinator.
//!
//! An admin creates an *invite* in the web UI ("Add a machine") and gets its code:
//!
//! ```text
//! coord.example.com:7690/SECRET-PIN
//! ```
//!
//! - `SECRET` (128 random bits) proves the invitation. The coordinator only
//!   stores its hash, as the invite's file name.
//! - `PIN` (128 bits of the CA certificate's SHA-256) lets the new machine
//!   verify the coordinator before it has `ca.pem`. The secret is only sent
//!   after that check.
//!
//! The exchange uses the coordinator's normal port. The client asks for the
//! TLS server name [`JOIN_NAME`]; only those connections need no client
//! certificate, and they can do nothing but redeem a code. The CA key is never
//! needed by the coordinator: helpers get the farm's helper certificate, and
//! initiators the one in [`INITIATOR_DIR`], which the setup made.
//!
//! After the handshake:
//!
//! ```text
//! client -> coordinator   secret (16 bytes), role (1 byte)
//! coordinator -> client   ok (1 byte), length (4 bytes, LE), files (bincode) or an error text
//! client -> coordinator   1 byte: files are stored; a single-use invite is deleted
//!                         then optional: length (1 byte), name of the helper or initiator
//! ```

use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use serde::{Deserialize, Serialize};

use crate::pki::{self, Role};
use crate::tls::{ClientStream, SERVER_NAME, ServerStream, TlsFiles};

/// TLS server name that selects the join exchange.
pub const JOIN_NAME: &str = "corefarm-join";
/// Directory of the invites, next to the coordinator's state file.
pub const JOIN_DIR: &str = "join";
/// In the coordinator's TLS directory: the join bundle for machines that are
/// added in the web UI. The setup makes it.
pub const INITIATOR_DIR: &str = "initiator";
/// No answer is larger; certificates are about 1 KiB.
const MAX_ANSWER: usize = 1 << 20;
const TIMEOUT: Duration = Duration::from_secs(15);
/// Invites that can't be read are deleted after this time.
const UNREADABLE: Duration = Duration::from_secs(24 * 3600);

type Secret = [u8; 16];

fn request_kind(role: Role) -> u8 {
    match role {
        Role::Helper => HELPER,
        Role::Initiator => INITIATOR,
    }
}

const HELPER: u8 = 0;
const INITIATOR: u8 = 1;

/// File name and content.
pub type Files = Vec<(String, Vec<u8>)>;

/// The files a role gets, and whether each is secret.
fn role_files(role: Role) -> &'static [(&'static str, bool)] {
    match role {
        Role::Helper => &[("ca.pem", false), ("helper.pem", false), ("helper.key", true)],
        Role::Initiator => {
            &[("ca.pem", false), ("initiator.pem", false), ("initiator.key", true), ("config.toml", false)]
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Secret> {
    let mut out = [0u8; 16];
    if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

fn sha256(data: &[u8]) -> ring::digest::Digest {
    ring::digest::digest(&ring::digest::SHA256, data)
}

fn pin_of(ca_der: &[u8]) -> [u8; 16] {
    let mut pin = [0u8; 16];
    pin.copy_from_slice(&sha256(ca_der).as_ref()[..16]);
    pin
}

/// A join code. It is a secret: `Debug` doesn't show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Code {
    /// `HOST:PORT` of the coordinator.
    pub coordinator: String,
    secret: Secret,
    pin: [u8; 16],
}

impl Code {
    /// `None` if `s` doesn't look like a join code at all (a file name, an address).
    pub fn parse(s: &str) -> Option<Code> {
        let (coordinator, rest) = s.trim().rsplit_once('/')?;
        let (secret, pin) = rest.split_once('-')?;
        let (host, port) = coordinator.rsplit_once(':')?;
        if host.is_empty() || port.parse::<u16>().is_err() {
            return None;
        }
        Some(Code { coordinator: coordinator.to_owned(), secret: unhex(secret)?, pin: unhex(pin)? })
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}-{}", self.coordinator, hex(&self.secret), hex(&self.pin))
    }
}

impl fmt::Debug for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Code({}/...)", self.coordinator)
    }
}

// -- invites (the coordinator's machine) --------------------------------------

/// What an invite's file contains.
#[derive(Serialize, Deserialize)]
struct Invite {
    /// Shown in the coordinator's log.
    name: String,
    /// Unix time in seconds.
    expires: u64,
    /// For the initiator. Helpers get the coordinator's current files.
    files: Files,
}

/// A machine that got its certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Joined {
    /// Whose code it was, for the log.
    pub who: String,
    pub role: Role,
    /// Its name in the coordinator; `None` with an older version.
    pub name: Option<String>,
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn invite_path(dir: &Path, secret: &Secret) -> PathBuf {
    dir.join(format!("{}.invite", hex(sha256(secret).as_ref())))
}

/// Creates an invite in `dir` and returns its code. It is for one machine, as
/// helper and as initiator. `issued` is the directory with the certificate and
/// config for the initiator; `name` is for the log.
pub fn invite(dir: &Path, coordinator: &str, ca: &Path, name: &str, issued: &Path, valid: Duration) -> Result<Code> {
    use rustls::pki_types::pem::PemObject;
    let ca = CertificateDer::from_pem_file(ca).with_context(|| format!("read {}", ca.display()))?;
    let mut secret = [0u8; 16];
    SystemRandom::new().fill(&mut secret).map_err(|_| anyhow::anyhow!("no system random numbers"))?;
    let code = Code { coordinator: coordinator.to_owned(), secret, pin: pin_of(&ca) };
    if Code::parse(&code.to_string()).as_ref() != Some(&code) {
        bail!("{coordinator}: expected HOST:PORT");
    }
    let files = read_files(Role::Initiator, |f| issued.join(f))?;
    let invite = Invite { name: name.to_owned(), expires: now() + valid.as_secs(), files };
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    pki::write_file(&invite_path(dir, &secret), &bincode::serialize(&invite)?, true)?;
    Ok(code)
}

fn read_files(role: Role, path: impl Fn(&str) -> PathBuf) -> Result<Files> {
    role_files(role)
        .iter()
        .map(|(name, _)| {
            let path = path(name);
            Ok(((*name).to_owned(), fs::read(&path).with_context(|| format!("read {}", path.display()))?))
        })
        .collect()
}

// -- coordinator --------------------------------------------------------------

/// Deletes expired invites, and old ones of another version.
fn purge(dir: &Path) {
    let old =
        |p: &Path| p.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e > UNREADABLE));
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let expired = |p: &Path| load(p).map_or_else(|_| old(p), |i| i.expires <= now());
        if path.extension().is_some_and(|e| e == "invite" || e == "taken") && expired(&path) {
            let _ = fs::remove_file(&path);
        }
    }
}

fn load(path: &Path) -> Result<Invite> {
    Ok(bincode::deserialize(&fs::read(path)?)?)
}

fn helper_files(tls: &TlsFiles) -> Result<Files> {
    read_files(Role::Helper, |f| match f {
        "ca.pem" => tls.ca.clone(),
        "helper.pem" => tls.cert.clone(),
        _ => tls.key.clone(),
    })
}

fn refuse<T>(conn: &mut ServerStream, why: &str) -> Result<T> {
    answer(conn, false, why.as_bytes())?;
    bail!("join refused: {why}")
}

/// Reads the name that a machine may send after its confirmation.
fn read_name(conn: &mut ServerStream) -> Option<String> {
    let mut len = [0u8; 1];
    conn.read_exact(&mut len).ok()?;
    let mut name = vec![0u8; usize::from(len[0])];
    conn.read_exact(&mut name).ok()?;
    String::from_utf8(name).ok().filter(|n| !n.is_empty() && !n.chars().any(char::is_control))
}

/// Answers one join connection. Returns whom it let in.
pub fn serve(conn: &mut ServerStream, dir: &Path, tls: &TlsFiles) -> Result<Joined> {
    let mut request = [0u8; 17];
    conn.read_exact(&mut request).context("read join request")?;
    let mut secret = [0u8; 16];
    secret.copy_from_slice(&request[..16]);
    let role = match request[16] {
        HELPER => Role::Helper,
        INITIATOR => Role::Initiator,
        other => bail!("unknown join request {other}"),
    };

    purge(dir);
    let path = invite_path(dir, &secret);
    let Ok(invite) = load(&path) else {
        return refuse(conn, "this join code is unknown, used or expired; ask for a new one");
    };
    if role == Role::Helper {
        answer(conn, true, &bincode::serialize(&helper_files(tls)?)?)?;
        let name = conn.read_exact(&mut [0u8; 1]).ok().and_then(|()| read_name(conn));
        return Ok(Joined { who: format!("a new helper (code of {})", invite.name), role, name });
    }
    // Single use: only one connection can win the rename. If the files don't
    // arrive, the code stays valid.
    let taken = path.with_extension("taken");
    if fs::rename(&path, &taken).is_err() {
        return refuse(conn, "this join code is being used right now");
    }
    let delivered = answer(conn, true, &bincode::serialize(&invite.files)?)
        .and_then(|()| conn.read_exact(&mut [0u8; 1]).context("no confirmation"))
        .with_context(|| format!("join of {}", invite.name));
    if let Err(e) = delivered {
        let _ = fs::rename(&taken, &path);
        return Err(e);
    }
    fs::remove_file(&taken).with_context(|| format!("delete {}", taken.display()))?;
    Ok(Joined { who: invite.name, role, name: read_name(conn) })
}

fn answer<S: Write>(conn: &mut S, ok: bool, body: &[u8]) -> Result<()> {
    let mut out = vec![u8::from(ok)];
    out.extend_from_slice(&u32::try_from(body.len())?.to_le_bytes());
    out.extend_from_slice(body);
    conn.write_all(&out)?;
    conn.flush().context("send join answer")
}

// -- new machine --------------------------------------------------------------

/// Accepts a server whose chain contains the CA with the pinned fingerprint
/// and a valid helper certificate issued by it.
#[derive(Debug)]
struct PinnedCa {
    pin: [u8; 16],
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for PinnedCa {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let unknown = || rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer);
        let ca = intermediates.iter().find(|c| pin_of(c) == self.pin).ok_or_else(unknown)?;
        let mut roots = RootCertStore::empty();
        roots.add(ca.clone().into_owned())?;
        let name = ServerName::try_from(SERVER_NAME).expect("valid server name");
        WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&self.provider))
            .build()
            .map_err(|_| unknown())?
            .verify_server_cert(end_entity, &[], &name, ocsp, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

fn dial(addr: &str) -> Result<TcpStream> {
    let mut last = None;
    for a in addr.to_socket_addrs().with_context(|| format!("resolve {addr}"))? {
        match TcpStream::connect_timeout(&a, TIMEOUT) {
            Ok(s) => {
                s.set_read_timeout(Some(TIMEOUT))?;
                s.set_write_timeout(Some(TIMEOUT))?;
                return Ok(s);
            }
            Err(e) => last = Some(e),
        }
    }
    bail!("connect to {addr}: {}", last.map_or_else(|| "no address".to_owned(), |e| e.to_string()))
}

/// Connects for a join; `pin`: the CA's fingerprint.
fn connect(addr: &str, pin: [u8; 16]) -> Result<ClientStream> {
    let provider = crate::tls::provider();
    let config = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCa { pin, provider }))
        .with_no_client_auth();
    crate::tls::connect_as(&Arc::new(config), dial(addr)?, JOIN_NAME)
}

fn read_answer(conn: &mut ClientStream) -> Result<Vec<u8>> {
    let mut head = [0u8; 5];
    conn.read_exact(&mut head).context("the coordinator did not answer (is it new enough?)")?;
    let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > MAX_ANSWER {
        bail!("answer too large");
    }
    let mut body = vec![0u8; len];
    conn.read_exact(&mut body)?;
    if head[0] != 1 {
        bail!("{}", String::from_utf8_lossy(&body));
    }
    Ok(body)
}

fn store(files: &Files, role: Role, out: &Path) -> Result<Vec<PathBuf>> {
    fs::create_dir_all(out).with_context(|| format!("create {}", out.display()))?;
    let mut written = Vec::new();
    // Only known names: the answer can't choose where files go.
    for (name, secret) in role_files(role) {
        let (_, data) = files.iter().find(|(n, _)| n == name).with_context(|| format!("the answer has no {name}"))?;
        let path = out.join(name);
        pki::write_file(&path, data, *secret)?;
        written.push(path);
    }
    Ok(written)
}

/// Redeems `code` and writes the files it gives into `out` (`ca.pem`, the
/// certificate, its key and, for initiators, `config.toml`).
pub fn redeem(code: &Code, role: Role, out: &Path) -> Result<Vec<PathBuf>> {
    let mut conn = connect(&code.coordinator, code.pin)
        .with_context(|| format!("{} is not the coordinator this join code is for", code.coordinator))?;
    let mut request = code.secret.to_vec();
    request.push(request_kind(role));
    conn.write_all(&request)?;
    conn.flush()?;
    let files: Files = bincode::deserialize(&read_answer(&mut conn)?).context("read the coordinator's answer")?;
    let written = store(&files, role, out)?;
    let name = match role {
        Role::Helper => crate::names::machine_name(),
        Role::Initiator => crate::names::initiator_name(),
    };
    let mut confirmation = vec![1];
    if let Ok(len) = u8::try_from(name.len()) {
        confirmation.push(len);
        confirmation.extend_from_slice(name.as_bytes());
    }
    conn.write_all(&confirmation)?;
    conn.flush()?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pki::Leaf;
    use crate::tls::{Accepted, accept_or_join, client_config, connect_as, join_config, server_config};
    use std::net::TcpListener;

    const HOUR: Duration = Duration::from_secs(3600);

    struct Farm {
        dir: PathBuf,
        addr: String,
        joined: std::sync::mpsc::Receiver<Joined>,
    }

    impl Farm {
        fn new(tag: &str) -> Farm {
            let dir = std::env::temp_dir().join(format!("corefarm-join-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            pki::init(&dir.join("ca"), &[], 30).unwrap();
            let files = TlsFiles::in_dir(&dir.join("ca"), "helper");
            let (main, join) = (server_config(&files).unwrap(), join_config(&files).unwrap());
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let invites = dir.join(JOIN_DIR);
            let (send, joined) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                for s in listener.incoming().flatten() {
                    match accept_or_join(&main, &join, s) {
                        Ok(Accepted::Join(mut c)) => {
                            if let Ok(j) = serve(&mut c, &invites, &files) {
                                let _ = send.send(j);
                            }
                        }
                        Ok(Accepted::Peer(mut c)) => drop(c.write_all(b"peer").and_then(|()| c.flush())),
                        Err(_) => {}
                    }
                }
            });
            Farm { dir, addr, joined }
        }

        fn invite(&self, name: &str, valid: Duration) -> Code {
            let out = self.dir.join(name);
            if !out.exists() {
                let leaf = Leaf { role: Role::Initiator, name: name.into(), days: 5, sans: vec![] };
                pki::issue(&self.dir.join("ca"), &leaf, &out).unwrap();
                fs::write(out.join("config.toml"), "[daemon]\n").unwrap();
            }
            invite(&self.dir.join(JOIN_DIR), &self.addr, &self.dir.join("ca/ca.pem"), name, &out, valid).unwrap()
        }

        fn redeem(&self, code: &Code, role: Role, out: &str) -> Result<Vec<PathBuf>> {
            redeem(code, role, &self.dir.join(out))
        }
    }

    impl Drop for Farm {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn codes_parse_back() {
        let text = format!("coord:7690/{}-{}", "0f".repeat(16), "a1".repeat(16));
        assert_eq!(Code::parse(&text).unwrap().to_string(), text);
        assert_eq!(Code::parse(&format!(" {text}\n")).unwrap().coordinator, "coord:7690");
        assert!(!format!("{:?}", Code::parse(&text).unwrap()).contains("0f0f"));
        for bad in ["coord:7690", "bundles/alice.tar", "/tmp/a-b", &text[..text.len() - 1], &text.replace(":7690", "")]
        {
            assert!(Code::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn codes_expire() {
        let farm = Farm::new("expire");
        let code = farm.invite("alice", Duration::ZERO);
        let e = farm.redeem(&code, Role::Helper, "h").unwrap_err();
        assert!(format!("{e:#}").contains("expired"), "{e:#}");
        assert!(!farm.dir.join("h").exists());
    }

    #[test]
    fn a_code_is_for_both_roles_of_one_machine() {
        let farm = Farm::new("both");
        let code = farm.invite("alice", HOUR);
        farm.redeem(&code, Role::Helper, "h").unwrap();
        farm.redeem(&code, Role::Initiator, "i").unwrap();
        // The coordinator learns their names.
        let next = || farm.joined.recv_timeout(Duration::from_secs(5)).unwrap();
        let (helper, initiator) = (next(), next());
        assert_eq!(helper.name, Some(crate::names::machine_name()));
        assert_eq!(helper.role, Role::Helper);
        assert_eq!(initiator.name, Some(crate::names::initiator_name()));
        assert_eq!((initiator.role, initiator.who.as_str()), (Role::Initiator, "alice"));
        assert_eq!(pki::info_file(&farm.dir.join("i/initiator.pem")).unwrap().name, "alice");
        // The files of the helper work for a normal connection.
        server_config(&TlsFiles::in_dir(&farm.dir.join("h"), "helper")).unwrap();
        for role in [Role::Helper, Role::Initiator] {
            assert!(farm.redeem(&code, role, "again").is_err(), "used up");
        }
        assert_eq!(fs::read_dir(farm.dir.join(JOIN_DIR)).unwrap().count(), 0);
    }

    #[test]
    fn refuses_a_coordinator_of_another_farm() {
        let (good, evil) = (Farm::new("good"), Farm::new("evil"));
        let mut code = good.invite("alice", HOUR);
        code.coordinator.clone_from(&evil.addr);
        let e = good.redeem(&code, Role::Helper, "x").unwrap_err();
        assert!(format!("{e:#}").contains("not the coordinator"), "{e:#}");
    }

    #[test]
    fn other_connections_still_need_a_certificate() {
        let farm = Farm::new("mtls");
        let ca = farm.dir.join("ca");
        let none = crate::tls::client_config_no_client_auth(&ca.join("ca.pem")).unwrap();
        let read = |config: &Arc<ClientConfig>| -> Result<[u8; 4]> {
            let mut s = connect_as(config, TcpStream::connect(&farm.addr)?, SERVER_NAME)?;
            let mut b = [0u8; 4];
            s.read_exact(&mut b)?;
            Ok(b)
        };
        assert!(read(&none).is_err());
        assert_eq!(&read(&client_config(&TlsFiles::in_dir(&ca, "initiator")).unwrap()).unwrap(), b"peer");
    }
}
