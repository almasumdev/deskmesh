//! This device's long-lived key and certificate, and the device ID derived
//! from it.

use std::fmt;
use std::path::Path;

use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize};

use crate::{NetError, Result, files};

const KEY_FILE: &str = "identity-key.pem";
const CERT_FILE: &str = "identity-cert.der";

/// A device's stable identity: the SHA-256 of its certificate.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DeviceId([u8; 32]);

impl DeviceId {
    pub fn of_certificate(der: &[u8]) -> Self {
        let digest = ring::digest::digest(&ring::digest::SHA256, der);
        let mut id = [0; 32];
        id.copy_from_slice(digest.as_ref());
        Self(id)
    }

    pub fn to_hex(self) -> String {
        hex::encode_upper(self.0)
    }

    /// The first 8 bytes in groups of four hex digits, for display.
    pub fn short(self) -> String {
        let hex = hex::encode_upper(&self.0[..8]);
        let groups: Vec<&str> = (0..4).map(|i| &hex[i * 4..i * 4 + 4]).collect();
        groups.join(" ")
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.short())
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceId({})", self.short())
    }
}

impl TryFrom<String> for DeviceId {
    type Error = String;

    fn try_from(hex: String) -> std::result::Result<Self, String> {
        let bytes = hex::decode(hex.trim()).map_err(|e| format!("invalid device ID: {e}"))?;
        let id: [u8; 32] = bytes
            .try_into()
            .map_err(|_| "invalid device ID: expected 64 hex digits".to_string())?;
        Ok(Self(id))
    }
}

impl From<DeviceId> for String {
    fn from(id: DeviceId) -> Self {
        id.to_hex()
    }
}

/// The key and self-signed certificate this device presents on every
/// connection. Created once and kept in the config folder.
pub struct Identity {
    pub id: DeviceId,
    pub certificate: CertificateDer<'static>,
    key_pkcs8: Vec<u8>,
}

impl Identity {
    pub fn load_or_create(dir: &Path) -> Result<Self> {
        let (key_path, cert_path) = (dir.join(KEY_FILE), dir.join(CERT_FILE));
        if key_path.exists() && cert_path.exists() {
            let pem = std::fs::read_to_string(&key_path)?;
            let key = KeyPair::from_pem(&pem)
                .map_err(|e| NetError::Config(format!("{} is damaged: {e}", key_path.display())))?;
            let certificate = CertificateDer::from(std::fs::read(&cert_path)?);
            return Ok(Self::from_parts(certificate, &key));
        }
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
            .map_err(|e| NetError::Tls(format!("could not create a key: {e}")))?;
        let certificate = CertificateParams::new(vec!["deskmesh".to_string()])
            .and_then(|params| params.self_signed(&key))
            .map_err(|e| NetError::Tls(format!("could not create a certificate: {e}")))?;
        files::write_private(&key_path, key.serialize_pem().as_bytes())?;
        files::write_atomic(&cert_path, certificate.der())?;
        Ok(Self::from_parts(certificate.der().clone(), &key))
    }

    fn from_parts(certificate: CertificateDer<'static>, key: &KeyPair) -> Self {
        Self {
            id: DeviceId::of_certificate(&certificate),
            certificate,
            key_pkcs8: key.serialize_der(),
        }
    }

    pub fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_pkcs8.clone()))
    }
}
