//! Pictures of a screen, on a connection of their own: the watched computer
//! sends them, the watcher says which arrived.
//!
//! On the connection's one stream, the watched computer first sends
//! [`Control::Watch`](deskmesh_proto::Control::Watch), then pictures, each
//! as its length, a flags byte, its number and its bytes. The watcher sends
//! [`VideoDown`] messages back.

use std::fmt;
use std::time::Duration;

use deskmesh_proto::VideoDown;

use crate::wire::{read_msg, write_msg};
use crate::{NetError, Result};

/// Largest picture accepted: far above any compressed screen.
const MAX_PICTURE: usize = 16 * 1024 * 1024;
const KEYFRAME: u8 = 1;

/// One compressed picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    pub number: u32,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

fn broken(e: impl fmt::Display) -> NetError {
    NetError::Connection(e.to_string())
}

/// The watched computer's end.
pub struct VideoOut {
    conn: quinn::Connection,
    send: quinn::SendStream,
    recv: Option<quinn::RecvStream>,
}

impl VideoOut {
    pub(crate) fn new(
        conn: quinn::Connection,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    ) -> Self {
        Self {
            conn,
            send,
            recv: Some(recv),
        }
    }

    /// What the watcher says, read on its own task. Only once.
    pub fn replies(&mut self) -> Option<VideoReplies> {
        self.recv.take().map(|recv| VideoReplies { recv })
    }

    pub async fn send(&mut self, frame: &VideoFrame) -> Result<()> {
        let len = u32::try_from(frame.data.len() + 5)
            .ok()
            .filter(|&n| n as usize <= MAX_PICTURE)
            .ok_or_else(|| NetError::Protocol("picture too large".into()))?;
        let mut head = [0u8; 9];
        head[..4].copy_from_slice(&len.to_be_bytes());
        head[4] = if frame.keyframe { KEYFRAME } else { 0 };
        head[5..].copy_from_slice(&frame.number.to_be_bytes());
        self.send.write_all(&head).await.map_err(broken)?;
        self.send.write_all(&frame.data).await.map_err(broken)
    }

    pub fn round_trip(&self) -> Duration {
        self.conn.rtt()
    }

    pub fn close(&self) {
        self.conn.close(0u32.into(), b"done");
    }
}

/// What the watcher says about the pictures.
pub struct VideoReplies {
    recv: quinn::RecvStream,
}

impl VideoReplies {
    pub async fn next(&mut self) -> Result<VideoDown> {
        read_msg(&mut self.recv).await
    }
}

/// The watcher's end, as it arrives in
/// [`NodeEvent::Video`](crate::NodeEvent::Video).
pub struct VideoLink {
    conn: quinn::Connection,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

impl fmt::Debug for VideoLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoLink")
            .field("from", &self.conn.remote_address())
            .finish()
    }
}

impl VideoLink {
    pub(crate) fn new(
        conn: quinn::Connection,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    ) -> Self {
        Self { conn, send, recv }
    }

    /// Splits into the pictures coming in and the replies going back, for
    /// separate tasks.
    pub fn split(self) -> (VideoIn, VideoReply) {
        (
            VideoIn {
                conn: self.conn.clone(),
                recv: self.recv,
            },
            VideoReply {
                conn: self.conn,
                send: self.send,
            },
        )
    }
}

pub struct VideoIn {
    conn: quinn::Connection,
    recv: quinn::RecvStream,
}

impl VideoIn {
    /// The next picture; an error once the connection ends.
    pub async fn next(&mut self) -> Result<VideoFrame> {
        let mut head = [0u8; 9];
        self.recv.read_exact(&mut head).await.map_err(broken)?;
        let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        if !(5..=MAX_PICTURE).contains(&len) {
            return Err(NetError::Protocol(format!("a picture of {len} bytes")));
        }
        let mut data = vec![0u8; len - 5];
        self.recv.read_exact(&mut data).await.map_err(broken)?;
        Ok(VideoFrame {
            number: u32::from_be_bytes([head[5], head[6], head[7], head[8]]),
            keyframe: head[4] & KEYFRAME != 0,
            data,
        })
    }

    pub fn round_trip(&self) -> Duration {
        self.conn.rtt()
    }

    pub fn close(&self) {
        self.conn.close(0u32.into(), b"done");
    }
}

pub struct VideoReply {
    conn: quinn::Connection,
    send: quinn::SendStream,
}

impl VideoReply {
    pub async fn send(&mut self, msg: &VideoDown) -> Result<()> {
        write_msg(&mut self.send, msg).await
    }

    pub fn close(&self) {
        self.conn.close(0u32.into(), b"done");
    }
}
