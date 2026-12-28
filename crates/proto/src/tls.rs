//! Mutual TLS between `corefarmd` (client) and `corefarm-helper` (server).
//!
//! Trust model: one private certificate authority per farm. Every helper and
//! every initiator gets a certificate signed by it; both sides accept any peer
//! certificate signed by that CA and nothing else. Helper certificates carry
//! the DNS name [`SERVER_NAME`], which clients verify instead of the helper's
//! address, so helpers can be reached by any IP or host name.

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rustls::client::WebPkiServerVerifier;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned};

use crate::revocation::{RevocationList, RevokingClientVerifier, RevokingServerVerifier};

/// Name every helper certificate is issued for and every client verifies.
pub const SERVER_NAME: &str = "corefarm-helper";

pub type ClientStream = StreamOwned<ClientConnection, TcpStream>;
pub type ServerStream = StreamOwned<ServerConnection, TcpStream>;

/// Paths of a CA certificate plus this side's certificate and key, all PEM,
/// and the revocation list to enforce.
#[derive(Clone, Debug)]
pub struct TlsFiles {
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
    /// Fingerprints of peer certificates to refuse (see [`crate::revocation`]).
    /// The file may be missing (nothing revoked) or appear later.
    pub revoked: Option<PathBuf>,
}

impl TlsFiles {
    /// `<dir>/ca.pem`, `<dir>/<name>.pem`, `<dir>/<name>.key` as written by
    /// [`generate`], and `<dir>/revoked.txt`.
    pub fn in_dir(dir: &Path, name: &str) -> Self {
        TlsFiles {
            ca: dir.join("ca.pem"),
            cert: dir.join(format!("{name}.pem")),
            key: dir.join(format!("{name}.key")),
            revoked: Some(dir.join(crate::pki::REVOKED_FILE)),
        }
    }

    /// Uses `path` as the revocation list instead of the one in the directory.
    pub fn with_revoked(mut self, path: Option<PathBuf>) -> Self {
        if path.is_some() {
            self.revoked = path;
        }
        self
    }

    fn revocation_list(&self) -> Result<Option<Arc<RevocationList>>> {
        self.revoked.as_deref().map(RevocationList::open).transpose()
    }
}

/// ring builds without cmake/NASM on every release target. rustls deprecates
/// it only because it lacks post-quantum key exchange; switching to aws-lc-rs
/// is a one-line change once the build toolchain allows it everywhere.
#[allow(deprecated)]
pub(crate) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn load(files: &TlsFiles) -> Result<(RootCertStore, Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let roots = load_roots(&files.ca)?;
    let certs = CertificateDer::pem_file_iter(&files.cert)
        .with_context(|| format!("read {}", files.cert.display()))?
        .collect::<Result<Vec<_>, _>>()
        .context("parse certificate")?;
    let key = PrivateKeyDer::from_pem_file(&files.key).with_context(|| format!("read {}", files.key.display()))?;
    Ok((roots, certs, key))
}

/// Server requiring a client certificate signed by the CA and not revoked.
pub fn server_config(files: &TlsFiles) -> Result<Arc<ServerConfig>> {
    server_config_with(files, true)
}

/// Server accepting clients with or without a certificate. A certificate a
/// client does present must be valid and not revoked; the application
/// decides what clients without one may do (the cache server: tokens).
pub fn server_config_optional_client_auth(files: &TlsFiles) -> Result<Arc<ServerConfig>> {
    server_config_with(files, false)
}

fn server_config_with(files: &TlsFiles, mandatory: bool) -> Result<Arc<ServerConfig>> {
    let (roots, certs, key) = load(files)?;
    let builder = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider());
    let builder = if mandatory { builder } else { builder.allow_unauthenticated() };
    let mut verifier: Arc<dyn rustls::server::danger::ClientCertVerifier> =
        builder.build().context("client verifier")?;
    if let Some(list) = files.revocation_list()? {
        verifier = Arc::new(RevokingClientVerifier { inner: verifier, list });
    }
    let mut config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs, key)
        .context("server certificate")?;
    // A resumed session skips certificate verification, so a revoked
    // client could keep connecting on an old session. Every connection does
    // a full handshake instead; it costs about a millisecond.
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    Ok(Arc::new(config))
}

/// Server for the join exchange only (see [`crate::join`]): no client
/// certificate, and the CA certificate in the chain, for clients that only
/// know its fingerprint.
pub fn join_config(files: &TlsFiles) -> Result<Arc<ServerConfig>> {
    let (_, mut certs, key) = load(files)?;
    for ca in CertificateDer::pem_file_iter(&files.ca).with_context(|| format!("read {}", files.ca.display()))? {
        certs.push(ca.context("parse CA certificate")?);
    }
    let mut config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("server certificate")?;
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    Ok(Arc::new(config))
}

/// Client presenting its certificate; refuses helpers whose certificate is
/// revoked.
pub fn client_config(files: &TlsFiles) -> Result<Arc<ClientConfig>> {
    let (roots, certs, key) = load(files)?;
    let mut verifier: Arc<dyn rustls::client::danger::ServerCertVerifier> =
        WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider()).build().context("server verifier")?;
    if let Some(list) = files.revocation_list()? {
        verifier = Arc::new(RevokingServerVerifier { inner: verifier, list });
    }
    let config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(certs, key)
        .context("client certificate")?;
    Ok(Arc::new(config))
}

fn load_roots(ca: &Path) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(ca).with_context(|| format!("read {}", ca.display()))? {
        roots.add(cert.context("parse CA certificate")?).context("add CA certificate")?;
    }
    if roots.is_empty() {
        bail!("no certificate in {}", ca.display());
    }
    Ok(roots)
}

/// Client that verifies the server against `ca` and presents no
/// certificate (the shared cache with bearer tokens).
pub fn client_config_no_client_auth(ca: &Path) -> Result<Arc<ClientConfig>> {
    let config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(load_roots(ca)?)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Client side of a TLS connection. The handshake completes before returning.
pub fn connect(config: &Arc<ClientConfig>, sock: TcpStream) -> Result<ClientStream> {
    connect_as(config, sock, SERVER_NAME)
}

/// Like [`connect`], asking for another server name.
pub fn connect_as(config: &Arc<ClientConfig>, sock: TcpStream, name: &'static str) -> Result<ClientStream> {
    let name = ServerName::try_from(name).context("server name")?;
    let conn = ClientConnection::new(Arc::clone(config), name).context("TLS client")?;
    let mut stream = StreamOwned::new(conn, sock);
    while stream.conn.is_handshaking() {
        stream.conn.complete_io(&mut stream.sock).context("TLS handshake")?;
    }
    Ok(stream)
}

/// Server side of a TLS connection. The handshake completes before returning.
pub fn accept(config: &Arc<ServerConfig>, sock: TcpStream) -> Result<ServerStream> {
    let conn = ServerConnection::new(Arc::clone(config)).context("TLS server")?;
    let mut stream = StreamOwned::new(conn, sock);
    while stream.conn.is_handshaking() {
        stream.conn.complete_io(&mut stream.sock).context("TLS handshake")?;
    }
    Ok(stream)
}

/// A connection from [`accept_or_join`].
pub enum Accepted {
    /// A peer with a certificate, verified by the main configuration.
    Peer(ServerStream),
    /// Somebody without one, who may only redeem a join code.
    Join(ServerStream),
}

/// Server side of a connection that is either normal, with `main`, or asks for
/// the server name [`crate::join::JOIN_NAME`] and gets `join`.
pub fn accept_or_join(main: &Arc<ServerConfig>, join: &Arc<ServerConfig>, mut sock: TcpStream) -> Result<Accepted> {
    let mut acceptor = rustls::server::Acceptor::default();
    let accepted = loop {
        if acceptor.read_tls(&mut sock).context("TLS handshake")? == 0 {
            bail!("TLS handshake: connection closed");
        }
        match acceptor.accept() {
            Ok(Some(accepted)) => break accepted,
            Ok(None) => {}
            Err((e, mut alert)) => {
                let _ = alert.write_all(&mut sock);
                return Err(e).context("TLS handshake");
            }
        }
    };
    let joining = accepted.client_hello().server_name() == Some(crate::join::JOIN_NAME);
    let config = if joining { join } else { main };
    let conn = match accepted.into_connection(Arc::clone(config)) {
        Ok(conn) => conn,
        Err((e, mut alert)) => {
            let _ = alert.write_all(&mut sock);
            return Err(e).context("TLS handshake");
        }
    };
    let mut stream = StreamOwned::new(conn, sock);
    while stream.conn.is_handshaking() {
        stream.conn.complete_io(&mut stream.sock).context("TLS handshake")?;
    }
    Ok(if joining { Accepted::Join(stream) } else { Accepted::Peer(stream) })
}

/// Creates a farm CA plus certificates under `dir`:
/// `ca.pem`/`ca.key`, `helper.pem`/`helper.key` and `initiator.pem`/`initiator.key`
/// (see [`crate::pki::init`]). Existing files are never overwritten.
pub fn generate(dir: &Path) -> Result<Vec<PathBuf>> {
    crate::pki::init(dir, &[], crate::pki::DEFAULT_DAYS)
}

/// Who the peer of a server connection is, from its certificate:
/// `alice (initiator)`. `None` without a client certificate.
pub fn peer_label(conn: &ServerConnection) -> Option<String> {
    let cert = conn.peer_certificates()?.first()?;
    crate::pki::info(cert.as_ref()).ok().map(|i| i.label())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("corefarm-tls-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn mutual_tls_roundtrip_and_rejects_foreign_ca() {
        let good = tmpdir("good");
        let evil = tmpdir("evil");
        generate(&good).unwrap();
        generate(&evil).unwrap();
        assert!(generate(&good).is_err(), "must not overwrite");

        let server = server_config(&TlsFiles::in_dir(&good, "helper")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let mut results = Vec::new();
            for _ in 0..2 {
                let (sock, _) = listener.accept().unwrap();
                results.push(accept(&server, sock).and_then(|mut s| {
                    let mut buf = [0u8; 4];
                    s.read_exact(&mut buf)?;
                    s.write_all(&buf)?;
                    s.flush()?;
                    Ok(buf)
                }));
            }
            results
        });

        // Trusted initiator: works.
        let client = client_config(&TlsFiles::in_dir(&good, "initiator")).unwrap();
        let mut s = connect(&client, TcpStream::connect(addr).unwrap()).unwrap();
        s.write_all(b"ping").unwrap();
        s.flush().unwrap();
        let mut buf = [0u8; 4];
        s.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");
        drop(s);

        // Initiator from another CA: rejected (by both sides).
        let foreign = client_config(&TlsFiles::in_dir(&evil, "initiator")).unwrap();
        let r = connect(&foreign, TcpStream::connect(addr).unwrap()).and_then(|mut s| {
            s.write_all(b"evil")?;
            s.flush()?;
            let mut b = [0u8; 4];
            s.read_exact(&mut b)?;
            Ok(())
        });
        assert!(r.is_err());

        let results = srv.join().unwrap();
        assert!(results[0].is_ok());
        assert!(results[1].is_err());
        let _ = fs::remove_dir_all(&good);
        let _ = fs::remove_dir_all(&evil);
    }

    /// One handshake plus a 4-byte echo against `server`.
    fn echo(server: &Arc<ServerConfig>, client: &Arc<ClientConfig>) -> (Result<()>, Result<Option<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = Arc::clone(server);
        let srv = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            accept(&server, sock).and_then(|mut s| {
                let mut buf = [0u8; 4];
                s.read_exact(&mut buf)?;
                s.write_all(&buf)?;
                s.flush()?;
                Ok(peer_label(&s.conn))
            })
        });
        let c = connect(client, TcpStream::connect(addr).unwrap()).and_then(|mut s| {
            s.write_all(b"ping")?;
            s.flush()?;
            let mut b = [0u8; 4];
            s.read_exact(&mut b)?;
            Ok(())
        });
        (c, srv.join().unwrap())
    }

    #[test]
    fn issued_initiators_and_revocation() {
        use crate::pki::{self, Leaf, Role};
        let ca = tmpdir("issue");
        generate(&ca).unwrap();
        let leaf = Leaf { role: Role::Initiator, name: "alice".into(), days: 5, sans: Vec::new() };
        pki::issue(&ca, &leaf, &ca.join("alice")).unwrap();
        let server = server_config(&TlsFiles::in_dir(&ca, "helper")).unwrap();
        let alice = client_config(&TlsFiles::in_dir(&ca.join("alice"), "initiator")).unwrap();

        let (c, s) = echo(&server, &alice);
        c.unwrap();
        assert_eq!(s.unwrap().as_deref(), Some("alice (initiator)"));

        // Revoked in the CA directory, which is the helper's TLS directory
        // here: the running server picks the list up.
        pki::revoke(&ca, "alice").unwrap();
        let (c, s) = echo(&server, &alice);
        assert!(c.is_err() && s.is_err(), "revoked certificate must be refused: {c:?} {s:?}");
        let first = client_config(&TlsFiles::in_dir(&ca, "initiator")).unwrap();
        assert!(echo(&server, &first).0.is_ok(), "other certificates keep working");

        // Clients refuse a revoked helper.
        pki::revoke(&ca, "helper").unwrap();
        let fresh = client_config(&TlsFiles::in_dir(&ca, "initiator")).unwrap();
        let unchecked = server_config(&TlsFiles::in_dir(&ca, "helper").with_revoked(Some(ca.join("none")))).unwrap();
        assert!(echo(&unchecked, &fresh).0.is_err());
        let _ = fs::remove_dir_all(&ca);
    }
}
