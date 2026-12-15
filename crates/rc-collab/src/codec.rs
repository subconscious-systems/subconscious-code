//! Length-delimited framing: a `u32` big-endian body length, then that many
//! bytes of JSON. Hand-rolled on `tokio::io` so the crate needs no WebSocket or
//! `futures` dependency subtree.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::protocol::{PeerFrame, MAX_FRAME_BYTES};

/// Write one framed message and flush it.
pub async fn write_frame<W>(writer: &mut W, frame: &PeerFrame) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let body = serde_json::to_vec(frame)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if body.len() as u64 > MAX_FRAME_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame exceeds the maximum size",
        ));
    }
    writer.write_u32(body.len() as u32).await?;
    writer.write_all(&body).await?;
    writer.flush().await
}

/// Read one framed message. `Ok(None)` is a clean end-of-stream at a frame
/// boundary; a truncated frame is an error.
pub async fn read_frame<R>(reader: &mut R) -> io::Result<Option<PeerFrame>>
where
    R: AsyncRead + Unpin,
{
    let len = match reader.read_u32().await {
        Ok(len) => len,
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    };
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame length {len} exceeds the {MAX_FRAME_BYTES}-byte cap"),
        ));
    }
    let mut body = vec![0u8; len as usize];
    reader.read_exact(&mut body).await?;
    let frame = serde_json::from_slice(&body)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Some(frame))
}

/// Constant-time byte comparison, so a token check does not leak length/
/// position through timing.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{NodeId, COLLAB_PROTOCOL_VERSION};

    #[tokio::test]
    async fn frames_round_trip_over_a_duplex() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let frame = PeerFrame::Ping { nonce: 7 };
        write_frame(&mut client, &frame).await.unwrap();
        let got = read_frame(&mut server).await.unwrap().unwrap();
        assert!(matches!(got, PeerFrame::Ping { nonce: 7 }));
    }

    #[tokio::test]
    async fn clean_eof_at_a_boundary_is_none() {
        let (client, mut server) = tokio::io::duplex(64);
        drop(client);
        assert!(read_frame(&mut server).await.unwrap().is_none());
    }

    #[test]
    fn token_compare_is_exact() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
    }

    #[test]
    fn hello_round_trips() {
        let frame = PeerFrame::Hello {
            protocol: COLLAB_PROTOCOL_VERSION,
            token: "t".into(),
            node: NodeId("host".into()),
        };
        let bytes = serde_json::to_vec(&frame).unwrap();
        let back: PeerFrame = serde_json::from_slice(&bytes).unwrap();
        assert!(matches!(back, PeerFrame::Hello { ref node, .. } if node.0 == "host"));
    }
}
