//! Wire messages, the platform-neutral input event model and key codes.
//!
//! Everything that travels between two DeskMesh peers is defined here, so
//! both sides of a connection always agree on the format.

use serde::{Deserialize, Serialize};

pub mod keys;
mod session;

pub use session::{
    AgentChat, AgentOutcome, AgentSession, AgentTarget, Button, ClipboardData, Course, Edge,
    LayoutPlace, Motion, PeerStatus, PlaceDetail, Refusal, Session, VideoDown, WatchQuality,
    WindowInfo,
};

/// Version of the peer-to-peer protocol. Goes up when messages are added, which
/// older versions skip.
pub const PROTOCOL_VERSION: u16 = 16;
/// The first version that can be watched and watch others.
pub const WATCH_PROTOCOL: u16 = 12;
/// The first version the pointer can go into a watched window with, by
/// [`Session::EnterWindowView`].
pub const WINDOW_VIEW_PROTOCOL: u16 = 13;
/// The first version that takes input from a Watch window itself
/// ([`Session::ViewPointer`] and the rest), for watchers whose own pointer
/// DeskMesh can't follow.
pub const VIEW_INPUT_PROTOCOL: u16 = 13;
/// The first version that is told where the watched computer's pointer is, by
/// [`Session::WatchPointer`].
pub const WATCH_POINTER_PROTOCOL: u16 = 14;
/// The first version that takes prompts for Claude Code from other
/// computers, by [`Session::AgentAsk`].
pub const AGENT_PROTOCOL: u16 = 15;
/// The first version that types prompts into Claude Code chats open on the
/// runner ([`AgentTarget::Open`]) and lists them ([`Session::AgentChatsRequest`]).
pub const OPEN_CHAT_PROTOCOL: u16 = 16;
/// The oldest version this one can work with. Only goes up on a change older
/// versions can't skip. `Hello` and `PairRequest` must never change shape, or
/// two versions couldn't even tell each other this.
///
/// 9, because that version (0.1.14) added a message in the middle of the list,
/// not at the end. To anything older, scrolling and every message after it now
/// mean something else, so those versions are asked to update.
pub const OLDEST_COMPATIBLE_PROTOCOL: u16 = 9;

/// Whether this version and another one, as it describes itself, can work
/// together.
pub fn compatible_with(protocol: u16, oldest: u16) -> bool {
    protocol >= OLDEST_COMPATIBLE_PROTOCOL && oldest <= PROTOCOL_VERSION
}

/// One display, in the sending OS's desktop coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Screen {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
    pub primary: bool,
}

/// What a device tells its peers about itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub name: String,
    pub os: String,
    pub app_version: String,
    pub screens: Vec<Screen>,
}

/// Messages on the control stream, the first stream of every connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Control {
    /// First message between devices that are already paired. Each side
    /// sends one.
    Hello {
        protocol: u16,
        oldest: u16,
        device: DeviceInfo,
    },
    /// First message between devices that are not paired yet. Each side
    /// sends one, then both show the pairing code.
    PairRequest {
        protocol: u16,
        oldest: u16,
        device: DeviceInfo,
    },
    /// Each side's answer to "do the codes match?". Pairing succeeds only
    /// if both accept.
    PairDecision { accepted: bool },
    /// The other side refuses this connection. `protocol` is its version, so
    /// this side can tell which of them is older.
    Reject { reason: RejectReason, protocol: u16 },
    /// Keyboard and mouse control between two connected peers.
    Session(Session),
    /// First message on a connection that carries pictures of a screen, for
    /// [`Session::WatchStart`]'s `watch`. Added in protocol 12.
    Watch { watch: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RejectReason {
    /// The receiving device has no record of the sender (never paired, or
    /// forgotten).
    NotPaired,
    /// The two devices run incompatible protocol versions.
    IncompatibleVersion,
}
