//! DeskMesh Watch: pictures of one computer's screen, shown on another.
//!
//! This crate turns a screen into compressed pictures and back. Sending them
//! is `deskmesh-net`'s job, showing them the app's.

pub mod capture;
pub mod codec;

pub use capture::{
    Capture, CaptureOptions, CaptureTarget, ShareableWindow, list_windows, window_closed,
    window_frame,
};
pub use codec::{Encoded, Picture, Rgb, Settings, VideoDecoder, VideoEncoder};

/// Why Watch couldn't do something, in words for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchError(pub String);

impl std::fmt::Display for WatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WatchError {}

pub type Result<T> = std::result::Result<T, WatchError>;
