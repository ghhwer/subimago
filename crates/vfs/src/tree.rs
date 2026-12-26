//! The guest-visible filesystem: base + read-only layers flattened at mount
//! time into an inode tree, mutated in place by the guest (copy-up is implicit:
//! file data starts as references to chunks and becomes owned on first write).
//! `commit` diffs the tree against what was mounted and emits a new layer.
//!
//! Errors are Linux errno values, ready for 9P's `Rlerror`.

use crate::layer::*;
use crate::template::{params_of, render, Params, MAX_RENDERED, MAX_TEMPLATE};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

pub const EPERM: i32 = 1;
pub const ENOENT: i32 = 2;
pub const EIO: i32 = 5;
/// "Try again once the wanted chunks have arrived": only ever returned by a lazy store.
pub const EAGAIN: i32 = 11;
pub const EBADF: i32 = 9;
pub const EEXIST: i32 = 17;
pub const EXDEV: i32 = 18;
pub const ENOTDIR: i32 = 20;
pub const EISDIR: i32 = 21;
pub const EINVAL: i32 = 22;
pub const EFBIG: i32 = 27;
pub const ENOSPC: i32 = 28;
pub const EROFS: i32 = 30;
pub const EMLINK: i32 = 31;
pub const ERANGE: i32 = 34;
pub const ENAMETOOLONG: i32 = 36;
pub const ENOSYS: i32 = 38;
pub const ENOTEMPTY: i32 = 39;
pub const EOPNOTSUPP: i32 = 95;

pub type R<T> = Result<T, i32>;

pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;

pub const ROOT: u64 = 1;
pub const MAX_LAYERS: usize = 8;

#[derive(Debug, Clone, Copy)]
pub struct Quota {
    /// Bytes of file data the guest may hold in the writable layer.
    pub max_upper_bytes: u64,
    pub max_file: u64,
    pub max_inodes: usize,
}

impl Default for Quota {
    fn default() -> Self {
        Self::with_space(256)
    }
}

impl Quota {
    /// Room for `mib` MiB of file data, in one file or many.
    pub fn with_space(mib: u64) -> Self {
        let bytes = mib.saturating_mul(1 << 20);
        Self { max_upper_bytes: bytes, max_file: bytes, max_inodes: 400_000 }
    }
}

enum FileData {
    Chunks { size: u64, chunks: Vec<(Digest, u32)> },
    Owned(Vec<u8>),
    /// A filled-in template. Never goes to the store: a commit sees the template it came from.
    Rendered { data: Rc<Vec<u8>>, size: u64, chunks: Vec<(Digest, u32)> },
}

enum NodeKind {
    Dir { children: BTreeMap<Vec<u8>, u64>, parent: u64 },
    File(FileData),
    Symlink(Vec<u8>),
}

struct Node {
    kind: NodeKind,
    mode: u32,
    uid: u32,
    gid: u32,
    mtime: u64,
    ctime: u64,
    nlink: u32,
    ro: bool,
    /// Started as a filled-in template: whatever became of it since, it is never committed.
    secret: bool,
    refs: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeType {
    Dir,
    File,
    Symlink,
}

#[derive(Debug, Clone, Copy)]
pub struct Attr {
    pub ino: u64,
    pub ty: NodeType,
    /// Full `st_mode` (type bits included).
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub mtime: u64,
    pub ctime: u64,
}

#[derive(Default, Clone, Copy)]
pub struct SetAttr {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub size: Option<u64>,
    pub atime: Option<u64>,
    pub mtime: Option<u64>,
}

pub struct DirEntry {
    /// Resume cookie: pass as `start` to continue after this entry.
    pub cookie: u64,
    pub name: Vec<u8>,
    pub ino: u64,
    pub ty: NodeType,
}

pub struct StatFs {
    pub bsize: u32,
    pub blocks: u64,
    pub bfree: u64,
    pub files: u64,
    pub ffree: u64,
}

pub struct Vfs {
    nodes: Vec<Option<Node>>,
    free: Vec<usize>,
    store: Rc<dyn Store>,
    /// What was mounted (or last committed): the baseline `commit` diffs against.
    lower: BTreeMap<Vec<u8>, Entry>,
    base: Digest,
    layers: Vec<Digest>,
    cache: RefCell<HashMap<Digest, Rc<Vec<u8>>>>,
    /// Chunks a lazy store did not have, in request order, for the host to fetch.
    wanted: RefCell<Vec<Digest>>,
    /// Chunks the host gave up on: reads of them fail with `EIO`.
    failed: HashSet<Digest>,
    upper_bytes: u64,
    live: usize,
    /// What the templates were filled in with, to recognise it at commit.
    params: Params,
    /// Filled-in templates by path, between `mount` and `build`.
    rendered: HashMap<Vec<u8>, Rc<Vec<u8>>>,
    pub quota: Quota,
    pub limits: Limits,
    /// Seconds, set by the caller (guest time) before operations.
    pub now: u64,
}


fn remove_descendants(map: &mut BTreeMap<Vec<u8>, Entry>, path: &[u8]) {
    let mut prefix = path.to_vec();
    prefix.push(b'/');
    let doomed: Vec<Vec<u8>> = map.range(prefix.clone()..).take_while(|(k, _)| k.starts_with(&prefix)).map(|(k, _)| k.clone()).collect();
    for k in doomed {
        map.remove(&k);
    }
}

/// Apply one layer's entries onto a flattened path map (OCI whiteout semantics).
pub(crate) fn apply_layer(map: &mut BTreeMap<Vec<u8>, Entry>, m: &Manifest) -> Result<(), String> {
    for e in &m.entries {
        if matches!(e.kind, Kind::Whiteout) {
            if map.remove(&e.path).is_some() {
                remove_descendants(map, &e.path);
            }
            continue;
        }
        if let Some(i) = e.path.iter().rposition(|&b| b == b'/') {
            match map.get(&e.path[..i]) {
                Some(Entry { kind: Kind::Dir { .. }, .. }) => {}
                _ => return Err(format!("{:?} has no parent directory", String::from_utf8_lossy(&e.path))),
            }
        }
        match &e.kind {
            Kind::Dir { opaque: true } => remove_descendants(map, &e.path),
            Kind::Dir { opaque: false } => {
                if !matches!(map.get(&e.path), Some(Entry { kind: Kind::Dir { .. }, .. })) {
                    remove_descendants(map, &e.path);
                }
            }
            _ => remove_descendants(map, &e.path),
        }
        map.insert(e.path.clone(), Entry { kind: match &e.kind { Kind::Dir { .. } => Kind::Dir { opaque: false }, k => k.clone() }, ..e.clone() });
    }
    Ok(())
}

/// A file with placeholders to put in a layer: its path (no leading `/`), mode and unfilled text.
pub struct TemplateFile {
    pub path: Vec<u8>,
    pub mode: u32,
    pub text: Vec<u8>,
}

/// Whether `path` is somewhere under `dir`.
fn inside(path: &[u8], dir: &[u8]) -> bool {
    path.strip_prefix(dir).is_some_and(|r| r.first() == Some(&b'/'))
}

/// Add a template to a layer's entries, and the directories on the way to it that `cur`, the tree the layer
/// leads to, does not have.
fn add_template(store: &dyn Store, entries: &mut BTreeMap<Vec<u8>, Entry>, cur: &BTreeMap<Vec<u8>, Entry>, t: &TemplateFile) {
    let entry = |path: &[u8], kind, mode| Entry { path: path.to_vec(), kind, mode, uid: 0, gid: 0, mtime: 0 };
    for (i, _) in t.path.iter().enumerate().filter(|(_, &b)| b == b'/') {
        let dir = &t.path[..i];
        let old = entries.get(dir).map(|e| &e.kind);
        if !cur.contains_key(dir) && !matches!(old, Some(Kind::Dir { .. })) {
            // A directory deleted and made again must not show what the layers below have in it.
            let opaque = matches!(old, Some(Kind::Whiteout));
            entries.insert(dir.to_vec(), entry(dir, Kind::Dir { opaque }, 0o755));
        }
    }
    let kind = Kind::Template { size: t.text.len() as u64, chunks: chunk_into(store, &t.text) };
    entries.insert(t.path.clone(), entry(&t.path, kind, t.mode & 0o1777));
}

fn valid_name(name: &[u8]) -> R<()> {
    if name.is_empty() || name.contains(&b'/') || name.contains(&0) {
        return Err(EINVAL);
    }
    if name.len() > 255 {
        return Err(ENAMETOOLONG);
    }
    Ok(())
}

impl Vfs {
    /// Mount `base` plus up to [`MAX_LAYERS`] layers (bottom to top). Every manifest
    /// is verified against its digest and validated; nothing is trusted.
    pub fn mount(store: Rc<dyn Store>, base: &Digest, layers: &[Digest], quota: Quota, limits: Limits) -> Result<Vfs, String> {
        Self::mount_with(store, base, layers, Params::default(), quota, limits)
    }

    /// [`Vfs::mount`] for a stack with templates: `params` must have a value for every parameter the
    /// layers declare, and no others. The templates' chunks must be in the store already, even a lazy one.
    pub fn mount_with(store: Rc<dyn Store>, base: &Digest, layers: &[Digest], params: Params, quota: Quota, limits: Limits) -> Result<Vfs, String> {
        if layers.len() > MAX_LAYERS {
            return Err(format!("too many layers (max {MAX_LAYERS})"));
        }
        let mut map = BTreeMap::new();
        let mut declared = HashSet::new();
        let mut rendered = HashMap::new();
        let mut room = MAX_RENDERED;
        for d in std::iter::once(base).chain(layers) {
            let bytes = fetch(&*store, d).map_err(|e| e.to_string())?;
            let m = Manifest::decode(&bytes, &limits).map_err(|e| format!("layer {}: {e}", hex(d)))?;
            if m.sealed {
                return Err(format!("layer {} is sealed; sealed layers are not supported yet", hex(d)));
            }
            let missing: Vec<&str> = m.params.iter().map(|p| p.as_str()).filter(|p| !params.has(p)).collect();
            if !missing.is_empty() {
                return Err(format!("layer {} needs a value for: {}", hex(d), missing.join(", ")));
            }
            for e in &m.entries {
                if let Kind::Template { chunks, .. } = &e.kind {
                    let bad = |why: String| format!("layer {}: template {:?}: {why}", hex(d), String::from_utf8_lossy(&e.path));
                    let mut text = Vec::new();
                    for (c, len) in chunks {
                        let data = fetch(&*store, c).map_err(|e| bad(e.to_string()))?;
                        if data.len() != *len as usize {
                            return Err(bad("a chunk has the wrong length".into()));
                        }
                        text.extend(data);
                    }
                    let data = render(&text, &m.params, &params, room).map_err(bad)?;
                    room -= data.len();
                    rendered.insert(e.path.clone(), Rc::new(data));
                }
            }
            apply_layer(&mut map, &m).map_err(|e| format!("layer {}: {e}", hex(d)))?;
            declared.extend(m.params);
            if map.len() > limits.max_entries {
                return Err("too many entries after merging layers".into());
            }
        }
        if let Some(p) = params.names().find(|p| !declared.contains(*p)) {
            return Err(format!("no layer has a parameter {p}"));
        }
        let mut v = Vfs {
            nodes: Vec::new(),
            free: Vec::new(),
            store,
            lower: BTreeMap::new(),
            base: *base,
            layers: layers.to_vec(),
            cache: RefCell::default(),
            wanted: RefCell::default(),
            failed: HashSet::new(),
            upper_bytes: 0,
            live: 0,
            params,
            rendered,
            quota,
            limits,
            now: 0,
        };
        v.build(map)?;
        Ok(v)
    }

    /// [`Vfs::mount_with`], with one more layer on top that counts as changes made since: a commit covers it
    /// too, and is built on `base` and `layers` only.
    pub fn mount_draft(store: Rc<dyn Store>, base: &Digest, layers: &[Digest], draft: &Digest, params: Params, quota: Quota, limits: Limits) -> Result<Vfs, String> {
        let below = Self::mount_with(store.clone(), base, layers, params.clone(), quota, limits)?;
        let mut v = Self::mount_with(store, base, &[layers, &[*draft]].concat(), params, quota, limits)?;
        v.lower = below.lower;
        v.layers.pop();
        Ok(v)
    }

    /// An empty filesystem, for tests and tooling (nothing to commit against).
    pub fn empty(store: Rc<dyn Store>) -> Vfs {
        let base = store.put(&Manifest::default().encode());
        Vfs::mount(store, &base, &[], Quota::default(), Limits::default()).unwrap()
    }

    fn build(&mut self, map: BTreeMap<Vec<u8>, Entry>) -> Result<(), String> {
        self.nodes.clear();
        self.free.clear();
        self.live = 0;
        self.upper_bytes = 0;
        let root = Node { kind: NodeKind::Dir { children: BTreeMap::new(), parent: ROOT }, mode: 0o755, uid: 0, gid: 0, mtime: 0, ctime: 0, nlink: 1, ro: false, secret: false, refs: 0 };
        self.nodes.push(Some(root));
        self.live = 1;
        let mut dirs: HashMap<Vec<u8>, u64> = HashMap::new();
        for (path, e) in &map {
            let (pp, name) = match path.iter().rposition(|&b| b == b'/') {
                Some(i) => (&path[..i], &path[i + 1..]),
                None => (&path[..0], &path[..]),
            };
            let parent = if pp.is_empty() { ROOT } else { *dirs.get(pp).ok_or("missing parent")? };
            let kind = match &e.kind {
                Kind::Dir { .. } => NodeKind::Dir { children: BTreeMap::new(), parent },
                Kind::File { size, chunks } => NodeKind::File(FileData::Chunks { size: *size, chunks: chunks.clone() }),
                Kind::Template { size, chunks } => {
                    let data = self.rendered.get(path).ok_or("template not filled in")?.clone();
                    NodeKind::File(FileData::Rendered { data, size: *size, chunks: chunks.clone() })
                }
                Kind::Symlink(t) => NodeKind::Symlink(t.clone()),
                Kind::Whiteout => continue,
            };
            let is_dir = matches!(kind, NodeKind::Dir { .. });
            let secret = matches!(kind, NodeKind::File(FileData::Rendered { .. }));
            let ino = self.alloc(Node { kind, mode: e.mode, uid: e.uid, gid: e.gid, mtime: e.mtime, ctime: e.mtime, nlink: 1, ro: false, secret, refs: 0 }).map_err(|_| "too many inodes")?;
            if is_dir {
                dirs.insert(path.clone(), ino);
            }
            if let Some(NodeKind::Dir { children, .. }) = self.nodes[parent as usize - 1].as_mut().map(|n| &mut n.kind) {
                children.insert(name.to_vec(), ino);
            }
        }
        // Root metadata comes from an explicit "" entry if a layer had one; v1 manifests cannot, so defaults stand.
        self.lower = map;
        self.rendered.clear();
        Ok(())
    }

    /// Digest of the stack (base + layers committed or mounted so far).
    pub fn stack_id(&self) -> Digest {
        stack_id(&self.base, &self.layers)
    }

    pub fn layers(&self) -> (&Digest, &[Digest]) {
        (&self.base, &self.layers)
    }

    pub fn upper_bytes(&self) -> u64 {
        self.upper_bytes
    }

    fn alloc(&mut self, n: Node) -> R<u64> {
        if self.live >= self.quota.max_inodes {
            return Err(ENOSPC);
        }
        self.live += 1;
        let i = match self.free.pop() {
            Some(i) => {
                self.nodes[i] = Some(n);
                i
            }
            None => {
                self.nodes.push(Some(n));
                self.nodes.len() - 1
            }
        };
        Ok(i as u64 + 1)
    }

    fn node(&self, ino: u64) -> R<&Node> {
        self.nodes.get((ino as usize).wrapping_sub(1)).and_then(|n| n.as_ref()).ok_or(ENOENT)
    }

    fn node_mut(&mut self, ino: u64) -> R<&mut Node> {
        self.nodes.get_mut((ino as usize).wrapping_sub(1)).and_then(|n| n.as_mut()).ok_or(ENOENT)
    }

    fn maybe_free(&mut self, ino: u64) {
        if ino == ROOT {
            return;
        }
        let i = ino as usize - 1;
        if let Some(n) = &self.nodes[i] {
            if n.nlink == 0 && n.refs == 0 {
                if let NodeKind::File(FileData::Owned(d)) = &n.kind {
                    self.upper_bytes -= d.len() as u64;
                }
                self.nodes[i] = None;
                self.free.push(i);
                self.live -= 1;
            }
        }
    }

    /// A fid points at this inode: keep it alive even if unlinked.
    pub fn retain(&mut self, ino: u64) {
        if let Ok(n) = self.node_mut(ino) {
            n.refs += 1;
        }
    }

    pub fn release(&mut self, ino: u64) {
        if let Ok(n) = self.node_mut(ino) {
            n.refs = n.refs.saturating_sub(1);
        }
        self.maybe_free(ino);
    }

    /// Make a subtree permanently read-only (`EROFS` on any change).
    pub fn mark_readonly(&mut self, path: &str) -> R<()> {
        let mut ino = ROOT;
        for c in path.split('/').filter(|c| !c.is_empty()) {
            ino = self.lookup(ino, c.as_bytes())?;
        }
        let mut stack = vec![ino];
        while let Some(i) = stack.pop() {
            let n = self.node_mut(i)?;
            n.ro = true;
            if let NodeKind::Dir { children, .. } = &n.kind {
                stack.extend(children.values());
            }
        }
        Ok(())
    }

    fn writable(&self, ino: u64) -> R<()> {
        if self.node(ino)?.ro { Err(EROFS) } else { Ok(()) }
    }

    pub fn lookup(&self, dir: u64, name: &[u8]) -> R<u64> {
        match &self.node(dir)?.kind {
            NodeKind::Dir { children, parent } => match name {
                b"." => Ok(dir),
                b".." => Ok(*parent),
                _ => children.get(name).copied().ok_or(ENOENT),
            },
            _ => Err(ENOTDIR),
        }
    }

    pub fn getattr(&self, ino: u64) -> R<Attr> {
        let n = self.node(ino)?;
        let (ty, tbits, size, nlink) = match &n.kind {
            NodeKind::Dir { children, .. } => {
                let sub = children.values().filter(|&&c| matches!(self.node(c).map(|n| &n.kind), Ok(NodeKind::Dir { .. }))).count();
                (NodeType::Dir, S_IFDIR, children.len() as u64 * 32, 2 + sub as u32)
            }
            NodeKind::File(FileData::Chunks { size, .. }) => (NodeType::File, S_IFREG, *size, n.nlink),
            NodeKind::File(FileData::Owned(d)) => (NodeType::File, S_IFREG, d.len() as u64, n.nlink),
            NodeKind::File(FileData::Rendered { data, .. }) => (NodeType::File, S_IFREG, data.len() as u64, n.nlink),
            NodeKind::Symlink(t) => (NodeType::Symlink, S_IFLNK, t.len() as u64, n.nlink),
        };
        Ok(Attr { ino, ty, mode: tbits | n.mode, nlink, uid: n.uid, gid: n.gid, size, mtime: n.mtime, ctime: n.ctime })
    }

    /// `start`: 0 for the beginning, else the cookie of the last entry already seen.
    /// Cookies 1 and 2 are `.` and `..`.
    pub fn readdir(&self, ino: u64, start: u64, max: usize) -> R<Vec<DirEntry>> {
        let NodeKind::Dir { children, parent } = &self.node(ino)?.kind else { return Err(ENOTDIR) };
        let mut out = Vec::new();
        if start < 1 && out.len() < max {
            out.push(DirEntry { cookie: 1, name: b".".to_vec(), ino, ty: NodeType::Dir });
        }
        if start < 2 && out.len() < max {
            out.push(DirEntry { cookie: 2, name: b"..".to_vec(), ino: *parent, ty: NodeType::Dir });
        }
        let skip = start.saturating_sub(2) as usize;
        for (i, (name, &c)) in children.iter().enumerate().skip(skip) {
            if out.len() >= max {
                break;
            }
            let ty = match self.node(c)?.kind {
                NodeKind::Dir { .. } => NodeType::Dir,
                NodeKind::File(_) => NodeType::File,
                NodeKind::Symlink(_) => NodeType::Symlink,
            };
            out.push(DirEntry { cookie: i as u64 + 3, name: name.clone(), ino: c, ty });
        }
        Ok(out)
    }

    pub fn readlink(&self, ino: u64) -> R<Vec<u8>> {
        match &self.node(ino)?.kind {
            NodeKind::Symlink(t) => Ok(t.clone()),
            _ => Err(EINVAL),
        }
    }

    pub fn statfs(&self) -> StatFs {
        const B: u64 = 4096;
        StatFs {
            bsize: B as u32,
            blocks: self.quota.max_upper_bytes / B,
            bfree: self.quota.max_upper_bytes.saturating_sub(self.upper_bytes) / B,
            files: self.quota.max_inodes as u64,
            ffree: (self.quota.max_inodes - self.live) as u64,
        }
    }

    /// Depth and byte length of the path of directory `dir`, to enforce the same
    /// limits a committed manifest will be validated against.
    fn path_cost(&self, dir: u64) -> R<(usize, usize)> {
        let (mut depth, mut len, mut cur) = (0, 0, dir);
        while cur != ROOT {
            let NodeKind::Dir { parent, .. } = &self.node(cur)?.kind else { return Err(ENOTDIR) };
            let p = *parent;
            let NodeKind::Dir { children, .. } = &self.node(p)?.kind else { return Err(EIO) };
            let name = children.iter().find(|(_, &c)| c == cur).map(|(n, _)| n.len()).unwrap_or(0);
            depth += 1;
            len += name + 1;
            cur = p;
        }
        Ok((depth, len))
    }

    fn add_child(&mut self, dir: u64, name: &[u8], node: Node) -> R<u64> {
        valid_name(name)?;
        if name == b"." || name == b".." {
            return Err(EEXIST);
        }
        match &self.node(dir)?.kind {
            NodeKind::Dir { children, .. } => {
                if children.contains_key(name) {
                    return Err(EEXIST);
                }
            }
            _ => return Err(ENOTDIR),
        }
        self.writable(dir)?;
        let (depth, len) = self.path_cost(dir)?;
        if depth + 1 > self.limits.max_depth || len + name.len() > self.limits.max_path {
            return Err(ENAMETOOLONG);
        }
        let is_dir = matches!(node.kind, NodeKind::Dir { .. });
        let mut node = node;
        node.ro = false;
        if let NodeKind::Dir { parent, .. } = &mut node.kind {
            *parent = dir;
        }
        let ino = self.alloc(node)?;
        let now = self.now;
        let d = self.node_mut(dir)?;
        if let NodeKind::Dir { children, .. } = &mut d.kind {
            children.insert(name.to_vec(), ino);
        }
        d.mtime = now;
        d.ctime = now;
        let _ = is_dir;
        Ok(ino)
    }

    fn fresh(&self, kind: NodeKind, mode: u32, uid: u32, gid: u32) -> Node {
        Node { kind, mode: mode & 0o1777, uid, gid, mtime: self.now, ctime: self.now, nlink: 1, ro: false, secret: false, refs: 0 }
    }

    pub fn create(&mut self, dir: u64, name: &[u8], mode: u32, uid: u32, gid: u32) -> R<u64> {
        let n = self.fresh(NodeKind::File(FileData::Owned(Vec::new())), mode, uid, gid);
        self.add_child(dir, name, n)
    }

    pub fn mkdir(&mut self, dir: u64, name: &[u8], mode: u32, uid: u32, gid: u32) -> R<u64> {
        let n = self.fresh(NodeKind::Dir { children: BTreeMap::new(), parent: dir }, mode, uid, gid);
        self.add_child(dir, name, n)
    }

    pub fn symlink(&mut self, dir: u64, name: &[u8], target: &[u8], uid: u32, gid: u32) -> R<u64> {
        if target.is_empty() || target.len() > 4096 {
            return Err(EINVAL);
        }
        let n = self.fresh(NodeKind::Symlink(target.to_vec()), 0o777, uid, gid);
        self.add_child(dir, name, n)
    }

    pub fn link(&mut self, dir: u64, name: &[u8], target: u64) -> R<()> {
        let t = self.node(target)?;
        if matches!(t.kind, NodeKind::Dir { .. }) {
            return Err(EPERM);
        }
        if t.ro {
            return Err(EROFS);
        }
        if t.nlink >= 1000 {
            return Err(EMLINK);
        }
        valid_name(name)?;
        let d = self.node(dir)?;
        let NodeKind::Dir { children, .. } = &d.kind else { return Err(ENOTDIR) };
        if children.contains_key(name) {
            return Err(EEXIST);
        }
        self.writable(dir)?;
        let now = self.now;
        let t = self.node_mut(target)?;
        t.nlink += 1;
        t.ctime = now;
        let d = self.node_mut(dir)?;
        if let NodeKind::Dir { children, .. } = &mut d.kind {
            children.insert(name.to_vec(), target);
        }
        d.mtime = now;
        Ok(())
    }

    /// Remove a name. `dir_wanted`: true for rmdir, false for unlink.
    pub fn remove(&mut self, dir: u64, name: &[u8], dir_wanted: bool) -> R<()> {
        let child = self.lookup(dir, name)?;
        if name == b"." || name == b".." {
            return Err(EINVAL);
        }
        self.writable(dir)?;
        let c = self.node(child)?;
        match (&c.kind, dir_wanted) {
            (NodeKind::Dir { children, .. }, true) if !children.is_empty() => return Err(ENOTEMPTY),
            (NodeKind::Dir { .. }, false) => return Err(EISDIR),
            (NodeKind::Dir { .. }, true) => {}
            (_, true) => return Err(ENOTDIR),
            _ => {}
        }
        if c.ro {
            return Err(EROFS);
        }
        let now = self.now;
        let d = self.node_mut(dir)?;
        if let NodeKind::Dir { children, .. } = &mut d.kind {
            children.remove(name);
        }
        d.mtime = now;
        d.ctime = now;
        let c = self.node_mut(child)?;
        c.nlink = c.nlink.saturating_sub(1);
        c.ctime = now;
        if matches!(c.kind, NodeKind::Dir { .. }) {
            c.nlink = 0;
        }
        self.maybe_free(child);
        Ok(())
    }

    pub fn rename(&mut self, od: u64, on: &[u8], nd: u64, nn: &[u8]) -> R<()> {
        let src = self.lookup(od, on)?;
        if on == b"." || on == b".." || nn == b"." || nn == b".." {
            return Err(EINVAL);
        }
        valid_name(nn)?;
        if !matches!(self.node(nd)?.kind, NodeKind::Dir { .. }) {
            return Err(ENOTDIR);
        }
        self.writable(od)?;
        self.writable(nd)?;
        if self.node(src)?.ro {
            return Err(EROFS);
        }
        let src_is_dir = matches!(self.node(src)?.kind, NodeKind::Dir { .. });
        let dst = match self.lookup(nd, nn) {
            Ok(d) => Some(d),
            Err(ENOENT) => None,
            Err(e) => return Err(e),
        };
        if dst == Some(src) {
            return Ok(());
        }
        if src_is_dir {
            // A directory cannot move into its own subtree.
            let mut cur = nd;
            loop {
                if cur == src {
                    return Err(EINVAL);
                }
                if cur == ROOT {
                    break;
                }
                let NodeKind::Dir { parent, .. } = &self.node(cur)?.kind else { return Err(ENOTDIR) };
                cur = *parent;
            }
            let (depth, len) = self.path_cost(nd)?;
            if depth + 1 > self.limits.max_depth || len + nn.len() > self.limits.max_path {
                return Err(ENAMETOOLONG);
            }
        }
        if let Some(d) = dst {
            let dn = self.node(d)?;
            match (&dn.kind, src_is_dir) {
                (NodeKind::Dir { children, .. }, true) if !children.is_empty() => return Err(ENOTEMPTY),
                (NodeKind::Dir { .. }, false) => return Err(EISDIR),
                (NodeKind::Dir { .. }, true) => {}
                (_, true) => return Err(ENOTDIR),
                _ => {}
            }
            if dn.ro {
                return Err(EROFS);
            }
        }
        let now = self.now;
        if let Some(d) = dst {
            let dn = self.node_mut(d)?;
            dn.nlink = if matches!(dn.kind, NodeKind::Dir { .. }) { 0 } else { dn.nlink.saturating_sub(1) };
        }
        if let NodeKind::Dir { children, .. } = &mut self.node_mut(od)?.kind {
            children.remove(on);
        }
        if let NodeKind::Dir { children, .. } = &mut self.node_mut(nd)?.kind {
            children.insert(nn.to_vec(), src);
        }
        for d in [od, nd] {
            let n = self.node_mut(d)?;
            n.mtime = now;
            n.ctime = now;
        }
        let s = self.node_mut(src)?;
        s.ctime = now;
        if let NodeKind::Dir { parent, .. } = &mut s.kind {
            *parent = nd;
        }
        if let Some(d) = dst {
            self.maybe_free(d);
        }
        Ok(())
    }

    pub fn setattr(&mut self, ino: u64, a: &SetAttr) -> R<()> {
        self.writable(ino)?;
        if let Some(size) = a.size {
            self.truncate(ino, size)?;
        }
        let now = self.now;
        let n = self.node_mut(ino)?;
        if let Some(m) = a.mode {
            n.mode = m & 0o1777; // setuid/setgid are never honoured (see STORAGE.md)
        }
        if let Some(u) = a.uid {
            n.uid = u;
        }
        if let Some(g) = a.gid {
            n.gid = g;
        }
        if let Some(t) = a.mtime {
            n.mtime = t;
        }
        n.ctime = now;
        Ok(())
    }

    /// Chunks the guest is blocked on (drained). Fetch them into the store, then retry.
    pub fn take_wanted(&self) -> Vec<Digest> {
        std::mem::take(&mut *self.wanted.borrow_mut())
    }

    pub fn has_wanted(&self) -> bool {
        !self.wanted.borrow().is_empty()
    }

    /// The host could not get this chunk: reads that need it now fail with `EIO`.
    pub fn fail_chunk(&mut self, d: Digest) {
        self.failed.insert(d);
    }

    fn present(&self, d: &Digest) -> bool {
        self.cache.borrow().contains_key(d) || self.store.has(d)
    }

    /// With a lazy store, check every chunk `[off, off+len)` needs is here. If not, queue
    /// the missing ones (plus a little readahead) and return `EAGAIN`.
    fn ensure(&self, chunks: &[(Digest, u32)], off: u64, len: usize) -> R<()> {
        if !self.store.lazy() {
            return Ok(());
        }
        const AHEAD: usize = 3;
        let (mut pos, end) = (0u64, off + len as u64);
        let mut missing = false;
        let mut last = None;
        for (i, (d, l)) in chunks.iter().enumerate() {
            let (cs, ce) = (pos, pos + *l as u64);
            pos = ce;
            if ce <= off {
                continue;
            }
            if cs >= end {
                break;
            }
            last = Some(i);
            if self.failed.contains(d) {
                return Err(EIO);
            }
            if !self.present(d) {
                missing = true;
                self.want(*d);
            }
        }
        if missing {
            // Sequential reads are the common case: ask for the next few chunks in the same round trip.
            for (d, _) in chunks.iter().skip(last.map_or(0, |i| i + 1)).take(AHEAD) {
                if !self.failed.contains(d) && !self.present(d) {
                    self.want(*d);
                }
            }
            return Err(EAGAIN);
        }
        Ok(())
    }

    fn want(&self, d: Digest) {
        let mut w = self.wanted.borrow_mut();
        if !w.contains(&d) {
            w.push(d);
        }
    }

    fn chunk(&self, d: &Digest, len: u32) -> R<Rc<Vec<u8>>> {
        if let Some(c) = self.cache.borrow().get(d) {
            return Ok(c.clone());
        }
        let data = fetch(&*self.store, d).map_err(|_| EIO)?;
        if data.len() != len as usize {
            return Err(EIO);
        }
        let rc = Rc::new(data);
        let mut cache = self.cache.borrow_mut();
        if cache.len() >= 256 {
            cache.clear();
        }
        cache.insert(*d, rc.clone());
        Ok(rc)
    }

    fn read_chunks(&self, chunks: &[(Digest, u32)], off: u64, len: usize, out: &mut Vec<u8>) -> R<()> {
        self.ensure(chunks, off, len)?;
        let (mut pos, end) = (0u64, off + len as u64);
        for (d, l) in chunks {
            let (cs, ce) = (pos, pos + *l as u64);
            pos = ce;
            if ce <= off {
                continue;
            }
            if cs >= end {
                break;
            }
            let c = self.chunk(d, *l)?;
            out.extend_from_slice(&c[(off.max(cs) - cs) as usize..(end.min(ce) - cs) as usize]);
        }
        Ok(())
    }

    pub fn read(&self, ino: u64, off: u64, len: usize) -> R<Vec<u8>> {
        match &self.node(ino)?.kind {
            NodeKind::File(FileData::Owned(d)) => {
                let s = (off as usize).min(d.len());
                Ok(d[s..(s + len).min(d.len())].to_vec())
            }
            NodeKind::File(FileData::Rendered { data, .. }) => {
                let s = (off as usize).min(data.len());
                Ok(data[s..(s + len).min(data.len())].to_vec())
            }
            NodeKind::File(FileData::Chunks { size, chunks }) => {
                let mut out = Vec::new();
                if off < *size {
                    self.read_chunks(chunks, off, len.min((*size - off) as usize), &mut out)?;
                }
                Ok(out)
            }
            NodeKind::Dir { .. } => Err(EISDIR),
            _ => Err(EINVAL),
        }
    }

    /// Make a file's data owned (copy-up) so it can be changed in place.
    fn own(&mut self, ino: u64) -> R<()> {
        if let NodeKind::File(FileData::Rendered { data, .. }) = &self.node(ino)?.kind {
            let data = data.to_vec();
            if self.upper_bytes + data.len() as u64 > self.quota.max_upper_bytes {
                return Err(ENOSPC);
            }
            self.upper_bytes += data.len() as u64;
            self.node_mut(ino)?.kind = NodeKind::File(FileData::Owned(data));
            return Ok(());
        }
        let (size, chunks) = match &self.node(ino)?.kind {
            NodeKind::File(FileData::Chunks { size, chunks }) => (*size, chunks.clone()),
            NodeKind::File(_) => return Ok(()),
            NodeKind::Dir { .. } => return Err(EISDIR),
            _ => return Err(EINVAL),
        };
        if self.upper_bytes + size > self.quota.max_upper_bytes {
            return Err(ENOSPC);
        }
        let mut data = Vec::with_capacity(size as usize);
        self.read_chunks(&chunks, 0, size as usize, &mut data)?;
        self.upper_bytes += size;
        self.node_mut(ino)?.kind = NodeKind::File(FileData::Owned(data));
        Ok(())
    }

    fn truncate(&mut self, ino: u64, size: u64) -> R<()> {
        match &self.node(ino)?.kind {
            NodeKind::File(FileData::Chunks { size: cur, .. }) if *cur == size => return Ok(()),
            NodeKind::File(FileData::Chunks { .. }) if size == 0 => {
                self.node_mut(ino)?.kind = NodeKind::File(FileData::Owned(Vec::new()));
            }
            NodeKind::File(_) => self.own(ino)?,
            NodeKind::Dir { .. } => return Err(EISDIR),
            _ => return Err(EINVAL),
        }
        if size > self.quota.max_file {
            return Err(EFBIG);
        }
        let cur = match &self.node(ino)?.kind {
            NodeKind::File(FileData::Owned(d)) => d.len() as u64,
            _ => unreachable!(),
        };
        if size > cur && self.upper_bytes + (size - cur) > self.quota.max_upper_bytes {
            return Err(ENOSPC);
        }
        let now = self.now;
        let n = self.node_mut(ino)?;
        if let NodeKind::File(FileData::Owned(d)) = &mut n.kind {
            d.resize(size as usize, 0);
        }
        n.mtime = now;
        n.ctime = now;
        self.upper_bytes = self.upper_bytes - cur + size;
        Ok(())
    }

    pub fn write(&mut self, ino: u64, off: u64, data: &[u8]) -> R<usize> {
        self.writable(ino)?;
        match self.node(ino)?.kind {
            NodeKind::File(_) => {}
            NodeKind::Dir { .. } => return Err(EISDIR),
            _ => return Err(EINVAL),
        }
        let end = off.checked_add(data.len() as u64).ok_or(EFBIG)?;
        if end > self.quota.max_file {
            return Err(EFBIG);
        }
        self.own(ino)?;
        let cur = match &self.node(ino)?.kind {
            NodeKind::File(FileData::Owned(d)) => d.len() as u64,
            _ => unreachable!(),
        };
        let grow = end.saturating_sub(cur);
        if self.upper_bytes + grow > self.quota.max_upper_bytes {
            return Err(ENOSPC);
        }
        let now = self.now;
        let n = self.node_mut(ino)?;
        if let NodeKind::File(FileData::Owned(d)) = &mut n.kind {
            if end as usize > d.len() {
                d.resize(end as usize, 0);
            }
            d[off as usize..end as usize].copy_from_slice(data);
        }
        n.mtime = now;
        n.ctime = now;
        self.upper_bytes += grow;
        Ok(data.len())
    }

    // ---- commit ----

    /// Chunk every owned file into the store and turn it back into chunk references
    /// (the data now lives in the store, not in memory).
    fn chunkify(&mut self) {
        for i in 0..self.nodes.len() {
            let Some(n) = self.nodes[i].as_mut() else { continue };
            if n.nlink == 0 {
                continue; // deleted but still open: not part of the commit, and nobody checked what is in it
            }
            if let NodeKind::File(FileData::Owned(d)) = &n.kind {
                let chunks = chunk_into(&*self.store, d);
                self.upper_bytes -= d.len() as u64;
                n.kind = NodeKind::File(FileData::Chunks { size: d.len() as u64, chunks });
            }
        }
    }

    /// `hash_owned`: chunk (hash only, store nothing) files still held in memory, for a preview.
    fn flatten(&self, hash_owned: bool) -> BTreeMap<Vec<u8>, Entry> {
        let mut out = BTreeMap::new();
        let mut stack: Vec<(u64, Vec<u8>)> = vec![(ROOT, Vec::new())];
        while let Some((dir, prefix)) = stack.pop() {
            let Ok(Node { kind: NodeKind::Dir { children, .. }, .. }) = self.node(dir) else { continue };
            for (name, &c) in children {
                let mut path = prefix.clone();
                if !path.is_empty() {
                    path.push(b'/');
                }
                path.extend(name);
                let Ok(n) = self.node(c) else { continue };
                let kind = match &n.kind {
                    NodeKind::Dir { .. } => {
                        stack.push((c, path.clone()));
                        Kind::Dir { opaque: false }
                    }
                    NodeKind::File(FileData::Chunks { size, chunks }) => Kind::File { size: *size, chunks: chunks.clone() },
                    NodeKind::File(FileData::Owned(d)) => {
                        assert!(hash_owned, "chunkify first");
                        Kind::File { size: d.len() as u64, chunks: chunk_digests(d) }
                    }
                    NodeKind::File(FileData::Rendered { size, chunks, .. }) => Kind::Template { size: *size, chunks: chunks.clone() },
                    NodeKind::Symlink(t) => Kind::Symlink(t.clone()),
                };
                out.insert(path.clone(), Entry { path, kind, mode: n.mode & 0o1777, uid: n.uid, gid: n.gid, mtime: n.mtime });
            }
        }
        out
    }

    /// The entries a commit would write, given the current tree.
    fn diff(&self, cur: &BTreeMap<Vec<u8>, Entry>) -> Vec<Entry> {
        let mut entries = Vec::new();
        for (p, e) in cur {
            let same = match self.lower.get(p) {
                Some(l) => match (&l.kind, &e.kind) {
                    (Kind::Dir { .. }, Kind::Dir { .. }) => (l.mode, l.uid, l.gid) == (e.mode, e.uid, e.gid),
                    _ => l == e,
                },
                None => false,
            };
            if !same {
                entries.push(e.clone());
            }
        }
        for p in self.lower.keys() {
            if cur.contains_key(p) {
                continue;
            }
            // Covered by an ancestor's whiteout, or by an ancestor that changed type.
            let covered = match p.iter().rposition(|&b| b == b'/') {
                None => false,
                Some(i) => !matches!(cur.get(&p[..i]), Some(Entry { kind: Kind::Dir { .. }, .. })),
            };
            if !covered {
                entries.push(Entry { path: p.clone(), kind: Kind::Whiteout, mode: 0, uid: 0, gid: 0, mtime: 0 });
            }
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        entries
    }

    /// What a commit would contain right now, without committing: `(A|M|D, path, size)`.
    /// `A` added, `M` modified (content, mode, owner, type), `D` deleted.
    pub fn changes(&self) -> Vec<(char, Vec<u8>, u64)> {
        let cur = self.flatten(true);
        self.diff(&cur)
            .into_iter()
            .map(|e| {
                let size = if let Kind::File { size, .. } = &e.kind { *size } else { 0 };
                let tag = match (&e.kind, self.lower.contains_key(&e.path)) {
                    (Kind::Whiteout, _) => 'D',
                    (_, true) => 'M',
                    (_, false) => 'A',
                };
                (tag, e.path, size)
            })
            .collect()
    }

    /// Paths that keep a commit from happening, because it would put a parameter's value in the store:
    /// a template the guest changed, moved or replaced (deleting one is fine), and any changed file, link
    /// or name that contains a value as it is. A value the guest encoded or split is not recognised.
    pub fn commit_blockers(&self) -> Vec<Vec<u8>> {
        if self.params.names().next().is_none() {
            return Vec::new(); // nothing was filled in
        }
        let cur = self.flatten(true);
        let mut out = Vec::new();
        for e in self.diff(&cur) {
            if e.kind == Kind::Whiteout {
                continue;
            }
            let node = e.path.split(|&b| b == b'/').try_fold(ROOT, |d, c| self.lookup(d, c)).and_then(|i| self.node(i));
            let leaks = self.params.found_in(&e.path)
                || matches!(self.lower.get(&e.path), Some(Entry { kind: Kind::Template { .. }, .. }))
                || node.map_or(true, |n| {
                    n.secret
                        || match &n.kind {
                            NodeKind::File(FileData::Owned(d)) => self.params.found_in(d),
                            NodeKind::Symlink(t) => self.params.found_in(t),
                            _ => false,
                        }
                });
            if leaks {
                out.push(e.path);
            }
        }
        out
    }

    /// What to tell a person about a failed [`Vfs::commit`].
    pub fn commit_error(&self, errno: i32) -> String {
        let blockers = self.commit_blockers();
        if errno != EPERM || blockers.is_empty() {
            return format!("commit failed (errno {errno})");
        }
        let show = |p: &Vec<u8>| if self.params.found_in(p) { "(a path that contains a value)".into() } else { format!("/{}", String::from_utf8_lossy(p).escape_debug()) };
        let paths: Vec<String> = blockers.iter().map(show).collect();
        format!("commit refused, nothing was saved: these files come from a template or contain a parameter's value: {}", paths.join(", "))
    }

    /// Serialize everything the guest changed since mount (or the last commit) as a
    /// new layer in `store`. Returns its manifest digest, or `None` if nothing changed.
    /// The Vfs then treats the new layer as part of its stack. `EPERM`: see [`Vfs::commit_blockers`].
    pub fn commit(&mut self) -> R<Option<Digest>> {
        self.commit_layer(&[], Vec::new())
    }

    /// Commit, with `templates` added to the layer. They replace what the guest has at their paths, and
    /// this tree does not show them: mount the result to see them (which takes values for their parameters).
    pub fn commit_with(&mut self, templates: &[TemplateFile]) -> Result<Option<Digest>, String> {
        let params = self.check_templates(templates)?;
        self.commit_layer(templates, params).map_err(|e| self.commit_error(e))
    }

    /// Whether `commit_with` could add these to the tree as it is now. Returns the parameters they use, sorted.
    pub fn check_templates(&self, templates: &[TemplateFile]) -> Result<Vec<String>, String> {
        let mut params = std::collections::BTreeSet::new();
        for (i, t) in templates.iter().enumerate() {
            let bad = |why: &str| Err(format!("template /{}: {why}", String::from_utf8_lossy(&t.path).escape_debug()));
            if t.text.len() as u64 > MAX_TEMPLATE {
                return bad("too large");
            }
            let names = params_of(&t.text).or_else(|e| bad(&e))?;
            if names.is_empty() {
                return bad("it has no {{subimago:NAME}} placeholder");
            }
            if self.params.found_in(&t.text) || self.params.found_in(&t.path) {
                return Err("a template contains the value of a parameter".into());
            }
            if templates[..i].iter().any(|o| o.path == t.path || inside(&o.path, &t.path) || inside(&t.path, &o.path)) {
                return bad("another template has this path, or one above or below it");
            }
            let mut dir = ROOT;
            let mut parts = t.path.split(|&b| b == b'/').peekable();
            while let Some(name) = parts.next() {
                if valid_name(name).is_err() {
                    return bad("bad path");
                }
                let Ok(ino) = self.lookup(dir, name) else { break };
                let is_dir = matches!(self.node(ino), Ok(Node { kind: NodeKind::Dir { .. }, .. }));
                match parts.peek() {
                    Some(_) if !is_dir => return bad("something on the way to it is not a directory"),
                    None if is_dir => return bad("there is a directory at this path"),
                    _ => dir = ino,
                }
            }
            params.extend(names);
        }
        Ok(params.into_iter().collect())
    }

    /// Save everything changed since the mount (or the last commit) in the store, without committing it: the next commit
    /// covers it all the same. For [`Vfs::mount_draft`], to go on from here another time.
    pub fn save_draft(&mut self) -> R<Option<Digest>> {
        Ok(self.write_layer(&[], Vec::new())?.map(|(d, _)| d))
    }

    fn commit_layer(&mut self, templates: &[TemplateFile], params: Vec<String>) -> R<Option<Digest>> {
        let Some((d, cur)) = self.write_layer(templates, params)? else { return Ok(None) };
        self.layers.push(d);
        self.lower = cur;
        Ok(Some(d))
    }

    /// Returns the new layer and the tree it leads to.
    fn write_layer(&mut self, templates: &[TemplateFile], params: Vec<String>) -> R<Option<(Digest, BTreeMap<Vec<u8>, Entry>)>> {
        // Before anything reaches the store.
        if !self.commit_blockers().is_empty() {
            return Err(EPERM);
        }
        self.chunkify();
        let cur = self.flatten(false);
        let mut entries = self.diff(&cur);
        if !templates.is_empty() {
            let mut map: BTreeMap<_, _> = entries.into_iter().map(|e| (e.path.clone(), e)).collect();
            for t in templates {
                add_template(&*self.store, &mut map, &cur, t);
            }
            entries = map.into_values().collect();
        }
        if entries.is_empty() {
            return Ok(None);
        }
        let m = Manifest { built_on: Some(self.stack_id()), params, entries, ..Default::default() };
        // Never hand the store something a later mount would refuse.
        Manifest::decode(&m.encode(), &self.limits).map_err(|_| EFBIG)?;
        Ok(Some((self.store.put(&m.encode()), cur)))
    }
}

/// Build a base layer from in-memory entries (tests and tooling): `(path, kind-data)`.
pub fn put_layer(store: &dyn Store, entries: Vec<Entry>, built_on: Option<Digest>) -> Digest {
    let mut entries = entries;
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    store.put(&Manifest { built_on, entries, ..Default::default() }.encode())
}

pub fn file_entry(store: &dyn Store, path: &str, data: &[u8], mode: u32) -> Entry {
    Entry { path: path.as_bytes().to_vec(), kind: Kind::File { size: data.len() as u64, chunks: chunk_into(store, data) }, mode, uid: 0, gid: 0, mtime: 1 }
}

pub fn dir_entry(path: &str, opaque: bool) -> Entry {
    Entry { path: path.as_bytes().to_vec(), kind: Kind::Dir { opaque }, mode: 0o755, uid: 0, gid: 0, mtime: 1 }
}

pub fn whiteout_entry(path: &str) -> Entry {
    Entry { path: path.as_bytes().to_vec(), kind: Kind::Whiteout, mode: 0, uid: 0, gid: 0, mtime: 0 }
}


#[cfg(test)]
mod tests;
