//! QUIC/TLS configuration.
//!
//! Devices use self-signed certificates, so there is no certificate
//! authority to check against. The TLS layer only proves that each side
//! holds the private key for the certificate it presents. Whether that
//! certificate belongs to a paired device is decided afterwards, against the
//! trust store.

use std::sync::Arc;
use std::time::Duration;

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::DistinguishedName;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};

use crate::identity::{DeviceId, Identity};
use crate::{NetError, Result};

const ALPN: &[u8] = b"deskmesh/1";
/// TLS server name used on every connection; identity is checked by
/// certificate, not by name.
pub const SERVER_NAME: &str = "deskmesh";

pub const KEEP_ALIVE: Duration = Duration::from_millis(400);
/// A peer that sends nothing for this long counts as gone. Wi-Fi can go quiet
/// for over two seconds and come back, measured on a Mac in Nov 2026, and
/// dropping the connection then made both sides start over. Control doesn't
/// wait this long: a computer that goes quiet while in use gives control back
/// after a few seconds (`deskmesh_core`'s runtime), with the connection kept.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(10);
/// Room for about a quarter of a second of pointer movement.
const MOTION_BACKLOG: usize = 2048;

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn tls_error(e: impl std::fmt::Display) -> NetError {
    NetError::Tls(e.to_string())
}

fn transport() -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(KEEP_ALIVE));
    t.max_idle_timeout(Some(IDLE_TIMEOUT.try_into().expect("idle timeout fits")));
    // Pointer movement waiting to go out while the network is stalled. Only the
    // newest matters, as each carries the whole distance so far, so a small
    // room means the pointer goes straight to where the hand is when the
    // network comes back, without first replaying where it has been.
    t.datagram_send_buffer_size(MOTION_BACKLOG);
    // Each copied item is read whole, so only a couple at a time.
    t.max_concurrent_uni_streams(2u32.into());
    Arc::new(t)
}

pub fn server_config(identity: &Identity) -> Result<quinn::ServerConfig> {
    let provider = provider();
    let verifier = Arc::new(AnyCertificate::new(&provider));
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls_error)?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.certificate.clone()], identity.private_key())
        .map_err(tls_error)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let crypto = QuicServerConfig::try_from(tls).map_err(tls_error)?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(transport());
    Ok(config)
}

pub fn client_config(identity: &Identity) -> Result<quinn::ClientConfig> {
    let provider = provider();
    let verifier = Arc::new(AnyCertificate::new(&provider));
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls_error)?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![identity.certificate.clone()], identity.private_key())
        .map_err(tls_error)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let crypto = QuicClientConfig::try_from(tls).map_err(tls_error)?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(transport());
    Ok(config)
}

/// For connections carrying pictures of a screen: like [`client_config`], with
/// room for a whole picture in flight.
pub fn video_client_config(identity: &Identity) -> Result<quinn::ClientConfig> {
    let mut config = client_config(identity)?;
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(KEEP_ALIVE));
    t.max_idle_timeout(Some(IDLE_TIMEOUT.try_into().expect("idle timeout fits")));
    t.send_window(8 * 1024 * 1024);
    config.transport_config(Arc::new(t));
    Ok(config)
}

/// The device ID of the other side of an established connection.
pub fn peer_id(conn: &quinn::Connection) -> Result<DeviceId> {
    conn.peer_identity()
        .and_then(|any| any.downcast::<Vec<CertificateDer<'static>>>().ok())
        .and_then(|chain| chain.first().map(|cert| DeviceId::of_certificate(cert)))
        .ok_or_else(|| NetError::Protocol("the other device sent no certificate".into()))
}

/// The 6-digit code both sides show while pairing. It comes from the TLS
/// session's secret keys, so a device in the middle would cause the two
/// screens to show different codes.
pub fn pairing_code(conn: &quinn::Connection) -> Result<String> {
    let mut bytes = [0u8; 8];
    conn.export_keying_material(&mut bytes, b"EXPORTER-deskmesh-pairing-code", b"")
        .map_err(|_| NetError::Tls("could not derive the pairing code".into()))?;
    let n = u64::from_be_bytes(bytes) % 1_000_000;
    Ok(format!("{:03} {:03}", n / 1000, n % 1000))
}

/// Accepts any certificate whose key signs the handshake.
#[derive(Debug)]
struct AnyCertificate {
    algorithms: WebPkiSupportedAlgorithms,
}

impl AnyCertificate {
    fn new(provider: &CryptoProvider) -> Self {
        Self {
            algorithms: provider.signature_verification_algorithms,
        }
    }

    fn verify13(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }
}

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General("TLS 1.2 is not allowed".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        self.verify13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

impl ClientCertVerifier for AnyCertificate {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, TlsError> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General("TLS 1.2 is not allowed".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        self.verify13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}
