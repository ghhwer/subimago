//! A 9P2000.L server over [`Vfs`]. Pure bytes in, bytes out: the virtio-9p
//! device hands it one request message and gets one reply message back.
//!
//! Not implemented (answered with an errno): auth, xattrs (`EOPNOTSUPP`),
//! device nodes and fifos via mknod (`EOPNOTSUPP`; the guest uses tmpfs for those).

use crate::tree::*;
use std::collections::HashMap;

pub const MAX_MSIZE: u32 = 256 * 1024;
/// Fids the guest may have at a time: each is memory here, which the quotas do not count. Linux keeps one for every file it has cached,
/// so this is well above the files there is room for (`Quota::max_inodes`).
pub const MAX_FIDS: usize = 1 << 20;
const NOFID: u32 = !0;
const VERSION: &[u8] = b"9P2000.L";

// message types (T; the R reply is T+1)
const TSTATFS: u8 = 8;
const TLOPEN: u8 = 12;
const TLCREATE: u8 = 14;
const TSYMLINK: u8 = 16;
const TMKNOD: u8 = 18;
const TRENAME: u8 = 20;
const TREADLINK: u8 = 22;
const TGETATTR: u8 = 24;
const TSETATTR: u8 = 26;
const TXATTRWALK: u8 = 30;
const TXATTRCREATE: u8 = 32;
const TREADDIR: u8 = 40;
const TFSYNC: u8 = 50;
const TLOCK: u8 = 52;
const TGETLOCK: u8 = 54;
const TLINK: u8 = 70;
const TMKDIR: u8 = 72;
const TRENAMEAT: u8 = 74;
const TUNLINKAT: u8 = 76;
const TVERSION: u8 = 100;
const TAUTH: u8 = 102;
const TATTACH: u8 = 104;
const TFLUSH: u8 = 108;
const TWALK: u8 = 110;
const TREAD: u8 = 116;
const TWRITE: u8 = 118;
const TCLUNK: u8 = 120;
const TREMOVE: u8 = 122;
const RLERROR: u8 = 7;

const O_ACCMODE: u32 = 3;
const O_TRUNC: u32 = 0o1000;
const AT_REMOVEDIR: u32 = 0x200;

struct Rd<'a>(&'a [u8]);

impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> R<&'a [u8]> {
        if self.0.len() < n {
            return Err(EINVAL);
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> R<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> R<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> R<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn str(&mut self) -> R<&'a [u8]> {
        let n = self.take(2)?;
        self.take(u16::from_le_bytes([n[0], n[1]]) as usize)
    }
}

#[derive(Default)]
struct Wr(Vec<u8>);

impl Wr {
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend(v.to_le_bytes());
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend(v.to_le_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend(v.to_le_bytes());
        self
    }
    fn str(&mut self, s: &[u8]) -> &mut Self {
        self.u16(s.len() as u16);
        self.0.extend(s);
        self
    }
    fn qid(&mut self, ty: NodeType, ino: u64) -> &mut Self {
        self.u8(match ty {
            NodeType::Dir => 0x80,
            NodeType::Symlink => 0x02,
            NodeType::File => 0,
        });
        self.u32(0);
        self.u64(ino)
    }
}

struct Fid {
    ino: u64,
    /// Where it was reached from (for the old-style rename/remove).
    link: Option<(u64, Vec<u8>)>,
    /// Open flags, once opened.
    open: Option<u32>,
    uid: u32,
}

/// Totals of what the guest asked of the filesystem.
#[derive(Clone, Copy, Debug, Default)]
pub struct P9Stats {
    pub requests: u64,
    /// File data returned to / accepted from the guest.
    pub read_bytes: u64,
    pub write_bytes: u64,
    /// Times a request had to wait for data that was not downloaded yet.
    pub waits: u64,
}

pub struct P9Server {
    pub stats: P9Stats,
    pub vfs: Vfs,
    fids: HashMap<u32, Fid>,
    msize: u32,
}

impl P9Server {
    pub fn new(vfs: Vfs) -> Self {
        Self { stats: P9Stats::default(), vfs, fids: HashMap::new(), msize: MAX_MSIZE }
    }

    fn qid(&self, w: &mut Wr, ino: u64) -> R<()> {
        w.qid(self.vfs.getattr(ino)?.ty, ino);
        Ok(())
    }

    fn fid(&self, f: u32) -> R<&Fid> {
        self.fids.get(&f).ok_or(EBADF)
    }

    fn bind(&mut self, id: u32, f: Fid) -> R<()> {
        if self.fids.len() >= MAX_FIDS && !self.fids.contains_key(&id) {
            return Err(ENFILE);
        }
        self.vfs.retain(f.ino);
        if let Some(old) = self.fids.insert(id, f) {
            self.vfs.release(old.ino);
        }
        Ok(())
    }

    fn clunk(&mut self, id: u32) -> R<()> {
        let f = self.fids.remove(&id).ok_or(EBADF)?;
        self.vfs.release(f.ino);
        Ok(())
    }

    /// Like [`handle`](Self::handle), but returns `None` when the request needs chunks a lazy
    /// store has not fetched yet. Nothing was changed: fetch [`take_wanted`](Self::take_wanted),
    /// then call again with the same request.
    pub fn try_handle(&mut self, req: &[u8], now: u64) -> Option<Vec<u8>> {
        let reply = self.handle(req, now);
        let parked = reply.len() == 11 && reply[4] == RLERROR && reply[7..11] == (EAGAIN as u32).to_le_bytes() && self.vfs.has_wanted();
        (!parked).then_some(reply)
    }

    /// Chunks the parked request is waiting for.
    pub fn take_wanted(&self) -> Vec<crate::Digest> {
        self.vfs.take_wanted()
    }

    /// Handle one request message (including its 7-byte header) and return the reply.
    /// `now` is guest time in seconds, used for new timestamps. Against a lazy store a
    /// request that must wait comes back as `EAGAIN`; use `try_handle` there.
    pub fn handle(&mut self, req: &[u8], now: u64) -> Vec<u8> {
        self.vfs.now = now;
        let (ty, tag) = if req.len() >= 7 { (req[4], [req[5], req[6]]) } else { (0, [0xff, 0xff]) };
        let res = if req.len() < 7 || u32::from_le_bytes(req[..4].try_into().unwrap()) as usize != req.len() {
            Err(EINVAL)
        } else {
            self.dispatch(ty, &mut Rd(&req[7..]), now)
        };
        // A parked request is retried later: count it as a wait now, and as a request once.
        if matches!(res, Err(e) if e == EAGAIN) && self.vfs.has_wanted() {
            self.stats.waits += 1;
        } else {
            self.stats.requests += 1;
        }
        if let Ok((_, body)) = &res {
            let count = || body.get(..4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()) as u64);
            match ty {
                116 => self.stats.read_bytes += count(),  // Tread -> Rread count
                118 => self.stats.write_bytes += count(), // Twrite -> Rwrite count
                _ => {}
            }
        }
        let (rty, body) = match res {
            Ok(r) => r,
            Err(e) => (RLERROR, Wr::default().u32(e as u32).0.clone()),
        };
        let mut out = Vec::with_capacity(7 + body.len());
        out.extend(((7 + body.len()) as u32).to_le_bytes());
        out.push(rty);
        out.extend(tag);
        out.extend(body);
        out
    }

    fn dispatch(&mut self, ty: u8, r: &mut Rd, now: u64) -> R<(u8, Vec<u8>)> {
        let mut w = Wr::default();
        match ty {
            TVERSION => {
                let msize = r.u32()?;
                let v = r.str()?;
                let ids: Vec<u32> = self.fids.keys().copied().collect();
                for id in ids {
                    let _ = self.clunk(id);
                }
                self.msize = msize.clamp(512, MAX_MSIZE);
                w.u32(self.msize);
                w.str(if v.starts_with(VERSION) { VERSION } else { b"unknown" });
            }
            TAUTH => return Err(ENOSYS),
            TATTACH => {
                let (fid, _afid, _uname, _aname) = (r.u32()?, r.u32()?, r.str()?, r.str()?);
                let uid = r.u32().unwrap_or(0);
                let uid = if uid == NOFID { 0 } else { uid };
                self.bind(fid, Fid { ino: ROOT, link: None, open: None, uid })?;
                self.qid(&mut w, ROOT)?;
            }
            TFLUSH => {
                r.take(2)?; // every request completes synchronously: nothing to cancel
            }
            TWALK => {
                let (fid, newfid, n) = (r.u32()?, r.u32()?, r.take(2).map(|b| u16::from_le_bytes([b[0], b[1]]))? as usize);
                if n > 16 {
                    return Err(EINVAL);
                }
                let start = self.fid(fid)?;
                let (mut cur, mut link, uid) = (start.ino, start.link.clone(), start.uid);
                if start.open.is_some() {
                    return Err(EINVAL);
                }
                if newfid != fid && self.fids.contains_key(&newfid) {
                    return Err(EINVAL);
                }
                let mut qids = Wr::default();
                let mut walked = 0u16;
                for i in 0..n {
                    let name = r.str()?;
                    match self.vfs.lookup(cur, name) {
                        Ok(next) => {
                            link = Some((cur, name.to_vec()));
                            cur = next;
                            qids.qid(self.vfs.getattr(cur)?.ty, cur);
                            walked += 1;
                        }
                        Err(e) if i == 0 => return Err(e),
                        Err(_) => break,
                    }
                }
                if walked as usize == n {
                    self.bind(newfid, Fid { ino: cur, link: if n == 0 { start_link(&self.fids, fid) } else { link }, open: None, uid })?;
                }
                w.u16(walked);
                w.0.extend(qids.0);
            }
            TLOPEN => {
                let (fid, flags) = (r.u32()?, r.u32()?);
                let f = self.fid(fid)?;
                if f.open.is_some() {
                    return Err(EINVAL);
                }
                let ino = f.ino;
                let a = self.vfs.getattr(ino)?;
                let write = flags & O_ACCMODE != 0;
                if a.ty == NodeType::Dir && (write || flags & O_TRUNC != 0) {
                    return Err(EISDIR);
                }
                if write || flags & O_TRUNC != 0 {
                    if a.ty == NodeType::Symlink {
                        return Err(EINVAL);
                    }
                    self.vfs.setattr(ino, &SetAttr::default())?; // EROFS check
                }
                if flags & O_TRUNC != 0 && write {
                    self.vfs.setattr(ino, &SetAttr { size: Some(0), ..Default::default() })?;
                }
                self.fids.get_mut(&fid).unwrap().open = Some(flags);
                w.qid(a.ty, ino).u32(0);
            }
            TLCREATE => {
                let (fid, name, flags, mode, gid) = (r.u32()?, r.str()?, r.u32()?, r.u32()?, r.u32()?);
                let f = self.fid(fid)?;
                if f.open.is_some() {
                    return Err(EINVAL);
                }
                let (dir, uid) = (f.ino, f.uid);
                let ino = self.vfs.create(dir, name, mode, uid, gid)?;
                self.bind(fid, Fid { ino, link: Some((dir, name.to_vec())), open: Some(flags), uid })?;
                w.qid(NodeType::File, ino).u32(0);
            }
            TSYMLINK => {
                let (fid, name, target, gid) = (r.u32()?, r.str()?, r.str()?, r.u32()?);
                let f = self.fid(fid)?;
                let ino = self.vfs.symlink(f.ino, name, target, f.uid, gid)?;
                w.qid(NodeType::Symlink, ino);
            }
            TMKNOD => return Err(EOPNOTSUPP),
            TMKDIR => {
                let (fid, name, mode, gid) = (r.u32()?, r.str()?, r.u32()?, r.u32()?);
                let f = self.fid(fid)?;
                let ino = self.vfs.mkdir(f.ino, name, mode, f.uid, gid)?;
                w.qid(NodeType::Dir, ino);
            }
            TRENAME => {
                let (fid, dfid, name) = (r.u32()?, r.u32()?, r.str()?);
                let (od, on) = self.fid(fid)?.link.clone().ok_or(EINVAL)?;
                let nd = self.fid(dfid)?.ino;
                self.vfs.rename(od, &on, nd, name)?;
                self.fids.get_mut(&fid).unwrap().link = Some((nd, name.to_vec()));
            }
            TRENAMEAT => {
                let (od, on, nd, nn) = (r.u32()?, r.str()?, r.u32()?, r.str()?);
                let (od, nd) = (self.fid(od)?.ino, self.fid(nd)?.ino);
                self.vfs.rename(od, on, nd, nn)?;
            }
            TREADLINK => {
                let t = self.vfs.readlink(self.fid(r.u32()?)?.ino)?;
                w.str(&t);
            }
            TGETATTR => {
                let ino = self.fid(r.u32()?)?.ino;
                let a = self.vfs.getattr(ino)?;
                w.u64(0x7ff).qid(a.ty, ino).u32(a.mode).u32(a.uid).u32(a.gid).u64(a.nlink as u64).u64(0).u64(a.size).u64(4096).u64(a.size.div_ceil(512));
                for t in [a.mtime, a.mtime, a.ctime] {
                    w.u64(t).u64(0);
                }
                w.u64(0).u64(0).u64(0).u64(0);
            }
            TSETATTR => {
                let (fid, valid, mode, uid, gid, size) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?, r.u32()?, r.u64()?);
                let (_asec, _ansec, msec, _mnsec) = (r.u64()?, r.u64()?, r.u64()?, r.u64()?);
                let ino = self.fid(fid)?.ino;
                let a = SetAttr {
                    mode: (valid & 1 != 0).then_some(mode),
                    uid: (valid & 2 != 0).then_some(uid),
                    gid: (valid & 4 != 0).then_some(gid),
                    size: (valid & 8 != 0).then_some(size),
                    atime: None,
                    mtime: if valid & 0x100 != 0 { Some(msec) } else if valid & 0x20 != 0 { Some(now) } else { None },
                };
                self.vfs.setattr(ino, &a)?;
            }
            TXATTRWALK | TXATTRCREATE => return Err(EOPNOTSUPP),
            TREADDIR => {
                let (fid, off, count) = (r.u32()?, r.u64()?, r.u32()?);
                let ino = self.fid(fid)?.ino;
                let budget = (count as usize).min(self.msize as usize - 11);
                let mut data = Vec::new();
                for e in self.vfs.readdir(ino, off, 512)? {
                    let need = 13 + 8 + 1 + 2 + e.name.len();
                    if data.len() + need > budget {
                        break;
                    }
                    let mut d = Wr(std::mem::take(&mut data));
                    d.qid(e.ty, e.ino).u64(e.cookie).u8(match e.ty {
                        NodeType::Dir => 4,
                        NodeType::Symlink => 10,
                        NodeType::File => 8,
                    });
                    d.str(&e.name);
                    data = d.0;
                }
                w.u32(data.len() as u32);
                w.0.extend(data);
            }
            TFSYNC => {
                self.fid(r.u32()?)?;
            }
            TLOCK => {
                self.fid(r.u32()?)?;
                w.u8(0); // P9_LOCK_SUCCESS: single guest, nothing contends
            }
            TGETLOCK => {
                let (fid, _ty, start, len, proc) = (r.u32()?, r.u8()?, r.u64()?, r.u64()?, r.u32()?);
                self.fid(fid)?;
                w.u8(2).u64(start).u64(len).u32(proc).str(b""); // F_UNLCK
            }
            TLINK => {
                let (dfid, fid, name) = (r.u32()?, r.u32()?, r.str()?);
                let (dir, ino) = (self.fid(dfid)?.ino, self.fid(fid)?.ino);
                self.vfs.link(dir, name, ino)?;
            }
            TUNLINKAT => {
                let (dfid, name, flags) = (r.u32()?, r.str()?, r.u32()?);
                let dir = self.fid(dfid)?.ino;
                self.vfs.remove(dir, name, flags & AT_REMOVEDIR != 0)?;
            }
            TSTATFS => {
                self.fid(r.u32()?)?;
                let s = self.vfs.statfs();
                w.u32(0x0102_1997).u32(s.bsize).u64(s.blocks).u64(s.bfree).u64(s.bfree).u64(s.files).u64(s.ffree).u64(0).u32(255);
            }
            TREAD => {
                let (fid, off, count) = (r.u32()?, r.u64()?, r.u32()?);
                let f = self.fid(fid)?;
                if f.open.map_or(true, |fl| fl & O_ACCMODE == 1) {
                    return Err(EBADF);
                }
                let n = (count as usize).min(self.msize as usize - 11);
                let d = self.vfs.read(f.ino, off, n)?;
                w.u32(d.len() as u32);
                w.0.extend(d);
            }
            TWRITE => {
                let (fid, off, count) = (r.u32()?, r.u64()?, r.u32()? as usize);
                let data = r.take(count)?;
                let f = self.fid(fid)?;
                if f.open.map_or(true, |fl| fl & O_ACCMODE == 0) {
                    return Err(EBADF);
                }
                w.u32(self.vfs.write(f.ino, off, data)? as u32);
            }
            TCLUNK => self.clunk(r.u32()?)?,
            TREMOVE => {
                let fid = r.u32()?;
                let link = self.fid(fid)?.link.clone();
                let is_dir = self.vfs.getattr(self.fid(fid)?.ino)?.ty == NodeType::Dir;
                let res = match link {
                    Some((d, n)) => self.vfs.remove(d, &n, is_dir),
                    None => Err(EINVAL),
                };
                self.clunk(fid)?; // Tremove clunks the fid even when it fails
                res?;
            }
            _ => return Err(ENOSYS),
        }
        Ok((ty + 1, w.0))
    }
}

fn start_link(fids: &HashMap<u32, Fid>, fid: u32) -> Option<(u64, Vec<u8>)> {
    fids.get(&fid).and_then(|f| f.link.clone())
}

#[cfg(test)]
mod tests;
