//! Binary frames: one kind byte, a little-endian u32 length, then the payload.
//!
//! Used between the server and the holder, and on attached API connections.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The largest payload either side accepts.
pub const MAX_PAYLOAD: usize = 16 << 20;

pub const HEADER_LEN: usize = 5;

#[derive(Debug)]
pub struct Frame {
    pub kind: u8,
    pub payload: Vec<u8>,
}

pub fn encode(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.push(kind);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// A frame whose payload starts with a terminal id.
pub fn encode_with_id(kind: u8, id: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + 4 + data.len());
    out.push(kind);
    out.extend_from_slice(&((data.len() + 4) as u32).to_le_bytes());
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(data);
    out
}

/// Splits a payload made by [`encode_with_id`].
pub fn split_id(payload: &[u8]) -> io::Result<(u32, &[u8])> {
    if payload.len() < 4 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too short",
        ));
    }
    let id = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    Ok((id, &payload[4..]))
}

/// Reads one frame. `Ok(None)` means the stream ended cleanly between frames.
pub async fn read<R: AsyncRead + Unpin + ?Sized>(r: &mut R) -> io::Result<Option<Frame>> {
    let mut header = [0u8; HEADER_LEN];
    let mut filled = 0;
    while filled < HEADER_LEN {
        let n = r.read(&mut header[filled..]).await?;
        if n == 0 {
            if filled == 0 {
                return Ok(None);
            }
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        filled += n;
    }
    let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await?;
    Ok(Some(Frame {
        kind: header[0],
        payload,
    }))
}

pub async fn write<W: AsyncWrite + Unpin + ?Sized>(
    w: &mut W,
    kind: u8,
    payload: &[u8],
) -> io::Result<()> {
    w.write_all(&encode(kind, payload)).await?;
    w.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn round_trip() {
        let mut bytes = encode(7, b"hello");
        bytes.extend(encode_with_id(2, 42, b"data"));
        let mut r = bytes.as_slice();
        let a = read(&mut r).await.unwrap().unwrap();
        assert_eq!((a.kind, a.payload.as_slice()), (7, &b"hello"[..]));
        let b = read(&mut r).await.unwrap().unwrap();
        assert_eq!(b.kind, 2);
        assert_eq!(split_id(&b.payload).unwrap(), (42, &b"data"[..]));
        assert!(read(&mut r).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn truncated_frame_is_an_error() {
        let bytes = encode(1, b"hello");
        let mut r = &bytes[..7];
        assert!(read(&mut r).await.is_err());
    }
}
