//! Wire format between the gateway, its host and the relay (re-implemented in JS). See docs/RELAY.md.
//!
//! The gateway uses the same frames to talk to whatever hosts it, so a host that
//! has a relay mostly just forwards them.

/// Client -> server: open a stream to `host:port` (payload, UTF-8).
/// Server -> client: stream is connected.
pub const OPEN: u8 = 1;
/// Bytes for / from the stream.
pub const DATA: u8 = 2;
/// Client -> server: half-close (no more data from the guest).
/// Server -> client: the remote side is finished; the stream is gone.
pub const CLOSE: u8 = 3;
/// Server -> client: the stream failed (payload: message); the stream is gone.
pub const ERROR: u8 = 4;
/// Client -> server: abort the stream immediately.
pub const RESET: u8 = 5;
/// Client -> server: resolve the host name in the payload.
/// Server -> client: its addresses, textual, one per line. Failures use `ERROR`.
pub const RESOLVE: u8 = 6;
/// Flow control: the payload (u32 BE) is how many more DATA bytes may be sent
/// towards the sender of this frame on this stream.
pub const WINDOW: u8 = 7;
/// Client -> server: ping the IPv4 address in the payload (text).
/// Server -> client: it answered (empty). No answer, or pings not allowed: `ERROR`.
pub const PING: u8 = 8;
/// Client -> server: open a datagram flow to `ip:port`. It then uses the stream frames,
/// with one datagram per `DATA` and no `WINDOW`: what cannot be taken is dropped.
pub const UDP: u8 = 9;

/// DATA bytes either side may send on a new stream before the first `WINDOW`.
pub const INITIAL_WINDOW: usize = 512 * 1024;

pub const HEADER_LEN: usize = 9;
/// Largest payload either side may put in one frame.
pub const MAX_PAYLOAD: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub stream: u32,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(kind: u8, stream: u32, payload: impl Into<Vec<u8>>) -> Self {
        Self { kind, stream, payload: payload.into() }
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.kind);
        out.extend_from_slice(&self.stream.to_be_bytes());
        out.extend_from_slice(&(self.payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&self.payload);
    }
}

/// Parse a buffer that must contain whole frames and nothing else.
pub fn decode_all(mut buf: &[u8]) -> Result<Vec<Frame>, &'static str> {
    let mut frames = Vec::new();
    while !buf.is_empty() {
        if buf.len() < HEADER_LEN {
            return Err("truncated frame header");
        }
        let kind = buf[0];
        let stream = u32::from_be_bytes(buf[1..5].try_into().unwrap());
        let len = u32::from_be_bytes(buf[5..9].try_into().unwrap()) as usize;
        if len > MAX_PAYLOAD {
            return Err("frame payload too large");
        }
        if buf.len() < HEADER_LEN + len {
            return Err("truncated frame payload");
        }
        frames.push(Frame::new(kind, stream, &buf[HEADER_LEN..HEADER_LEN + len]));
        buf = &buf[HEADER_LEN + len..];
    }
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let fs = vec![Frame::new(OPEN, 7, "example.com:80"), Frame::new(DATA, 7, vec![1, 2, 3]), Frame::new(CLOSE, 7, vec![])];
        let mut buf = Vec::new();
        fs.iter().for_each(|f| f.encode(&mut buf));
        assert_eq!(decode_all(&buf).unwrap(), fs);
    }

    #[test]
    fn rejects_garbage() {
        assert!(decode_all(&[1, 0, 0]).is_err());
        let mut buf = Vec::new();
        Frame::new(DATA, 1, vec![0; 10]).encode(&mut buf);
        buf.truncate(buf.len() - 1);
        assert!(decode_all(&buf).is_err());
        let mut big = vec![DATA, 0, 0, 0, 1];
        big.extend_from_slice(&((MAX_PAYLOAD as u32) + 1).to_be_bytes());
        assert!(decode_all(&big).is_err());
    }
}
