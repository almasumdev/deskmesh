//! The DeskMesh engine: decides which computer is in control, routes input
//! to the right peer, keeps the shared screen layout and syncs the clipboard.
//!
//! This crate has no UI dependency. The app talks to it over channels, so it
//! can also run headless.

pub mod clipboard_sync;
pub mod engine;
pub mod layout;
pub mod runtime;
pub mod view;
pub mod view_input;

pub use engine::{
    ARRIVAL_GUARD, Action, Engine, Inject, LocalInput, Mode, Os, PeerInfo, WindowFrame, WindowProbe,
};
pub use layout::{Layout, Reach};
pub use runtime::{Kvm, KvmEvent, KvmOptions, KvmStatus};
pub use view::{Rect, Shown, ViewArea};
pub use view_input::{WatchedBy, WatchedTarget};
