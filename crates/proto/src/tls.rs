//! Mutual TLS between `corefarmd` (client) and `corefarm-helper` (server).
//!
//! Trust model: one private certificate authority per farm. Every helper and
//! every initiator gets a certificate signed by it; both sides accept any peer
//! certificate signed by that CA and nothing else. Helper certificates carry
//! the DNS name [`SERVER_NAME`], which clients verify instead of the helper's
//! address, so helpers can be reached by any IP or host name.

use std::fs;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned};

/// Name every helper certificate is issued for and every client verifies.
pub const SERVER_NAME: &str = "corefarm-helper";

pub type ClientStream = StreamOwned<ClientConnection, TcpStream>;
pub type ServerStream = StreamOwned<ServerConnection, TcpStream>;

/// Paths of a CA certificate plus this side's certificate and key, all PEM.
#[derive(Clone, Debug)]
pub struct TlsFiles {
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl TlsFiles {
    /// `<dir>/ca.pem`, `<dir>/<name>.pem`, `<dir>/<name>.key` as written by [`generate`].
    pub fn in_dir(dir: &Path, name: &str) -> Self {
        TlsFiles { ca: dir.join("ca.pem"), cert: dir.join(format!("{name}.pem")), key: dir.join(format!("{name}.key")) }
    }
}

/// ring builds without cmake/NASM on every release target. rustls deprecates
/// it only because it lacks post-quantum key exchange; switching to aws-lc-rs
/// is a one-line change once the build toolchain allows it everywhere.
#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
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

pub fn server_config(files: &TlsFiles) -> Result<Arc<ServerConfig>> {
    let (roots, certs, key) = load(files)?;
    let verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider()).build().context("client verifier")?;
    let config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs, key)
        .context("server certificate")?;
    Ok(Arc::new(config))
}

pub fn client_config(files: &TlsFiles) -> Result<Arc<ClientConfig>> {
    let (roots, certs, key) = load(files)?;
    let config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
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

/// Server that authenticates itself only; clients prove who they are some
/// other way (the shared result cache uses bearer tokens), so developers
/// need no certificate of their own.
pub fn server_config_no_client_auth(cert: &Path, key: &Path) -> Result<Arc<ServerConfig>> {
    let certs = CertificateDer::pem_file_iter(cert)
        .with_context(|| format!("read {}", cert.display()))?
        .collect::<Result<Vec<_>, _>>()
        .context("parse certificate")?;
    let key = PrivateKeyDer::from_pem_file(key).with_context(|| format!("read {}", key.display()))?;
    let config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("server certificate")?;
    Ok(Arc::new(config))
}

/// Client of a [`server_config_no_client_auth`] server: verifies the server
/// against `ca`, presents no certificate.
pub fn client_config_no_client_auth(ca: &Path) -> Result<Arc<ClientConfig>> {
    let config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(load_roots(ca)?)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Client side of a TLS connection. The handshake completes before returning.
pub fn connect(config: &Arc<ClientConfig>, sock: TcpStream) -> Result<ClientStream> {
    let name = ServerName::try_from(SERVER_NAME).expect("valid server name");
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

/// Creates a farm CA plus certificates under `dir`:
/// `ca.pem`/`ca.key`, `helper.pem`/`helper.key` and `initiator.pem`/`initiator.key`.
/// Existing files are never overwritten.
pub fn generate(dir: &Path) -> Result<Vec<PathBuf>> {
    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
        KeyUsagePurpose,
    };

    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let names = ["ca.pem", "ca.key", "helper.pem", "helper.key", "initiator.pem", "initiator.key"];
    for n in names {
        if dir.join(n).exists() {
            bail!("{} already exists; refusing to overwrite", dir.join(n).display());
        }
    }

    let mut ca_params = CertificateParams::new(Vec::<String>::new())?;
    ca_params.distinguished_name.push(DnType::CommonName, "corefarm CA");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_key = KeyPair::generate()?;
    let ca_key_pem = ca_key.serialize_pem();
    let ca = CertifiedIssuer::self_signed(ca_params, ca_key)?;

    let leaf = |cn: &str, purposes: Vec<ExtendedKeyUsagePurpose>| -> Result<(String, String)> {
        let mut params = CertificateParams::new(vec![SERVER_NAME.to_string()])?;
        params.distinguished_name.push(DnType::CommonName, cn);
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = purposes;
        let key = KeyPair::generate()?;
        let cert = params.signed_by(&key, &ca)?;
        Ok((cert.pem(), key.serialize_pem()))
    };
    // Helpers serve initiators and are clients of the coordinator; the
    // coordinator uses the helper certificate as well.
    let (helper_pem, helper_key) =
        leaf("corefarm helper", vec![ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth])?;
    let (init_pem, init_key) = leaf("corefarm initiator", vec![ExtendedKeyUsagePurpose::ClientAuth])?;

    let mut written = Vec::new();
    for (name, content, secret) in [
        ("ca.pem", ca.pem(), false),
        ("ca.key", ca_key_pem, true),
        ("helper.pem", helper_pem, false),
        ("helper.key", helper_key, true),
        ("initiator.pem", init_pem, false),
        ("initiator.key", init_key, true),
    ] {
        let path = dir.join(name);
        write_private(&path, content.as_bytes(), secret)?;
        written.push(path);
    }
    Ok(written)
}

fn write_private(path: &Path, data: &[u8], secret: bool) -> Result<()> {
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
        f.write_all(data)?;
    }
    #[cfg(not(unix))]
    {
        let _ = secret;
        fs::write(path, data).with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
