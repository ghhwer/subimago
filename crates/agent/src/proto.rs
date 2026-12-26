//! What the host and the agent say to each other on a stream (re-implemented in sdk/guest.js).
//!
//! Each command, terminal or file operation has a stream of its own. On it, both sides send records:
//! `kind: u8, length: u32 BE, payload`. The agent begins with `HELLO`, the host with one of the requests.
//! The host may leave at any time, which ends a command that is still running.

/// The payload of `HELLO`, one byte. Changes when old and new no longer understand each other.
pub const VERSION: u8 = 1;
/// The port the agent listens on, and the one it knocks on at the host when it does.
pub const PORT: u32 = 5000;

// Requests.
/// Run a command. The payload is a list of items, each ending in a zero byte; the first byte says what it is:
/// `a` an argument (the first is the program; none: the user's login shell), `e` NAME=value, `d` the folder,
/// `u` the user, `t` COLSxROWS: give it a terminal of that size.
pub const START: u8 = 1;
/// The request of the same names; the payload is the path. Answered with `STDOUT`..`DONE`, `ENTRY`..`DONE` or `DONE`.
pub const READ: u8 = 2;
pub const LIST: u8 = 3;
/// With everything in it.
pub const REMOVE: u8 = 4;
/// With the folders above it. It may exist.
pub const MKDIR: u8 = 5;
/// The payload is the mode (u32 BE; 0: that of the file it replaces, or 0644) and the path. The content follows as `STDIN`,
/// `END`. The file appears under its name when it is complete.
pub const WRITE: u8 = 6;

// More from the host.
pub const STDIN: u8 = 16;
/// End of `STDIN`.
pub const END: u8 = 17;
/// Columns and rows, u16 BE each.
pub const RESIZE: u8 = 18;
/// The number of a signal (one byte) for the command's process group.
pub const SIGNAL: u8 = 19;

// From the agent.
pub const HELLO: u8 = 32;
pub const STDOUT: u8 = 33;
pub const STDERR: u8 = 34;
/// This many bytes of `STDIN` (u32 BE) are used up. The host keeps at most [`INPUT_WINDOW`] on the way, so that
/// signals get through to a command that does not read.
pub const TAKEN: u8 = 35;
/// The end: exit status (i32 BE) and the signal that ended it, or 0.
pub const EXIT: u8 = 36;
/// The end: it could not be done. The error's name (`ENOENT`), a zero byte, and a message.
pub const FAIL: u8 = 37;
/// The end of a file operation.
pub const DONE: u8 = 38;
/// Something in a folder: type (`f`, `d`, `l` or `?`), mode (u32 BE), size (u64 BE), modification time (seconds, i64 BE),
/// name, zero byte, target of the link.
pub const ENTRY: u8 = 39;

pub const INPUT_WINDOW: usize = 256 * 1024;
/// The most a record's payload may be.
pub const MAX_RECORD: usize = 1 << 20;
/// How much data the agent puts in one.
pub const CHUNK: usize = 32 * 1024;

pub fn record(out: &mut Vec<u8>, kind: u8, payload: &[u8]) {
    out.push(kind);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
}

/// Takes the records out of a stream that arrives in pieces.
#[derive(Default)]
pub struct Records {
    buf: Vec<u8>,
}

impl Records {
    pub fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next whole record, if it is there.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<(u8, Vec<u8>)>, &'static str> {
        if self.buf.len() < 5 {
            return Ok(None);
        }
        let len = u32::from_be_bytes(self.buf[1..5].try_into().unwrap()) as usize;
        if len > MAX_RECORD {
            return Err("a record is too long");
        }
        if self.buf.len() < 5 + len {
            return Ok(None);
        }
        let kind = self.buf[0];
        let payload = self.buf[5..5 + len].to_vec();
        self.buf.drain(..5 + len);
        Ok(Some((kind, payload)))
    }
}

/// The payload of `START`, taken apart.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Start {
    pub args: Vec<Vec<u8>>,
    pub env: Vec<(Vec<u8>, Vec<u8>)>,
    pub cwd: Option<Vec<u8>>,
    pub user: Option<Vec<u8>>,
    /// Columns and rows.
    pub terminal: Option<(u16, u16)>,
}

impl Start {
    pub fn parse(payload: &[u8]) -> Result<Self, &'static str> {
        let mut s = Self::default();
        let Some(items) = payload.strip_suffix(&[0]) else {
            return if payload.is_empty() { Ok(s) } else { Err("an item has no end") };
        };
        for item in items.split(|b| *b == 0) {
            let (&what, value) = item.split_first().ok_or("an empty item")?;
            let value = value.to_vec();
            match what {
                b'a' => s.args.push(value),
                b'e' => {
                    let at = value.iter().position(|b| *b == b'=').filter(|at| *at > 0).ok_or("bad environment")?;
                    s.env.push((value[..at].to_vec(), value[at + 1..].to_vec()));
                }
                b'd' => s.cwd = Some(value),
                b'u' => s.user = Some(value),
                b't' => {
                    let text = String::from_utf8(value).map_err(|_| "bad terminal size")?;
                    let (c, r) = text.split_once('x').ok_or("bad terminal size")?;
                    s.terminal = Some((c.parse().map_err(|_| "bad terminal size")?, r.parse().map_err(|_| "bad terminal size")?));
                }
                _ => return Err("an unknown item"),
            }
        }
        Ok(s)
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut item = |what: u8, value: &[u8]| {
            out.push(what);
            out.extend_from_slice(value);
            out.push(0);
        };
        self.args.iter().for_each(|a| item(b'a', a));
        self.env.iter().for_each(|(k, v)| item(b'e', &[k.as_slice(), b"=", v].concat()));
        self.cwd.iter().for_each(|d| item(b'd', d));
        self.user.iter().for_each(|u| item(b'u', u));
        self.terminal.iter().for_each(|(c, r)| item(b't', format!("{c}x{r}").as_bytes()));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_come_out_whole_however_they_arrive() {
        let mut wire = Vec::new();
        record(&mut wire, STDIN, b"hello");
        record(&mut wire, END, b"");
        let mut r = Records::default();
        let mut got = Vec::new();
        for b in &wire {
            r.feed(&[*b]);
            got.extend(r.next().unwrap());
        }
        assert_eq!(got, [(STDIN, b"hello".to_vec()), (END, vec![])]);
        r.feed(&[STDIN, 0xff, 0, 0, 0]);
        assert!(r.next().is_err());
    }

    #[test]
    fn a_start_request_roundtrips_and_garbage_is_refused() {
        let s = Start {
            args: vec![b"sh".to_vec(), b"-c".to_vec(), b"".to_vec()],
            env: vec![(b"A".to_vec(), b"b=c".to_vec())],
            cwd: Some(b"/tmp".to_vec()),
            user: Some(b"nobody".to_vec()),
            terminal: Some((80, 24)),
        };
        assert_eq!(Start::parse(&s.encode()).unwrap(), s);
        assert_eq!(Start::parse(b"").unwrap(), Start::default());
        for bad in [&b"ash"[..], b"\0", b"t80\0", b"t80x99999\0", b"eA\0", b"e=x\0", b"zz\0"] {
            assert!(Start::parse(bad).is_err(), "{bad:?}");
        }
    }
}
