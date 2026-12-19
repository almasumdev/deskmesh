//! Networking between peers: device identity, encrypted QUIC connections,
//! pairing, the trust store, discovery and automatic reconnection.

use std::fmt;

use deskmesh_proto::RejectReason;

mod discovery;
mod files;
mod identity;
mod lane;
mod local_network;
mod node;
mod tls;
mod trust;
mod video;
mod wire;

pub use discovery::Found;
pub use files::{config_dir, write_atomic};
pub use identity::{DeviceId, Identity};
pub use local_network::local_network_blocked;
pub use node::{Connection, DEFAULT_PORT, Node, NodeConfig, NodeEvent, PairingPrompt};
pub use trust::{Peer, PeerPermissions, TrustStore};
pub use video::{VideoFrame, VideoIn, VideoLink, VideoOut, VideoReplies, VideoReply};

#[derive(Debug)]
pub enum NetError {
    Io(std::io::Error),
    Tls(String),
    Config(String),
    Discovery(String),
    Connection(String),
    Protocol(String),
    /// The other device refused the connection.
    Rejected(RejectReason),
    /// The other device's version can't work with this one's.
    DifferentVersion {
        theirs: u16,
    },
    /// Pairing did not complete. `by_peer` is true if this side confirmed
    /// the code and the other side did not.
    PairingDeclined {
        by_peer: bool,
    },
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Tls(msg) | Self::Config(msg) | Self::Connection(msg) | Self::Protocol(msg) => {
                write!(f, "{msg}")
            }
            Self::Discovery(msg) => write!(f, "discovery: {msg}"),
            Self::Rejected(RejectReason::NotPaired) => {
                write!(f, "the other device doesn't know this one (pair again)")
            }
            Self::Rejected(RejectReason::IncompatibleVersion) => {
                write!(f, "the other device runs an incompatible DeskMesh version")
            }
            Self::DifferentVersion { theirs } => {
                let older = if *theirs < deskmesh_proto::PROTOCOL_VERSION {
                    "the other device"
                } else {
                    "this device"
                };
                write!(f, "{older} has an older version of DeskMesh, so update it")
            }
            Self::PairingDeclined { by_peer: true } => {
                write!(f, "the other device did not confirm the code")
            }
            Self::PairingDeclined { by_peer: false } => {
                write!(f, "pairing was cancelled on this device")
            }
        }
    }
}

impl std::error::Error for NetError {}

impl From<std::io::Error> for NetError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, NetError>;
