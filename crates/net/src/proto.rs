//! Wire format between the gateway, its host and the relay (re-implemented in sdk/relay-client.js). docs/RELAY.md
//! says what each kind of frame means, which depends on who sends it, and what its payload is.
//!
//! The gateway uses the same frames to talk to whatever hosts it, so a host that
//! has a relay mostly just forwards them.

pub const OPEN: u8 = 1;
pub const DATA: u8 = 2;
/// From the client a half-close, after which data may still come. From the server the stream is gone, as with `ERROR`.
pub const CLOSE: u8 = 3;
pub const ERROR: u8 = 4;
pub const RESET: u8 = 5;
pub const RESOLVE: u8 = 6;
pub const WINDOW: u8 = 7;
pub const PING: u8 = 8;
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
