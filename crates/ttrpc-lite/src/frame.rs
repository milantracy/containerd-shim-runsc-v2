// Copyright 2026 The gVisor Authors.
// Copyright The containerd Authors.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Message framing (`ttrpc/channel.go`).

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Length of the message header.
pub const HEADER_LEN: usize = 10;
/// Largest payload either side accepts (`messageLengthMax`).
pub const MAX_PAYLOAD: usize = 4 << 20;

/// Request message type.
pub const TYPE_REQUEST: u8 = 0x1;
/// Response message type.
pub const TYPE_RESPONSE: u8 = 0x2;
/// Data message type (streaming).
pub const TYPE_DATA: u8 = 0x3;

/// A message header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// Payload length.
    pub length: u32,
    /// Stream id.
    pub stream_id: u32,
    /// Message type.
    pub msg_type: u8,
    /// Flags.
    pub flags: u8,
}

impl Header {
    fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0..4].copy_from_slice(&self.length.to_be_bytes());
        b[4..8].copy_from_slice(&self.stream_id.to_be_bytes());
        b[8] = self.msg_type;
        b[9] = self.flags;
        b
    }

    fn decode(b: &[u8; HEADER_LEN]) -> Header {
        Header {
            length: u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
            stream_id: u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
            msg_type: b[8],
            flags: b[9],
        }
    }
}

/// The result of reading one message.
pub enum Frame {
    /// A complete message.
    Message(Header, Vec<u8>),
    /// A message whose payload exceeded [`MAX_PAYLOAD`]. The payload was read
    /// and discarded, so the stream stays in sync. The Go implementation
    /// answers such a request with `ResourceExhausted`.
    TooLarge(Header),
}

/// Reads one message. Returns `Ok(None)` on a clean EOF before a header.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Option<Frame>> {
    let mut hb = [0u8; HEADER_LEN];
    // Distinguish EOF at a message boundary from a truncated header.
    let n = r.read(&mut hb).await?;
    if n == 0 {
        return Ok(None);
    }
    if n < HEADER_LEN {
        r.read_exact(&mut hb[n..]).await?;
    }
    let h = Header::decode(&hb);
    let len = h.length as usize;
    if len > MAX_PAYLOAD {
        let mut remaining = len as u64;
        let mut sink = [0u8; 8192];
        while remaining > 0 {
            let want = remaining.min(sink.len() as u64) as usize;
            r.read_exact(&mut sink[..want]).await?;
            remaining -= want as u64;
        }
        return Ok(Some(Frame::TooLarge(h)));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await?;
    Ok(Some(Frame::Message(h, payload)))
}

/// Writes one message. The caller ensures `payload.len() <= MAX_PAYLOAD`.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    stream_id: u32,
    msg_type: u8,
    flags: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let length = u32::try_from(payload.len()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "ttrpc: message too large")
    })?;
    let h = Header {
        length,
        stream_id,
        msg_type,
        flags,
    };
    // One write for header and payload, so concurrent writers serialized by
    // a lock never interleave partial messages.
    let mut buf = Vec::with_capacity(HEADER_LEN + payload.len());
    buf.extend_from_slice(&h.encode());
    buf.extend_from_slice(payload);
    w.write_all(&buf).await?;
    w.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn roundtrip() {
        let (mut a, mut b) = tokio::io::duplex(64);
        tokio::spawn(async move {
            write_frame(&mut a, 3, TYPE_REQUEST, 0, b"hello")
                .await
                .unwrap();
        });
        match read_frame(&mut b).await.unwrap().unwrap() {
            Frame::Message(h, p) => {
                assert_eq!(h.stream_id, 3);
                assert_eq!(h.msg_type, TYPE_REQUEST);
                assert_eq!(p, b"hello");
            }
            Frame::TooLarge(_) => panic!("unexpected"),
        }
        assert!(read_frame(&mut b).await.unwrap().is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn too_large_is_discarded() {
        let (mut a, mut b) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            let h = Header {
                length: (MAX_PAYLOAD + 1) as u32,
                stream_id: 1,
                msg_type: TYPE_REQUEST,
                flags: 0,
            };
            a.write_all(&h.encode()).await.unwrap();
            a.write_all(&vec![0u8; MAX_PAYLOAD + 1]).await.unwrap();
            write_frame(&mut a, 3, TYPE_REQUEST, 0, b"x").await.unwrap();
        });
        assert!(
            matches!(read_frame(&mut b).await.unwrap(), Some(Frame::TooLarge(h)) if h.stream_id == 1)
        );
        assert!(
            matches!(read_frame(&mut b).await.unwrap(), Some(Frame::Message(h, _)) if h.stream_id == 3)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn truncated_header_is_error() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[0, 0, 0]).await.unwrap();
        drop(a);
        assert!(read_frame(&mut b).await.is_err());
    }
}
