//! What travels over the TLS connection. Every frame is `u32 length | u8 kind | payload`,
//! and the length is checked before anything is allocated.

use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_FILE: u64 = 10 * 1024 * 1024 * 1024;
pub const MAX_FILES: usize = 5000;
pub const CHUNK: usize = 128 * 1024;
/// Before two devices trust each other, nothing bigger than this is read.
pub const MAX_CONTROL_UNTRUSTED: usize = 4 * 1024;
pub const MAX_CONTROL_TRUSTED: usize = 4 * 1024 * 1024;

const KIND_MSG: u8 = 0;
const KIND_DATA: u8 = 1;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct FileSpec {
    /// Relative path with `/` separators.
    pub path: String,
    pub size: u64,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Msg {
    /// "You already know my key."
    Resume { name: String, computer: String },
    Welcome { name: String, computer: String },
    NeedPair,
    /// Start of pairing: a commitment to a random value that is revealed later.
    Pair { name: String, computer: String, commit: String },
    PairNonce { nonce: String, name: String, computer: String },
    PairReveal { nonce: String },
    /// The person being asked pressed Accept or Decline.
    PairAnswer { accept: bool },
    /// The person who asked says whether the two codes matched.
    PairConfirm { ok: bool },
    Refused,

    Offer { id: u64, files: Vec<FileSpec> },
    Answer { id: u64, accept: bool, file: u32, offset: u64, reason: Option<String> },
    FileEnd { id: u64, hash: String },
    Done { id: u64, ok: bool, error: Option<String> },
    Cancel { id: u64 },

    Ping,
    Bye,
}

#[derive(Debug)]
pub enum Frame {
    Msg(Msg),
    Data { id: u64, bytes: Vec<u8> },
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, frame: &Frame) -> io::Result<()> {
    match frame {
        Frame::Msg(msg) => {
            let body = serde_json::to_vec(msg).map_err(|_| bad("unencodable message"))?;
            w.write_all(&(body.len() as u32 + 1).to_le_bytes()).await?;
            w.write_all(&[KIND_MSG]).await?;
            w.write_all(&body).await?;
        }
        Frame::Data { id, bytes } => {
            w.write_all(&(bytes.len() as u32 + 9).to_le_bytes()).await?;
            w.write_all(&[KIND_DATA]).await?;
            w.write_all(&id.to_le_bytes()).await?;
            w.write_all(bytes).await?;
        }
    }
    w.flush().await
}

/// `trusted` decides what may be read: an untrusted peer gets small messages only.
/// It is looked at once the header is in, so trust granted while waiting counts.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R, trusted: &AtomicBool) -> io::Result<Frame> {
    let mut head = [0u8; 5];
    r.read_exact(&mut head).await?;
    let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
    let len = len.checked_sub(1).ok_or_else(|| bad("empty frame"))?;
    let trusted = trusted.load(Ordering::SeqCst);
    match head[4] {
        KIND_MSG => {
            let cap = if trusted { MAX_CONTROL_TRUSTED } else { MAX_CONTROL_UNTRUSTED };
            if len > cap {
                return Err(bad("message too large"));
            }
            let mut body = vec![0u8; len];
            r.read_exact(&mut body).await?;
            Ok(Frame::Msg(serde_json::from_slice(&body).map_err(|_| bad("unreadable message"))?))
        }
        KIND_DATA if trusted => {
            if !(8..=8 + CHUNK).contains(&len) {
                return Err(bad("bad data frame"));
            }
            let mut id = [0u8; 8];
            r.read_exact(&mut id).await?;
            let mut bytes = vec![0u8; len - 8];
            r.read_exact(&mut bytes).await?;
            Ok(Frame::Data { id: u64::from_le_bytes(id), bytes })
        }
        _ => Err(bad("unexpected frame")),
    }
}
