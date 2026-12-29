//! This install's long-lived key, and the TLS 1.3 settings built from it. Both
//! sides present a certificate; a device *is* the SHA-256 of that certificate.

// ring is the provider on purpose: it is small and already vetted. rustls marks it
// deprecated only because it has no post-quantum key exchange.
#![allow(deprecated)]

use std::{fs, io, path::Path, sync::Arc};

use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    client::Resumption,
    crypto::{ring::default_provider, verify_tls13_signature, CryptoProvider, WebPkiSupportedAlgorithms},
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    server::danger::{ClientCertVerified, ClientCertVerifier},
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, Error, ServerConfig, SignatureScheme,
};

const ALPN: &[u8] = b"beside/1";

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn fingerprint(cert: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, cert).as_ref())
}

pub struct Identity {
    cert: CertificateDer<'static>,
    key: Vec<u8>,
    pub id: String,
}

impl Identity {
    pub fn load_or_create(dir: &Path) -> io::Result<Identity> {
        let path = dir.join("identity.json");
        if let Ok(text) = fs::read(&path) {
            // A damaged identity is an error, not a reason to silently become someone else.
            let (cert, key): (Vec<u8>, Vec<u8>) = serde_json::from_slice(&text)?;
            return Ok(Identity::from_parts(cert, key));
        }
        let identity = Identity::generate()?;
        fs::create_dir_all(dir)?;
        fs::write(&path, serde_json::to_vec(&(identity.cert.as_ref(), &identity.key))?)?;
        Ok(identity)
    }

    pub fn generate() -> io::Result<Identity> {
        let made = rcgen::generate_simple_self_signed(vec!["beside.invalid".into()]).map_err(io::Error::other)?;
        Ok(Identity::from_parts(made.cert.der().to_vec(), made.signing_key.serialize_der()))
    }

    fn from_parts(cert: Vec<u8>, key: Vec<u8>) -> Identity {
        Identity { id: fingerprint(&cert), cert: cert.into(), key }
    }

    fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivatePkcs8KeyDer::from(self.key.clone()).into()
    }

    /// Accepts any device that proves it holds its key. Whether that device is
    /// *allowed* to do anything is decided after the handshake, from its fingerprint.
    pub fn server_config(&self) -> io::Result<Arc<ServerConfig>> {
        let provider = Arc::new(default_provider());
        let mut config = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(io::Error::other)?
            .with_client_cert_verifier(Pin::new(&provider, None))
            .with_single_cert(vec![self.cert.clone()], self.private_key())
            .map_err(io::Error::other)?;
        config.alpn_protocols = vec![ALPN.to_vec()];
        config.send_tls13_tickets = 0;
        Ok(Arc::new(config))
    }

    /// Only completes a handshake with the device whose fingerprint is `expect`.
    pub fn client_config(&self, expect: &str) -> io::Result<Arc<ClientConfig>> {
        let provider = Arc::new(default_provider());
        let mut config = ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(io::Error::other)?
            .dangerous()
            .with_custom_certificate_verifier(Pin::new(&provider, Some(expect.to_string())))
            .with_client_auth_cert(vec![self.cert.clone()], self.private_key())
            .map_err(io::Error::other)?;
        config.alpn_protocols = vec![ALPN.to_vec()];
        config.resumption = Resumption::disabled();
        Ok(Arc::new(config))
    }
}

/// Pinned-key verification: no certificate authorities, only fingerprints. The
/// signature check itself is rustls'.
#[derive(Debug)]
struct Pin {
    expect: Option<String>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl Pin {
    fn new(provider: &CryptoProvider, expect: Option<String>) -> Arc<Pin> {
        Arc::new(Pin { expect, algorithms: provider.signature_verification_algorithms })
    }

    fn check(&self, cert: &CertificateDer<'_>) -> Result<(), Error> {
        match &self.expect {
            Some(want) if *want != fingerprint(cert) => {
                Err(Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure))
            }
            _ => Ok(()),
        }
    }
}

impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.check(end_entity)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.3 only".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

impl ClientCertVerifier for Pin {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.check(end_entity)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        s: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        ServerCertVerifier::verify_tls12_signature(self, m, c, s)
    }

    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        s: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        ServerCertVerifier::verify_tls13_signature(self, m, c, s)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    async fn handshake(client: &Identity, server: &Identity, expect: &str) -> (bool, Option<String>) {
        let (a, b) = tokio::io::duplex(16 * 1024);
        let name = ServerName::try_from("beside.invalid").unwrap();
        let connect = TlsConnector::from(client.client_config(expect).unwrap()).connect(name, a);
        let accept = TlsAcceptor::from(server.server_config().unwrap()).accept(b);
        let (c, s) = tokio::join!(connect, accept);
        let seen = s.ok().and_then(|s| s.get_ref().1.peer_certificates().map(|c| fingerprint(&c[0])));
        (c.is_ok(), seen)
    }

    #[tokio::test]
    async fn a_changed_key_is_refused_and_both_sides_are_known() {
        let (alex, sam, impostor) =
            (Identity::generate().unwrap(), Identity::generate().unwrap(), Identity::generate().unwrap());
        let (ok, seen) = handshake(&alex, &sam, &sam.id).await;
        assert!(ok);
        assert_eq!(seen.as_deref(), Some(alex.id.as_str()), "the server learns the client's key");
        // Alex expects Sam's pinned key; someone else answers.
        let (ok, _) = handshake(&alex, &impostor, &sam.id).await;
        assert!(!ok);
    }
}
