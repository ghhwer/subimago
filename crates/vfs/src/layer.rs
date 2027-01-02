//! Layer manifests, digests and the chunk store. See docs/STORAGE.md.
//!
//! A manifest is canonical text: sorted, one entry per line, names
//! percent-encoded. Its digest is the layer's identity. Layers from a store
//! are untrusted, so `Manifest::decode` validates everything.

use crate::sha256::sha256;
use crate::template::{valid_param, MAX_TEMPLATE};
use std::cell::RefCell;
use std::collections::HashMap;

pub type Digest = [u8; 32];

/// Fixed chunk size written by v1. Readers never assume it (manifests list explicit lengths).
pub const CHUNK_SIZE: usize = 64 * 1024;

pub fn hex(d: &Digest) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn parse_hex(s: &str) -> Option<Digest> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut d = [0u8; 32];
    for (i, o) in d.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(d)
}

/// `H(base, h1, …, hn)`: the identity of a stack. Order matters.
pub fn stack_id(base: &Digest, layers: &[Digest]) -> Digest {
    let mut s = String::from("subimago-stack 1\n");
    for d in std::iter::once(base).chain(layers) {
        s.push_str(&hex(d));
        s.push('\n');
    }
    sha256(s.as_bytes())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// `opaque`: hides everything the layers below hold under this directory.
    Dir { opaque: bool },
    File { size: u64, chunks: Vec<(Digest, u32)> },
    /// A file with placeholders (`size` and `chunks` are the unfilled text), completed at mount with
    /// values the store never sees. See `crate::template`.
    Template { size: u64, chunks: Vec<(Digest, u32)> },
    Symlink(Vec<u8>),
    /// Removes the path (and everything under it) from the layers below.
    Whiteout,
}

impl Kind {
    /// The chunks the store must hold for this entry.
    pub fn chunks(&self) -> &[(Digest, u32)] {
        match self {
            Kind::File { chunks, .. } | Kind::Template { chunks, .. } => chunks,
            _ => &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative, `/`-separated, no leading slash, no `.`/`..`/empty components.
    pub path: Vec<u8>,
    pub kind: Kind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Manifest {
    pub built_on: Option<Digest>,
    pub sealed: bool,
    /// Names of the parameters its templates use, sorted. Whoever mounts the layer must supply them.
    pub params: Vec<String>,
    pub entries: Vec<Entry>,
}

/// Bounds enforced on every manifest read from a store.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_entries: usize,
    pub max_depth: usize,
    pub max_name: usize,
    pub max_path: usize,
    pub max_file: u64,
    pub max_total: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self { max_entries: 500_000, max_depth: 64, max_name: 255, max_path: 4096, max_file: 1 << 32, max_total: 8 << 30 }
    }
}

fn enc(out: &mut String, b: &[u8]) {
    if b.is_empty() {
        out.push('%'); // an empty field must still be a token
        return;
    }
    for &c in b {
        if c.is_ascii_alphanumeric() || b"._-+@,=~/".contains(&c) {
            out.push(c as char);
        } else {
            out.push_str(&format!("%{c:02x}"));
        }
    }
}

fn dec(s: &str) -> Result<Vec<u8>, String> {
    if s == "%" {
        return Ok(Vec::new());
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = s.get(i + 1..i + 3).ok_or("bad escape")?;
            out.push(u8::from_str_radix(h, 16).map_err(|_| "bad escape")?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Ok(out)
}

/// Check one path against the rules above; returns the number of components.
pub fn check_path(p: &[u8], lim: &Limits) -> Result<usize, String> {
    if p.is_empty() || p.len() > lim.max_path {
        return Err("path empty or too long".into());
    }
    let mut n = 0;
    for c in p.split(|&b| b == b'/') {
        if c.is_empty() || c == b"." || c == b".." || c.len() > lim.max_name || c.contains(&0) {
            return Err(format!("bad path component in {:?}", String::from_utf8_lossy(p)));
        }
        n += 1;
    }
    if n > lim.max_depth {
        return Err("path too deep".into());
    }
    Ok(n)
}

impl Manifest {
    pub fn encode(&self) -> Vec<u8> {
        let mut s = String::from("subimago-layer 1\n");
        s.push_str(&format!("built_on {}\n", self.built_on.as_ref().map_or("-".into(), hex)));
        s.push_str(&format!("sealed {}\n", self.sealed as u8));
        for p in &self.params {
            s.push_str(&format!("P {p}\n"));
        }
        for e in &self.entries {
            let tag = match &e.kind {
                Kind::Dir { opaque: false } => "D",
                Kind::Dir { opaque: true } => "O",
                Kind::File { .. } => "F",
                Kind::Template { .. } => "T",
                Kind::Symlink(_) => "L",
                Kind::Whiteout => "W",
            };
            s.push_str(tag);
            s.push(' ');
            enc(&mut s, &e.path);
            if e.kind != Kind::Whiteout {
                s.push_str(&format!(" {:o} {} {} {}", e.mode, e.uid, e.gid, e.mtime));
            }
            match &e.kind {
                Kind::File { size, chunks } | Kind::Template { size, chunks } => {
                    s.push_str(&format!(" {size} "));
                    if chunks.is_empty() {
                        s.push('-');
                    }
                    for (i, (d, l)) in chunks.iter().enumerate() {
                        if i > 0 {
                            s.push(',');
                        }
                        s.push_str(&format!("{}:{l}", hex(d)));
                    }
                }
                Kind::Symlink(t) => {
                    s.push(' ');
                    enc(&mut s, t);
                }
                _ => {}
            }
            s.push('\n');
        }
        s.into_bytes()
    }

    /// Parse and validate. Entries must be strictly sorted by path (so duplicates
    /// are impossible and the encoding is canonical).
    pub fn decode(data: &[u8], lim: &Limits) -> Result<Manifest, String> {
        let text = std::str::from_utf8(data).map_err(|_| "manifest is not UTF-8")?;
        let mut lines = text.split('\n');
        if lines.next() != Some("subimago-layer 1") {
            return Err("not a subimago layer manifest (v1)".into());
        }
        let built_on = match lines.next().and_then(|l| l.strip_prefix("built_on ")) {
            Some("-") => None,
            Some(h) => Some(parse_hex(h).ok_or("bad built_on")?),
            None => return Err("missing built_on".into()),
        };
        let sealed = match lines.next() {
            Some("sealed 0") => false,
            Some("sealed 1") => true,
            _ => return Err("missing sealed".into()),
        };
        let mut m = Manifest { built_on, sealed, ..Default::default() };
        let mut total = 0u64;
        for line in lines {
            if line.is_empty() {
                continue;
            }
            if let Some(p) = line.strip_prefix("P ") {
                if !valid_param(p) || !m.entries.is_empty() || m.params.last().is_some_and(|q| q.as_str() >= p) || m.params.len() >= 256 {
                    return Err("bad parameter declaration".into());
                }
                m.params.push(p.into());
                continue;
            }
            if m.entries.len() >= lim.max_entries {
                return Err("too many entries".into());
            }
            let f: Vec<&str> = line.split(' ').collect();
            let num = |s: &str| s.parse::<u64>().map_err(|_| format!("bad number {s:?}"));
            let path = dec(f.get(1).ok_or("short line")?)?;
            check_path(&path, lim)?;
            let meta = |f: &[&str]| -> Result<(u32, u32, u32, u64), String> {
                if f.len() < 6 {
                    return Err("short line".into());
                }
                Ok((u32::from_str_radix(f[2], 8).map_err(|_| "bad mode")? & 0o7777, num(f[3])? as u32, num(f[4])? as u32, num(f[5])?))
            };
            let (kind, (mode, uid, gid, mtime)) = match f[0] {
                "W" if f.len() == 2 => (Kind::Whiteout, (0, 0, 0, 0)),
                "D" | "O" if f.len() == 6 => (Kind::Dir { opaque: f[0] == "O" }, meta(&f)?),
                "L" if f.len() == 7 => (Kind::Symlink(dec(f[6])?), meta(&f)?),
                "F" | "T" if f.len() == 8 => {
                    let size = num(f[6])?;
                    let mut chunks = Vec::new();
                    let mut sum = 0u64;
                    if f[7] != "-" {
                        for c in f[7].split(',') {
                            let (h, l) = c.split_once(':').ok_or("bad chunk")?;
                            let l = num(l)?;
                            if l == 0 || l > (64 << 20) {
                                return Err("bad chunk length".into());
                            }
                            sum += l;
                            chunks.push((parse_hex(h).ok_or("bad chunk digest")?, l as u32));
                        }
                    }
                    if sum != size || size > lim.max_file {
                        return Err("file size does not match its chunks (or exceeds limit)".into());
                    }
                    total += size;
                    if total > lim.max_total {
                        return Err("layer too large".into());
                    }
                    if f[0] == "T" && size > MAX_TEMPLATE {
                        return Err("template too large".into());
                    }
                    (if f[0] == "T" { Kind::Template { size, chunks } } else { Kind::File { size, chunks } }, meta(&f)?)
                }
                t => return Err(format!("bad entry type {t:?}")),
            };
            // Device nodes cannot be expressed; setuid/setgid are never honoured.
            let mode = mode & !0o6000;
            if let Some(prev) = m.entries.last() {
                if prev.path >= path {
                    return Err("entries not strictly sorted".into());
                }
            }
            m.entries.push(Entry { path, kind, mode, uid, gid, mtime });
        }
        Ok(m)
    }

    pub fn digest(&self) -> Digest {
        sha256(&self.encode())
    }
}

#[derive(Debug)]
pub enum StoreError {
    Missing(Digest),
    Corrupt(Digest),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            StoreError::Missing(d) => write!(f, "blob {} not in store", hex(d)),
            StoreError::Corrupt(d) => write!(f, "blob {} failed verification", hex(d)),
        }
    }
}

/// A content-addressed blob store. Untrusted: callers verify what `get` returns
/// (use [`fetch`]).
pub trait Store {
    fn get(&self, d: &Digest) -> Option<Vec<u8>>;
    fn put(&self, data: &[u8]) -> Digest;
    fn has(&self, d: &Digest) -> bool {
        self.get(d).is_some()
    }
    /// A lazy store may be missing blobs that a host can still fetch asynchronously. The
    /// VFS then parks the guest request and asks for them (see `Vfs::take_wanted`)
    /// instead of failing it with `EIO`.
    fn lazy(&self) -> bool {
        false
    }
}

/// Fetch a blob and check it against its digest. A hostile store can withhold
/// data but not change it.
pub fn fetch(store: &dyn Store, d: &Digest) -> Result<Vec<u8>, StoreError> {
    let data = store.get(d).ok_or(StoreError::Missing(*d))?;
    if &sha256(&data) != d {
        return Err(StoreError::Corrupt(*d));
    }
    Ok(data)
}

#[derive(Default)]
pub struct MemStore(RefCell<HashMap<Digest, Vec<u8>>>, std::cell::Cell<bool>);

impl MemStore {
    /// Treat missing blobs as "not fetched yet" rather than "absent".
    pub fn set_lazy(&self, on: bool) {
        self.1.set(on);
    }
    pub fn len(&self) -> usize {
        self.0.borrow().len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Total size of the blobs held.
    pub fn bytes(&self) -> u64 {
        self.0.borrow().values().map(|v| v.len() as u64).sum()
    }
    /// Every digest held, in no particular order.
    pub fn digests(&self) -> Vec<Digest> {
        self.0.borrow().keys().copied().collect()
    }
    /// Test hook: store arbitrary bytes under an arbitrary digest.
    pub fn put_raw(&self, d: Digest, data: Vec<u8>) {
        self.0.borrow_mut().insert(d, data);
    }
}

impl Store for MemStore {
    fn get(&self, d: &Digest) -> Option<Vec<u8>> {
        self.0.borrow().get(d).cloned()
    }
    fn put(&self, data: &[u8]) -> Digest {
        let d = sha256(data);
        self.0.borrow_mut().entry(d).or_insert_with(|| data.to_vec());
        d
    }
    fn has(&self, d: &Digest) -> bool {
        self.0.borrow().contains_key(d)
    }
    fn lazy(&self) -> bool {
        self.1.get()
    }
}

/// A store in a directory, with a file for each blob, named by its digest.
pub struct DirStore(pub std::path::PathBuf);

impl Store for DirStore {
    fn get(&self, d: &Digest) -> Option<Vec<u8>> {
        std::fs::read(self.0.join(hex(d))).ok()
    }
    fn put(&self, data: &[u8]) -> Digest {
        let d = sha256(data);
        let p = self.0.join(hex(&d));
        if !p.exists() {
            let _ = std::fs::create_dir_all(&self.0);
            let tmp = self.0.join(format!(".tmp-{}", hex(&d)));
            if std::fs::write(&tmp, data).is_ok() {
                let _ = std::fs::rename(tmp, p);
            }
        }
        d
    }
    fn has(&self, d: &Digest) -> bool {
        self.0.join(hex(d)).exists()
    }
}

/// Chunk digests of `data` without storing anything (to compare against a manifest).
pub fn chunk_digests(data: &[u8]) -> Vec<(Digest, u32)> {
    data.chunks(CHUNK_SIZE).map(|c| (sha256(c), c.len() as u32)).collect()
}

/// Split `data` into v1 chunks, store them, return the manifest chunk list.
pub fn chunk_into(store: &dyn Store, data: &[u8]) -> Vec<(Digest, u32)> {
    data.chunks(CHUNK_SIZE).map(|c| (store.put(c), c.len() as u32)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Manifest {
        let st = MemStore::default();
        Manifest {
            built_on: Some(sha256(b"x")),
            sealed: false,
            params: vec!["A".into(), "KEY_2".into()],
            entries: vec![
                Entry { path: b"bin".to_vec(), kind: Kind::Dir { opaque: false }, mode: 0o755, uid: 0, gid: 0, mtime: 5 },
                Entry { path: b"bin/sh".to_vec(), kind: Kind::Symlink(b"busy box".to_vec()), mode: 0o777, uid: 0, gid: 0, mtime: 5 },
                Entry { path: b"bin/weird name\n".to_vec(), kind: Kind::File { size: 3, chunks: chunk_into(&st, b"abc") }, mode: 0o644, uid: 1, gid: 2, mtime: 9 },
                Entry { path: b"etc".to_vec(), kind: Kind::Dir { opaque: true }, mode: 0o755, uid: 0, gid: 0, mtime: 0 },
                Entry { path: b"gone".to_vec(), kind: Kind::Whiteout, mode: 0, uid: 0, gid: 0, mtime: 0 },
                Entry { path: b"tmpl".to_vec(), kind: Kind::Template { size: 3, chunks: chunk_into(&st, b"abc") }, mode: 0o600, uid: 0, gid: 0, mtime: 0 },
                Entry { path: b"zero".to_vec(), kind: Kind::File { size: 0, chunks: vec![] }, mode: 0o600, uid: 0, gid: 0, mtime: 0 },
            ],
        }
    }

    #[test]
    fn manifest_roundtrips_and_is_canonical() {
        let m = sample();
        let bytes = m.encode();
        let back = Manifest::decode(&bytes, &Limits::default()).unwrap();
        assert_eq!(back, m);
        assert_eq!(back.encode(), bytes);
    }

    fn with_line(line: &str) -> Vec<u8> {
        format!("subimago-layer 1\nbuilt_on -\nsealed 0\n{line}\n").into_bytes()
    }

    #[test]
    fn hostile_manifests_are_rejected() {
        let lim = Limits::default();
        let bad = |l: &str| Manifest::decode(&with_line(l), &lim).is_err();
        assert!(bad("D ../etc 755 0 0 0"), "dotdot");
        assert!(bad("D /abs 755 0 0 0"), "absolute");
        assert!(bad("D a//b 755 0 0 0"), "empty component");
        assert!(bad("D a%00b 755 0 0 0"), "NUL in name");
        assert!(bad("F a 644 0 0 0 5 -"), "size/chunk mismatch");
        assert!(bad("F a 644 0 0 0 1 zz:1"), "bad digest");
        assert!(bad("C dev 644 0 0 0"), "device nodes do not exist");
        assert!(bad(&format!("D {} 755 0 0 0", "a".repeat(256))), "long name");
        assert!(bad(&format!("D {} 755 0 0 0", vec!["a"; 65].join("/"))), "deep");
        let two = "D b 755 0 0 0\nD a 755 0 0 0";
        assert!(bad(two), "unsorted");
        assert!(bad("D a 755 0 0 0\nD a 755 0 0 0"), "duplicate");
        assert!(bad("P 1x") && bad("P B\nP A") && bad("P A\nP A") && bad("D a 755 0 0 0\nP A"), "parameter declarations");
        assert!(bad(&format!("T a 644 0 0 0 {0} {1}:{0}", MAX_TEMPLATE + 1, "0".repeat(64))), "large template");
        assert!(Manifest::decode(b"nope", &lim).is_err());
        let small = Limits { max_entries: 1, ..lim };
        assert!(Manifest::decode(&with_line("D a 755 0 0 0\nD b 755 0 0 0"), &small).is_err());
    }

    #[test]
    fn setuid_bits_are_stripped() {
        let m = Manifest::decode(&with_line("F su 6755 0 0 0 0 -"), &Limits::default()).unwrap();
        assert_eq!(m.entries[0].mode, 0o755);
    }

    #[test]
    fn fetch_verifies_digests() {
        let st = MemStore::default();
        let d = st.put(b"hello");
        assert_eq!(fetch(&st, &d).unwrap(), b"hello");
        st.put_raw(d, b"tampered".to_vec());
        assert!(matches!(fetch(&st, &d), Err(StoreError::Corrupt(_))));
        assert!(matches!(fetch(&st, &sha256(b"other")), Err(StoreError::Missing(_))));
    }

    #[test]
    fn stack_id_depends_on_order() {
        let (a, b, c) = (sha256(b"a"), sha256(b"b"), sha256(b"c"));
        assert_ne!(stack_id(&a, &[b, c]), stack_id(&a, &[c, b]));
        assert_ne!(stack_id(&a, &[b]), stack_id(&a, &[]));
    }
}
