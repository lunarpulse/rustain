//! TLS for the pairing rendezvous and, in a local run, its scoped trust
//! (Story 26.2, ADR-26-2-01 §2 and Amendment 1 §3).
//!
//! # Two scopes, nothing in between
//!
//! * [`TlsScope::Normal`] trusts what every iroh relay client trusts: the
//!   embedded Mozilla roots. Nothing is added to it.
//! * [`TlsScope::Local`] trusts **one** certificate authority, made fresh for one
//!   `relay pair-local` run, and nothing else — not the embedded roots, not the
//!   operating system. It is handed explicitly to the two clients that talk to the
//!   run's loopback origin (the HTTPS registrar requester and each iroh endpoint
//!   builder); no process-wide default, trust store or environment is touched.
//!
//! In both scopes the certificate's chain, validity **and** name are verified by
//! `rustls-webpki` through iroh's own [`CaTlsConfig`] verifier; there is no
//! switch that skips any of it.
//!
//! # Making the run's certificates
//!
//! A run needs a CA and a leaf for a literal loopback IP. The tree already ships
//! the primitives (Ed25519 via `ed25519-dalek`, rustls with the ring provider) and
//! no X.509 builder that is not a dev-dependency, so the two fixed shapes are
//! assembled here as DER: an Ed25519-signed CA (`basicConstraints` CA, `keyCertSign`)
//! and an end-entity certificate (`subjectAltName` = the IP, `serverAuth`).

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use ed25519_dalek::{Signer as _, SigningKey, pkcs8::EncodePrivateKey as _};
use iroh::tls::CaTlsConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest as _, Sha256};

use crate::adapters::tls_provider::install_ring_crypto_provider;

/// Lifetime of a run's certificates. A run is short; nothing outlives it.
const CERT_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

/// Which certificate authorities a pairing client trusts.
#[derive(Clone, Debug)]
pub enum TlsScope {
    /// The embedded public roots, exactly what the relay client already uses.
    Normal,
    /// Exactly one run's CA.
    Local {
        /// The CA certificate, DER. Public.
        ca_der: Vec<u8>,
    },
}

impl TlsScope {
    /// iroh's relay-client TLS configuration for this scope.
    #[must_use]
    pub fn iroh_ca_config(&self) -> CaTlsConfig {
        match self {
            Self::Normal => CaTlsConfig::embedded(),
            Self::Local { ca_der } => {
                CaTlsConfig::custom_roots([CertificateDer::from(ca_der.clone())])
            }
        }
    }

    /// A rustls client configuration verifying chain, validity and name against
    /// this scope, for the HTTPS registrar requester.
    pub fn rustls_client(&self) -> Result<Arc<rustls::ClientConfig>, String> {
        install_ring_crypto_provider();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = self
            .iroh_ca_config()
            .server_cert_verifier(Arc::clone(&provider))
            .map_err(|error| format!("building the certificate verifier: {error}"))?;
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| format!("selecting TLS versions: {error}"))?
            // `dangerous()` is rustls's name for supplying a verifier of our own;
            // the verifier is the same webpki one iroh uses for its relay.
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        Ok(Arc::new(config))
    }
}

/// SHA-256 of a certificate's DER: the identity of a CA across the control
/// socket, independent of any leaf.
#[must_use]
pub fn ca_digest(ca_der: &[u8]) -> [u8; 32] {
    Sha256::digest(ca_der).into()
}

// ─── DER ────────────────────────────────────────────────────────────────────

fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    match content.len() {
        n if n < 0x80 => out.push(n as u8),
        n if n < 0x100 => out.extend([0x81, n as u8]),
        n => out.extend([0x82, (n >> 8) as u8, n as u8]),
    }
    out.extend_from_slice(content);
    out
}

fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
    tlv(0x30, &parts.concat())
}

/// `AlgorithmIdentifier { id-Ed25519 }`.
fn ed25519_alg() -> Vec<u8> {
    seq(&[tlv(0x06, &[0x2b, 0x65, 0x70])])
}

fn name(common_name: &str) -> Vec<u8> {
    let attribute = seq(&[
        tlv(0x06, &[0x55, 0x04, 0x03]),
        tlv(0x0c, common_name.as_bytes()),
    ]);
    seq(&[tlv(0x31, &attribute)])
}

fn extension(oid: &[u8], critical: bool, value: &[u8]) -> Vec<u8> {
    let mut parts = vec![tlv(0x06, oid)];
    if critical {
        parts.push(tlv(0x01, &[0xff]));
    }
    parts.push(tlv(0x04, value));
    seq(&parts)
}

fn utc_time(unix: i64) -> Result<Vec<u8>, String> {
    let moment = chrono::DateTime::from_timestamp(unix, 0)
        .ok_or_else(|| "the certificate time is out of range".to_owned())?;
    Ok(tlv(
        0x17,
        moment.format("%y%m%d%H%M%SZ").to_string().as_bytes(),
    ))
}

fn spki(key: &SigningKey) -> Vec<u8> {
    let mut bits = vec![0];
    bits.extend_from_slice(key.verifying_key().as_bytes());
    seq(&[ed25519_alg(), tlv(0x03, &bits)])
}

/// RFC 5280 key identifier: the first 20 bytes of the SHA-256 of the public key.
fn key_id(key: &SigningKey) -> [u8; 20] {
    let digest = Sha256::digest(key.verifying_key().as_bytes());
    let mut id = [0_u8; 20];
    id.copy_from_slice(&digest[..20]);
    id
}

/// `subjectKeyIdentifier`: strict verifiers (OpenSSL's `X509_V_FLAG_X509_STRICT`)
/// require it on a CA, and webpki does not mind it.
fn subject_key_id(key: &SigningKey) -> Vec<u8> {
    extension(&[0x55, 0x1d, 0x0e], false, &tlv(0x04, &key_id(key)))
}

/// `authorityKeyIdentifier`, required by the same strict verifiers on any
/// certificate that is not self-signed.
fn authority_key_id(issuer: &SigningKey) -> Vec<u8> {
    extension(
        &[0x55, 0x1d, 0x23],
        false,
        &seq(&[tlv(0x80, &key_id(issuer))]),
    )
}

fn random_serial() -> Result<Vec<u8>, String> {
    use rand_core::RngCore as _;
    let mut serial = [0_u8; 16];
    rand_core::OsRng
        .try_fill_bytes(&mut serial)
        .map_err(|error| format!("no entropy for a certificate serial: {error}"))?;
    serial[0] &= 0x7f;
    serial[0] |= 0x40;
    Ok(tlv(0x02, &serial))
}

fn now_unix() -> Result<i64, String> {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| "the system clock is before 1970".to_owned())?;
    i64::try_from(since.as_secs()).map_err(|_| "the system clock is out of range".to_owned())
}

struct Facts<'a> {
    issuer: &'a str,
    subject: &'a str,
    subject_key: &'a SigningKey,
    extensions: Vec<Vec<u8>>,
}

fn certificate(signer: &SigningKey, facts: &Facts<'_>) -> Result<Vec<u8>, String> {
    let now = now_unix()?;
    let lifetime = i64::try_from(CERT_LIFETIME.as_secs()).unwrap_or(86_400);
    let tbs = seq(&[
        tlv(0xa0, &tlv(0x02, &[2])),
        random_serial()?,
        ed25519_alg(),
        name(facts.issuer),
        seq(&[utc_time(now - 300)?, utc_time(now + lifetime)?]),
        name(facts.subject),
        spki(facts.subject_key),
        tlv(0xa3, &seq(&facts.extensions)),
    ]);
    let signature = signer.sign(&tbs);
    let mut bits = vec![0];
    bits.extend_from_slice(&signature.to_bytes());
    Ok(seq(&[tbs, ed25519_alg(), tlv(0x03, &bits)]))
}

/// A run's private certificate authority. Its key lives in memory only.
pub struct RunAuthority {
    key: SigningKey,
    der: Vec<u8>,
}

/// A server certificate with its key, ready for a rustls listener.
pub struct ServerIdentity {
    chain: Vec<CertificateDer<'static>>,
    key: PrivatePkcs8KeyDer<'static>,
}

fn fresh_key() -> Result<SigningKey, String> {
    use rand_core::RngCore as _;
    let mut seed = [0_u8; 32];
    rand_core::OsRng
        .try_fill_bytes(&mut seed)
        .map_err(|error| format!("no entropy for a certificate key: {error}"))?;
    Ok(SigningKey::from_bytes(&seed))
}

impl RunAuthority {
    /// A new CA with a new key.
    pub fn generate() -> Result<Self, String> {
        let key = fresh_key()?;
        let der = certificate(
            &key,
            &Facts {
                issuer: "rustain pair-local run CA",
                subject: "rustain pair-local run CA",
                subject_key: &key,
                extensions: vec![
                    extension(&[0x55, 0x1d, 0x13], true, &seq(&[tlv(0x01, &[0xff])])),
                    extension(&[0x55, 0x1d, 0x0f], true, &tlv(0x03, &[0x02, 0x04])),
                    subject_key_id(&key),
                ],
            },
        )?;
        Ok(Self { key, der })
    }

    /// The CA certificate, DER. Public.
    #[must_use]
    pub fn der(&self) -> &[u8] {
        &self.der
    }

    /// The CA certificate as PEM, for a descriptor an operator can open.
    #[must_use]
    pub fn pem(&self) -> String {
        use base64::Engine as _;
        let body = base64::engine::general_purpose::STANDARD.encode(&self.der);
        let mut text = String::from("-----BEGIN CERTIFICATE-----\n");
        for line in body.as_bytes().chunks(64) {
            text.push_str(&String::from_utf8_lossy(line));
            text.push('\n');
        }
        text.push_str("-----END CERTIFICATE-----\n");
        text
    }

    /// Issue a server certificate for the literal IP `ip`, signed by this CA.
    pub fn issue(&self, ip: IpAddr) -> Result<ServerIdentity, String> {
        let leaf = fresh_key()?;
        let octets = match ip {
            IpAddr::V4(v4) => v4.octets().to_vec(),
            IpAddr::V6(v6) => v6.octets().to_vec(),
        };
        let der = certificate(
            &self.key,
            &Facts {
                issuer: "rustain pair-local run CA",
                subject: "rustain pair-local run server",
                subject_key: &leaf,
                extensions: vec![
                    subject_key_id(&leaf),
                    authority_key_id(&self.key),
                    extension(&[0x55, 0x1d, 0x11], false, &seq(&[tlv(0x87, &octets)])),
                    extension(
                        &[0x55, 0x1d, 0x25],
                        false,
                        &seq(&[tlv(0x06, &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01])]),
                    ),
                ],
            },
        )?;
        let pkcs8 = leaf
            .to_pkcs8_der()
            .map_err(|error| format!("encoding the server key: {error}"))?;
        Ok(ServerIdentity {
            chain: vec![CertificateDer::from(der)],
            key: PrivatePkcs8KeyDer::from(pkcs8.as_bytes().to_vec()),
        })
    }
}

impl ServerIdentity {
    /// A rustls server configuration offering this identity (HTTP/1.1 only).
    pub fn server_config(&self) -> Result<Arc<rustls::ServerConfig>, String> {
        install_ring_crypto_provider();
        let mut config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                self.chain.clone(),
                PrivateKeyDer::Pkcs8(self.key.clone_key()),
            )
            .map_err(|error| format!("the server certificate is unusable: {error}"))?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }

    /// A configuration for the iroh relay listener, which negotiates its own ALPN.
    pub fn relay_server_config(&self) -> Result<rustls::ServerConfig, String> {
        install_ring_crypto_provider();
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                self.chain.clone(),
                PrivateKeyDer::Pkcs8(self.key.clone_key()),
            )
            .map_err(|error| format!("the server certificate is unusable: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};

    use super::*;

    fn handshake(
        scope: &TlsScope,
        server: Arc<rustls::ServerConfig>,
        dial_ip: Ipv4Addr,
    ) -> Result<(), String> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let serving = std::thread::spawn(move || {
            let (mut tcp, _) = listener.accept().expect("accept");
            let mut connection = rustls::ServerConnection::new(server).expect("server");
            let mut stream = rustls::Stream::new(&mut connection, &mut tcp);
            let mut byte = [0_u8; 1];
            // A refused handshake surfaces as a read error; that is expected.
            if stream.read_exact(&mut byte).is_ok() {
                let _ = stream.write_all(b"k");
                let _ = stream.flush();
            }
        });
        let mut tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).map_err(|e| e.to_string())?;
        let name = rustls::pki_types::ServerName::IpAddress(IpAddr::V4(dial_ip).into());
        let mut connection = rustls::ClientConnection::new(scope.rustls_client()?, name)
            .map_err(|e| e.to_string())?;
        let mut stream = rustls::Stream::new(&mut connection, &mut tcp);
        let outcome = stream
            .write_all(b"x")
            .and_then(|()| stream.flush())
            .and_then(|()| stream.read_exact(&mut [0_u8; 1]))
            .map_err(|error| error.to_string());
        drop(tcp);
        serving.join().expect("server thread");
        outcome
    }

    fn local(authority: &RunAuthority) -> TlsScope {
        TlsScope::Local {
            ca_der: authority.der().to_vec(),
        }
    }

    // Task 0b, local binding: the registrar requester's TLS stack against the run
    // origin: success, unknown CA, wrong SAN. No key material is recorded.
    #[test]
    fn the_run_ca_verifies_its_own_loopback_leaf() {
        let authority = RunAuthority::generate().expect("ca");
        let identity = authority.issue(Ipv4Addr::LOCALHOST.into()).expect("leaf");
        handshake(
            &local(&authority),
            identity.server_config().expect("config"),
            Ipv4Addr::LOCALHOST,
        )
        .expect("a leaf from the trusted run CA for the dialled IP verifies");
    }

    #[test]
    fn another_runs_ca_and_the_public_roots_refuse_the_leaf() {
        let authority = RunAuthority::generate().expect("ca");
        let identity = authority.issue(Ipv4Addr::LOCALHOST.into()).expect("leaf");
        let server = identity.server_config().expect("config");
        let stranger = RunAuthority::generate().expect("other ca");
        let refused = handshake(&local(&stranger), Arc::clone(&server), Ipv4Addr::LOCALHOST)
            .expect_err("a CA this leaf was not issued by must not verify it");
        assert!(
            refused.contains("UnknownIssuer") || refused.contains("invalid peer certificate"),
            "{refused}"
        );
        handshake(&TlsScope::Normal, server, Ipv4Addr::LOCALHOST)
            .expect_err("the public roots do not know a run CA");
    }

    #[test]
    fn a_leaf_for_another_ip_is_refused_even_from_the_trusted_ca() {
        let authority = RunAuthority::generate().expect("ca");
        let wrong = authority
            .issue(Ipv4Addr::new(127, 0, 0, 2).into())
            .expect("leaf");
        let refused = handshake(
            &local(&authority),
            wrong.server_config().expect("config"),
            Ipv4Addr::LOCALHOST,
        )
        .expect_err("a trusted CA's certificate for a different name must not verify");
        assert!(
            refused.contains("NotValidForName") || refused.contains("invalid peer certificate"),
            "{refused}"
        );
    }

    #[test]
    fn the_ca_digest_names_the_ca_not_a_leaf() {
        let authority = RunAuthority::generate().expect("ca");
        let first = authority.issue(Ipv4Addr::LOCALHOST.into()).expect("leaf");
        let second = authority.issue(Ipv4Addr::LOCALHOST.into()).expect("leaf");
        assert_ne!(first.chain[0].as_ref(), second.chain[0].as_ref());
        assert_eq!(ca_digest(authority.der()), ca_digest(authority.der()));
        assert_ne!(
            ca_digest(authority.der()),
            ca_digest(RunAuthority::generate().expect("other").der())
        );
        assert!(authority.pem().starts_with("-----BEGIN CERTIFICATE-----\n"));
    }
}
