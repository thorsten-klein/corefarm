//! Enforcing the revocation list (`revoked.txt`) during the TLS handshake.
//!
//! The list holds SHA-256 fingerprints of certificates that must no longer
//! be accepted (`corefarm certs revoke`). It is read again whenever the file
//! changes, so dropping a new list next to the certificates takes effect
//! for the next connection, without a restart. A missing file is an empty
//! list. If a changed file can't be parsed, the last good list stays in
//! force: revocations are never lost because of a typo.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use anyhow::{Context, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, Error, SignatureScheme};

use crate::pki;

/// What was last read from the file.
#[derive(Default)]
struct Loaded {
    /// Modification time and size of the file then; `None`: no file.
    stamp: Option<(SystemTime, u64)>,
    revoked: HashSet<String>,
}

/// A revocation list file, re-read when it changes.
pub struct RevocationList {
    path: PathBuf,
    loaded: Mutex<Loaded>,
}

impl std::fmt::Debug for RevocationList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RevocationList").field("path", &self.path).finish()
    }
}

fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

impl RevocationList {
    /// Loads `path` now, failing on an unreadable or malformed file, so a
    /// broken list stops a server from starting instead of being ignored.
    pub fn open(path: &Path) -> Result<Arc<RevocationList>> {
        let list = RevocationList { path: path.to_owned(), loaded: Mutex::new(Loaded::default()) };
        if let Some(s) = stamp(path) {
            let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
            let revoked = pki::parse_revoked(&text).with_context(|| path.display().to_string())?;
            *list.loaded.lock().unwrap() = Loaded { stamp: Some(s), revoked };
        }
        Ok(Arc::new(list))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Number of revoked certificates currently in force.
    pub fn len(&self) -> usize {
        self.refresh();
        self.loaded.lock().unwrap().revoked.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Re-reads the file if it changed since the last look.
    fn refresh(&self) {
        let now = stamp(&self.path);
        let mut l = self.loaded.lock().unwrap();
        if now == l.stamp {
            return;
        }
        if now.is_none() {
            // Removed: nothing is revoked any more. That is what the
            // operator asked for by deleting it.
            *l = Loaded::default();
            return;
        }
        let parsed =
            std::fs::read_to_string(&self.path).map_err(anyhow::Error::from).and_then(|t| pki::parse_revoked(&t));
        match parsed {
            Ok(revoked) => *l = Loaded { stamp: now, revoked },
            Err(e) => {
                eprintln!("corefarm: {}: {e:#}; keeping the previous revocation list", self.path.display());
                l.stamp = now;
            }
        }
    }

    /// Whether a certificate (DER) is revoked.
    pub fn is_revoked(&self, der: &[u8]) -> bool {
        self.refresh();
        let l = self.loaded.lock().unwrap();
        !l.revoked.is_empty() && l.revoked.contains(&pki::fingerprint(der))
    }

    fn check(&self, cert: &CertificateDer<'_>) -> Result<(), Error> {
        if self.is_revoked(cert.as_ref()) {
            return Err(Error::InvalidCertificate(CertificateError::Revoked));
        }
        Ok(())
    }
}

/// Client certificate verifier that refuses revoked certificates before
/// doing the usual chain validation.
#[derive(Debug)]
pub struct RevokingClientVerifier {
    pub inner: Arc<dyn ClientCertVerifier>,
    pub list: Arc<RevocationList>,
}

impl ClientCertVerifier for RevokingClientVerifier {
    fn offer_client_auth(&self) -> bool {
        self.inner.offer_client_auth()
    }

    fn client_auth_mandatory(&self) -> bool {
        self.inner.client_auth_mandatory()
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.list.check(end_entity)?;
        self.inner.verify_client_cert(end_entity, intermediates, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// Server certificate verifier for clients: refuses revoked helper
/// certificates, then validates as usual.
#[derive(Debug)]
pub struct RevokingServerVerifier {
    pub inner: Arc<dyn ServerCertVerifier>,
    pub list: Arc<RevocationList>,
}

impl ServerCertVerifier for RevokingServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.list.check(end_entity)?;
        self.inner.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reloads_when_the_file_changes() {
        let dir = std::env::temp_dir().join(format!("corefarm-revocation-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("revoked.txt");
        let list = RevocationList::open(&path).unwrap();
        let cert = b"some certificate";
        assert!(!list.is_revoked(cert), "missing file: nothing revoked");

        std::fs::write(&path, format!("{}  # test\n", pki::fingerprint(cert))).unwrap();
        assert!(list.is_revoked(cert));
        assert_eq!(list.len(), 1);

        // A broken edit keeps the previous list.
        std::fs::write(&path, "garbage that is longer than before\n").unwrap();
        assert!(list.is_revoked(cert));
        assert!(RevocationList::open(&path).is_err(), "servers refuse to start with a broken list");

        std::fs::remove_file(&path).unwrap();
        assert!(!list.is_revoked(cert));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
