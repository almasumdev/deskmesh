//! The trust store: devices this one has paired with.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::identity::DeviceId;
use crate::{NetError, Result, files};

/// Most recent addresses kept per peer.
const MAX_ADDRESSES: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Peer {
    pub id: DeviceId,
    pub name: String,
    pub os: String,
    /// Addresses this peer was last reached at, newest first.
    #[serde(default)]
    pub addresses: Vec<SocketAddr>,
    /// Unix time of pairing.
    pub paired_at: u64,
    #[serde(default)]
    pub permissions: PeerPermissions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerPermissions {
    /// The peer may control this device's keyboard and mouse.
    pub control: bool,
    pub clipboard_send: bool,
    pub clipboard_receive: bool,
}

impl Default for PeerPermissions {
    fn default() -> Self {
        Self {
            control: true,
            clipboard_send: true,
            clipboard_receive: true,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TrustStore {
    #[serde(default, rename = "peer")]
    pub peers: Vec<Peer>,
}

impl TrustStore {
    /// Where the trust store lives inside a config folder.
    pub fn path_in(dir: &Path) -> PathBuf {
        dir.join("peers.toml")
    }

    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text)
                .map_err(|e| NetError::Config(format!("{} is damaged: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self)
            .map_err(|e| NetError::Config(format!("could not save paired devices: {e}")))?;
        files::write_atomic(path, text.as_bytes())
    }

    pub fn get(&self, id: &DeviceId) -> Option<&Peer> {
        self.peers.iter().find(|p| p.id == *id)
    }

    pub fn contains(&self, id: &DeviceId) -> bool {
        self.get(id).is_some()
    }

    /// Adds a peer, or replaces the one with the same ID.
    pub fn upsert(&mut self, peer: Peer) {
        self.remove(&peer.id);
        self.peers.push(peer);
    }

    pub fn remove(&mut self, id: &DeviceId) -> Option<Peer> {
        let index = self.peers.iter().position(|p| p.id == *id)?;
        Some(self.peers.remove(index))
    }

    /// Records a working address. Returns true if anything changed.
    pub fn remember_address(&mut self, id: &DeviceId, address: SocketAddr) -> bool {
        let Some(peer) = self.peers.iter_mut().find(|p| p.id == *id) else {
            return false;
        };
        if peer.addresses.first() == Some(&address) {
            return false;
        }
        peer.addresses.retain(|a| *a != address);
        peer.addresses.insert(0, address);
        peer.addresses.truncate(MAX_ADDRESSES);
        true
    }
}
