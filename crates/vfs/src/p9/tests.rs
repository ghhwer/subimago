use super::*;
use crate::layer::*;
use std::rc::Rc;

struct Client {
    s: P9Server,
    tag: u16,
}

#[derive(Debug)]
struct Reply {
    ty: u8,
    body: Vec<u8>,
}

impl Reply {
    fn ok(&self) -> &[u8] {
        assert_ne!(self.ty, RLERROR, "unexpected error {}", self.errno());
        &self.body
    }
    fn errno(&self) -> i32 {
        assert_eq!(self.ty, RLERROR, "expected an error");
        i32::from_le_bytes(self.body[..4].try_into().unwrap())
    }
}

fn s(x: &str) -> Vec<u8> {
    let mut v = (x.len() as u16).to_le_bytes().to_vec();
    v.extend(x.as_bytes());
    v
}
fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

impl Client {
    fn new() -> Self {
        let st = Rc::new(MemStore::default());
        let base = crate::tree::put_layer(
            &*st,
            vec![
                dir_entry("etc", false),
                file_entry(&*st, "etc/motd", b"hello world", 0o644),
                dir_entry("d", false),
                file_entry(&*st, "d/a", b"A", 0o644),
                file_entry(&*st, "d/b", b"B", 0o644),
            ],
            None,
        );
        let vfs = Vfs::mount(st, &base, &[], Quota::default(), Limits::default()).unwrap();
        let mut c = Client { s: P9Server::new(vfs), tag: 0 };
        let mut b = 262144u32.to_le_bytes().to_vec();
        b.extend(s("9P2000.L"));
        let r = c.call(TVERSION, &b);
        assert_eq!(&r.ok()[4..], &s("9P2000.L")[..]);
        let mut b = u32s(&[0, NOFID]);
        b.extend(s("root"));
        b.extend(s(""));
        b.extend(u32s(&[0]));
        assert_eq!(c.call(TATTACH, &b).ok()[0], 0x80);
        c
    }
    fn call(&mut self, ty: u8, body: &[u8]) -> Reply {
        self.tag = self.tag.wrapping_add(1);
        let mut m = ((7 + body.len()) as u32).to_le_bytes().to_vec();
        m.push(ty);
        m.extend(self.tag.to_le_bytes());
        m.extend(body);
        let r = self.s.handle(&m, 1000);
        assert_eq!(u32::from_le_bytes(r[..4].try_into().unwrap()) as usize, r.len());
        assert_eq!(&r[5..7], &self.tag.to_le_bytes(), "tag echoed");
        Reply { ty: r[4], body: r[7..].to_vec() }
    }
    fn walk(&mut self, from: u32, to: u32, names: &[&str]) -> Reply {
        let mut b = u32s(&[from, to]);
        b.extend((names.len() as u16).to_le_bytes());
        for n in names {
            b.extend(s(n));
        }
        self.call(TWALK, &b)
    }
    fn open(&mut self, fid: u32, flags: u32) -> Reply {
        self.call(TLOPEN, &u32s(&[fid, flags]))
    }
    fn read(&mut self, fid: u32, off: u64, n: u32) -> Vec<u8> {
        let mut b = fid.to_le_bytes().to_vec();
        b.extend(off.to_le_bytes());
        b.extend(n.to_le_bytes());
        let r = self.call(TREAD, &b);
        let r = r.ok();
        let n = u32::from_le_bytes(r[..4].try_into().unwrap()) as usize;
        assert_eq!(r.len(), 4 + n);
        r[4..].to_vec()
    }
    fn write(&mut self, fid: u32, off: u64, data: &[u8]) -> Reply {
        let mut b = fid.to_le_bytes().to_vec();
        b.extend(off.to_le_bytes());
        b.extend((data.len() as u32).to_le_bytes());
        b.extend(data);
        self.call(TWRITE, &b)
    }
    fn names(&mut self, fid: u32) -> Vec<String> {
        let mut out = Vec::new();
        let mut off = 0u64;
        loop {
            let mut b = fid.to_le_bytes().to_vec();
            b.extend(off.to_le_bytes());
            b.extend(200u32.to_le_bytes()); // small, to force paging
            let r = self.call(TREADDIR, &b);
            let r = r.ok();
            let n = u32::from_le_bytes(r[..4].try_into().unwrap()) as usize;
            if n == 0 {
                return out;
            }
            let mut d = &r[4..4 + n];
            while !d.is_empty() {
                off = u64::from_le_bytes(d[13..21].try_into().unwrap());
                let l = u16::from_le_bytes(d[22..24].try_into().unwrap()) as usize;
                out.push(String::from_utf8(d[24..24 + l].to_vec()).unwrap());
                d = &d[24 + l..];
            }
        }
    }
}

#[test]
fn walk_open_read() {
    let mut c = Client::new();
    assert_eq!(c.walk(0, 1, &["etc", "motd"]).ok()[..2], [2, 0]);
    c.open(1, 0).ok();
    assert_eq!(c.read(1, 0, 100), b"hello world");
    assert_eq!(c.read(1, 6, 100), b"world");
    assert_eq!(c.read(1, 50, 100), b"");
    // read before open, write on a read-only open
    c.walk(0, 2, &["etc", "motd"]).ok();
    let mut b = u32s(&[2]);
    b.extend([0u8; 12]);
    assert_eq!(c.call(TREAD, &b).errno(), EBADF);
    assert_eq!(c.write(1, 0, b"x").errno(), EBADF);
}

#[test]
fn walk_errors_and_partial_walks() {
    let mut c = Client::new();
    assert_eq!(c.walk(0, 1, &["nope"]).errno(), ENOENT);
    // partial: first element ok, second missing -> 1 qid, newfid not created
    assert_eq!(c.walk(0, 1, &["etc", "nope"]).ok()[..2], [1, 0]);
    assert_eq!(c.call(TCLUNK, &u32s(&[1])).errno(), EBADF);
    // clone, and walking onto a used fid
    assert_eq!(c.walk(0, 5, &[]).ok()[..2], [0, 0]);
    assert_eq!(c.walk(0, 5, &["etc"]).errno(), EINVAL);
    // ".." at the root stays at the root
    assert_eq!(c.walk(0, 6, &["..", "etc"]).ok()[..2], [2, 0]);
    assert_eq!(c.walk(99, 7, &[]).errno(), EBADF);
}

#[test]
fn create_write_read_and_attrs() {
    let mut c = Client::new();
    c.walk(0, 1, &["d"]).ok();
    let mut b = u32s(&[1]);
    b.extend(s("new"));
    b.extend(u32s(&[2 /*O_RDWR*/, 0o640, 33]));
    c.call(TLCREATE, &b).ok();
    assert_eq!(c.write(1, 0, b"abc").ok(), 3u32.to_le_bytes());
    assert_eq!(c.read(1, 0, 10), b"abc");
    let r = c.call(TGETATTR, &u32s(&[1, 0x7ff]));
    let r = r.ok();
    let (mode, gid, size) = (
        u32::from_le_bytes(r[21..25].try_into().unwrap()),
        u32::from_le_bytes(r[29..33].try_into().unwrap()),
        u64::from_le_bytes(r[49..57].try_into().unwrap()),
    );
    assert_eq!((mode, gid, size), (S_IFREG | 0o640, 33, 3));
    // setattr: truncate + chmod
    let mut b = u32s(&[1, 1 | 8, 0o600, 0, 0]);
    b.extend(1u64.to_le_bytes()); // size
    b.extend([0u8; 32]);
    c.call(TSETATTR, &b).ok();
    assert_eq!(c.read(1, 0, 10), b"a");
    // appears in the listing
    c.walk(0, 2, &["d"]).ok();
    c.open(2, 0).ok();
    assert_eq!(c.names(2), [".", "..", "a", "b", "new"]);
}

#[test]
fn open_with_trunc() {
    let mut c = Client::new();
    c.walk(0, 1, &["etc", "motd"]).ok();
    c.open(1, 2 | O_TRUNC).ok();
    assert_eq!(c.read(1, 0, 10), b"");
}

#[test]
fn mkdir_symlink_readlink_link_rename_unlink() {
    let mut c = Client::new();
    c.walk(0, 1, &["d"]).ok();
    let mut b = u32s(&[1]);
    b.extend(s("sub"));
    b.extend(u32s(&[0o755, 0]));
    assert_eq!(c.call(TMKDIR, &b).ok()[0], 0x80);
    let mut b = u32s(&[1]);
    b.extend(s("ln"));
    b.extend(s("a"));
    b.extend(u32s(&[0]));
    assert_eq!(c.call(TSYMLINK, &b).ok()[0], 0x02);
    c.walk(1, 2, &["ln"]).ok();
    let r = c.call(TREADLINK, &u32s(&[2]));
    assert_eq!(r.ok(), s("a"));
    // hard link d/a as d/hl
    c.walk(1, 3, &["a"]).ok();
    let mut b = u32s(&[1, 3]);
    b.extend(s("hl"));
    c.call(TLINK, &b).ok();
    // renameat d/hl -> d/sub/hl2
    c.walk(1, 4, &["sub"]).ok();
    let mut b = u32s(&[1]);
    b.extend(s("hl"));
    b.extend(u32s(&[4]));
    b.extend(s("hl2"));
    c.call(TRENAMEAT, &b).ok();
    c.walk(0, 5, &["d", "sub", "hl2"]).ok();
    c.open(5, 0).ok();
    assert_eq!(c.read(5, 0, 5), b"A");
    // unlinkat: file, then non-empty dir fails, then rmdir after emptying
    let mut b = u32s(&[4]);
    b.extend(s("hl2"));
    b.extend(u32s(&[0]));
    c.call(TUNLINKAT, &b).ok();
    assert_eq!(c.read(5, 0, 5), b"A", "open fid keeps working after unlink");
    let mut b = u32s(&[0]);
    b.extend(s("d"));
    b.extend(u32s(&[AT_REMOVEDIR]));
    assert_eq!(c.call(TUNLINKAT, &b).errno(), ENOTEMPTY);
}

#[test]
fn old_style_rename_and_remove() {
    let mut c = Client::new();
    c.walk(0, 1, &["d", "a"]).ok();
    c.walk(0, 2, &["etc"]).ok();
    let mut b = u32s(&[1, 2]);
    b.extend(s("moved"));
    c.call(TRENAME, &b).ok();
    c.walk(0, 3, &["etc", "moved"]).ok();
    assert_eq!(c.walk(0, 4, &["d", "a"]).ok()[..2], [1, 0], "partial walk: d only");
    c.call(TREMOVE, &u32s(&[3])).ok();
    assert_eq!(c.walk(0, 8, &["etc", "moved"]).ok()[..2], [1, 0], "partial walk: etc only");
    assert_eq!(c.call(TCLUNK, &u32s(&[3])).errno(), EBADF, "remove clunks the fid");
}

#[test]
fn statfs_and_misc() {
    let mut c = Client::new();
    let r = c.call(TSTATFS, &u32s(&[0]));
    assert_eq!(u32::from_le_bytes(r.ok()[..4].try_into().unwrap()), 0x0102_1997);
    assert_eq!(c.call(TXATTRWALK, &u32s(&[0, 1])).errno(), EOPNOTSUPP);
    assert_eq!(c.call(TMKNOD, &[0; 30]).errno(), EOPNOTSUPP);
    assert_eq!(c.call(TAUTH, &[0; 30]).errno(), ENOSYS);
    assert_eq!(c.call(250, &[]).errno(), ENOSYS);
    c.call(TFSYNC, &u32s(&[0])).ok();
    c.call(TFLUSH, &[0, 0]).ok();
}

#[test]
fn malformed_messages_get_errors_not_panics() {
    let mut c = Client::new();
    assert_eq!(c.call(TWALK, &[1, 2, 3]).errno(), EINVAL, "truncated body");
    assert_eq!(c.s.handle(&[1, 2], 0)[4], RLERROR);
    let mut bad_len = vec![50, 0, 0, 0, TCLUNK, 1, 0];
    bad_len.extend(u32s(&[0]));
    assert_eq!(c.s.handle(&bad_len, 0)[4], RLERROR, "size field disagrees with the message");
    // name length pointing past the end
    let mut b = u32s(&[0, 9]);
    b.extend(1u16.to_le_bytes());
    b.extend(60000u16.to_le_bytes());
    assert_eq!(c.call(TWALK, &b).errno(), EINVAL);
    // write whose count exceeds the payload
    let mut b = u32s(&[0]);
    b.extend(0u64.to_le_bytes());
    b.extend(1000u32.to_le_bytes());
    assert_eq!(c.call(TWRITE, &b).errno(), EINVAL);
}

#[test]
fn readdir_on_a_file_and_open_a_dir_for_write() {
    let mut c = Client::new();
    c.walk(0, 1, &["etc", "motd"]).ok();
    let mut b = u32s(&[1]);
    b.extend([0u8; 8]);
    b.extend(100u32.to_le_bytes());
    assert_eq!(c.call(TREADDIR, &b).errno(), ENOTDIR);
    c.walk(0, 2, &["etc"]).ok();
    assert_eq!(c.open(2, 2).errno(), EISDIR);
}

#[test]
fn version_resets_fids() {
    let mut c = Client::new();
    c.walk(0, 1, &["etc"]).ok();
    let mut b = 8192u32.to_le_bytes().to_vec();
    b.extend(s("9P2000.L"));
    c.call(TVERSION, &b).ok();
    assert_eq!(c.walk(0, 2, &[]).errno(), EBADF, "fids are gone");
    assert_eq!(c.s.msize, 8192);
}

#[test]
fn lazy_requests_park_and_retry_with_the_same_bytes() {
    let full = Rc::new(MemStore::default());
    let data = vec![7u8; 100_000];
    let base = crate::tree::put_layer(&*full, vec![file_entry(&*full, "f", &data, 0o644)], None);
    let lazy = Rc::new(MemStore::default());
    lazy.put(&full.get(&base).unwrap());
    lazy.set_lazy(true);
    let mut s = P9Server::new(Vfs::mount(lazy.clone(), &base, &[], Quota::default(), Limits::default()).unwrap());
    let msg = |ty: u8, tag: u16, body: &[u8]| {
        let mut m = ((7 + body.len()) as u32).to_le_bytes().to_vec();
        m.push(ty);
        m.extend(tag.to_le_bytes());
        m.extend(body);
        m
    };
    let mut b = u32s(&[0, NOFID]);
    b.extend(s_("root"));
    b.extend(s_(""));
    b.extend(u32s(&[0]));
    assert!(s.try_handle(&msg(TATTACH, 1, &b), 0).is_some());
    let mut w = u32s(&[0, 1]);
    w.extend(1u16.to_le_bytes());
    w.extend(s_("f"));
    assert!(s.try_handle(&msg(TWALK, 2, &w), 0).is_some(), "walking needs no data");
    assert!(s.try_handle(&msg(TLOPEN, 3, &u32s(&[1, 0])), 0).is_some());
    let mut r = u32s(&[1]);
    r.extend(0u64.to_le_bytes());
    r.extend(10u32.to_le_bytes());
    let req = msg(TREAD, 4, &r);
    assert!(s.try_handle(&req, 0).is_none(), "parked");
    for d in s.take_wanted() {
        lazy.put(&full.get(&d).unwrap());
    }
    let reply = s.try_handle(&req, 0).expect("completes after fetch");
    assert_eq!(reply[4], TREAD + 1);
    assert_eq!(&reply[11..], &[7u8; 10]);
}

fn s_(x: &str) -> Vec<u8> {
    s(x)
}

#[test]
fn fids_are_limited() {
    let mut c = Client::new();
    // The one of the root is there.
    for fid in 1..MAX_FIDS as u32 {
        c.walk(0, fid, &[]).ok();
    }
    let more = MAX_FIDS as u32;
    assert_eq!(c.walk(0, more, &[]).errno(), ENFILE);
    assert_eq!(c.walk(0, more, &["etc"]).errno(), ENFILE);
    // Those there are still work, also where one takes the place of another, and a clunk makes room.
    c.walk(1, 1, &["etc"]).ok();
    c.call(TCLUNK, &u32s(&[2])).ok();
    c.walk(0, more, &[]).ok();
}
