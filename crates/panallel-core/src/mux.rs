//! Several connections to the server over one standard input and output:
//! `panallel-core connect --mux`. An app that reaches a machine through SSH
//! opens one SSH connection to it and carries all its server connections over
//! that one.
//!
//! Frames: a kind byte, the stream number (u32, little-endian), the payload's
//! length (u32, little-endian), then the payload.
//!
//! - `OPEN`, app to core: opens a stream to the server, under a number the app
//!   has not used before. The payload is JSON; `{"start": true}` starts the
//!   server when it is not running. Data sent before the server answers waits.
//! - `DATA`, both ways: bytes of a stream, unchanged.
//! - `CLOSE`, both ways: from the app, ends the stream. The core sends it once
//!   for each stream it was asked to open, when the stream ends for any reason.
//!   When the stream could not be opened, its payload says why:
//!   `{"error": "not-running" | "failed", "message": "..."}`.
//!
//! Frames of other kinds are skipped.

use std::collections::HashMap;
use std::io;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::client::{self, NotRunning};
use crate::paths::Paths;

pub const OPEN: u8 = 1;
pub const DATA: u8 = 2;
pub const CLOSE: u8 = 3;

pub const HEADER_LEN: usize = 9;
/// The largest payload the core accepts.
pub const MAX_PAYLOAD: usize = 1 << 20;
/// The largest payload the core sends.
const CHUNK: usize = 64 * 1024;
/// Frames waiting for standard output, from all streams together.
const OUT_QUEUE: usize = 64;

/// The payload of `OPEN`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct OpenParams {
    /// Start the server when it is not running.
    #[serde(default)]
    pub start: bool,
}

/// The payload of `CLOSE` for a stream that could not be opened.
#[derive(Debug, Serialize, Deserialize)]
pub struct CloseReason {
    /// `not-running` or `failed`.
    pub error: String,
    pub message: String,
}

#[derive(Debug)]
pub struct Frame {
    pub kind: u8,
    pub stream: u32,
    pub payload: Vec<u8>,
}

pub fn encode(kind: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.push(kind);
    out.extend_from_slice(&stream.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Reads one frame; `None` at the end of the input.
pub async fn read<R: AsyncRead + Unpin>(input: &mut R) -> io::Result<Option<Frame>> {
    let mut header = [0u8; HEADER_LEN];
    match input.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let kind = header[0];
    let stream = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
    let len = u32::from_le_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if len > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a frame is too large",
        ));
    }
    let mut payload = vec![0u8; len];
    input.read_exact(&mut payload).await?;
    Ok(Some(Frame {
        kind,
        stream,
        payload,
    }))
}

/// Serves streams over standard input and output until the input ends.
pub async fn serve(paths: &Paths) -> Result<()> {
    let (out, mut queued) = mpsc::channel::<Vec<u8>>(OUT_QUEUE);
    let writer = async move {
        let mut stdout = tokio::io::stdout();
        while let Some(bytes) = queued.recv().await {
            if stdout.write_all(&bytes).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    };
    let reader = async move {
        let mut stdin = BufReader::new(tokio::io::stdin());
        // Each open stream's input. A stream's own task ends it; closing its
        // sender here ends it from the app's side.
        let mut streams: HashMap<u32, mpsc::UnboundedSender<Vec<u8>>> = HashMap::new();
        while let Some(frame) = read(&mut stdin).await? {
            match frame.kind {
                OPEN => {
                    streams.retain(|_, input| !input.is_closed());
                    if streams.contains_key(&frame.stream) {
                        continue;
                    }
                    let params: OpenParams =
                        serde_json::from_slice(&frame.payload).unwrap_or_default();
                    // Unbounded, so that one stream the server is slow to take
                    // bytes from never holds up the others.
                    let (input, receiver) = mpsc::unbounded_channel();
                    streams.insert(frame.stream, input);
                    tokio::spawn(stream(
                        paths.clone(),
                        frame.stream,
                        params.start,
                        receiver,
                        out.clone(),
                    ));
                }
                DATA => {
                    if let Some(input) = streams.get(&frame.stream)
                        && input.send(frame.payload).is_err()
                    {
                        streams.remove(&frame.stream);
                    }
                }
                CLOSE => {
                    streams.remove(&frame.stream);
                }
                _ => {}
            }
        }
        anyhow::Ok(())
    };
    tokio::select! {
        result = reader => result,
        () = writer => Ok(()),
    }
}

/// One stream: a connection to the server, relayed both ways.
async fn stream(
    paths: Paths,
    id: u32,
    start: bool,
    mut input: mpsc::UnboundedReceiver<Vec<u8>>,
    out: mpsc::Sender<Vec<u8>>,
) {
    // Terminals waiting to come back are reason enough to start, as with `connect`.
    let start = start || crate::restore::any(&paths);
    let conn = match client::open(&paths, start).await {
        Ok(conn) => conn,
        Err(e) => {
            let reason = CloseReason {
                error: if e.is::<NotRunning>() {
                    "not-running"
                } else {
                    "failed"
                }
                .to_owned(),
                message: format!("{e:#}"),
            };
            let payload = serde_json::to_vec(&reason).unwrap_or_default();
            let _ = out.send(encode(CLOSE, id, &payload)).await;
            return;
        }
    };
    let (mut from_server, mut to_server) = tokio::io::split(conn);
    let upstream = async {
        while let Some(bytes) = input.recv().await {
            if to_server.write_all(&bytes).await.is_err() || to_server.flush().await.is_err() {
                break;
            }
        }
    };
    let downstream = async {
        let mut buf = vec![0u8; CHUNK];
        loop {
            match from_server.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out.send(encode(DATA, id, &buf[..n])).await.is_err() {
                        break;
                    }
                }
            }
        }
    };
    // Named pipes cannot be half-closed, so a stream ends with either side.
    tokio::select! {
        () = upstream => {}
        () = downstream => {}
    }
    let _ = out.send(encode(CLOSE, id, &[])).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_are_read_back() {
        let mut bytes = encode(OPEN, 7, br#"{"start":true}"#);
        bytes.extend(encode(DATA, 0xfeed_beef, b"hello"));
        bytes.extend(encode(CLOSE, 7, b""));
        let mut input = bytes.as_slice();
        let open = read(&mut input).await.unwrap().unwrap();
        assert_eq!((open.kind, open.stream), (OPEN, 7));
        let params: OpenParams = serde_json::from_slice(&open.payload).unwrap();
        assert!(params.start);
        let data = read(&mut input).await.unwrap().unwrap();
        assert_eq!(
            (data.kind, data.stream, data.payload.as_slice()),
            (DATA, 0xfeed_beef, &b"hello"[..])
        );
        let close = read(&mut input).await.unwrap().unwrap();
        assert_eq!((close.kind, close.payload.len()), (CLOSE, 0));
        assert!(read(&mut input).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn frames_that_are_too_large_are_refused() {
        let mut header = vec![DATA, 1, 0, 0, 0];
        header.extend_from_slice(&((MAX_PAYLOAD + 1) as u32).to_le_bytes());
        assert!(read(&mut header.as_slice()).await.is_err());
    }
}
