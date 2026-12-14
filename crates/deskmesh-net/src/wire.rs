//! Length-prefixed messages on QUIC streams.

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{NetError, Result};

/// Largest single message. Control messages are tiny; this guards against a
/// broken or hostile peer.
const MAX_MESSAGE: usize = 1024 * 1024;

pub async fn write_msg<T: Serialize>(send: &mut quinn::SendStream, msg: &T) -> Result<()> {
    let body = postcard::to_stdvec(msg).map_err(|e| NetError::Protocol(format!("encode: {e}")))?;
    // The other side closes the connection on a message it can't take.
    if body.len() > MAX_MESSAGE {
        return Err(NetError::Protocol(format!(
            "message of {} bytes is too large",
            body.len()
        )));
    }
    let len = body.len() as u32;
    send.write_all(&len.to_be_bytes()).await.map_err(io_error)?;
    send.write_all(&body).await.map_err(io_error)?;
    Ok(())
}

pub async fn read_msg<T: DeserializeOwned>(recv: &mut quinn::RecvStream) -> Result<T> {
    decode(&read_frame(recv).await?)
}

/// Decodes a message. A newer version's message fails here and can be skipped,
/// because the frame around it was read whole.
pub fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T> {
    postcard::from_bytes(body).map_err(|e| NetError::Protocol(format!("decode: {e}")))
}

pub async fn read_frame(recv: &mut quinn::RecvStream) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    recv.read_exact(&mut len).await.map_err(read_error)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_MESSAGE {
        return Err(NetError::Protocol(format!(
            "message of {len} bytes is too large"
        )));
    }
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body).await.map_err(read_error)?;
    Ok(body)
}

fn io_error(e: quinn::WriteError) -> NetError {
    NetError::Connection(e.to_string())
}

fn read_error(e: quinn::ReadExactError) -> NetError {
    NetError::Connection(e.to_string())
}
