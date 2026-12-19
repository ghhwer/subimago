//! Validate a layer stack before anything is shown or booted from it.
//!
//! A layer is only usable if its manifest is present, matches its digest, passes
//! every manifest rule, merges cleanly onto the layers below it (parents exist), and
//! *every layer below it is itself usable*. The first bad layer blocks everything
//! above it, so a corrupt lower layer can never be silently listed as fine.

use crate::layer::*;
use crate::tree::{apply_layer, MAX_LAYERS};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Ok,
    /// Not in the store.
    Missing,
    /// In the store, but the bytes do not hash to the digest.
    Corrupt,
    /// Fails a manifest rule or does not merge onto the layers below.
    Invalid(String),
    /// Sealed layers are not supported yet.
    Sealed,
    /// Not examined: a layer below it (index given) is not usable.
    Blocked(usize),
}

impl Status {
    pub fn word(&self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Missing => "missing",
            Status::Corrupt => "corrupt",
            Status::Invalid(_) => "invalid",
            Status::Sealed => "sealed",
            Status::Blocked(_) => "blocked",
        }
    }
    pub fn detail(&self) -> String {
        match self {
            Status::Invalid(m) => m.clone(),
            Status::Blocked(i) => format!("needs layer {i} below it, which is not usable"),
            Status::Missing => "manifest is not in the store".into(),
            Status::Corrupt => "manifest does not match its digest".into(),
            Status::Sealed => "sealed layers are not supported yet".into(),
            Status::Ok => String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LayerReport {
    pub digest: Digest,
    pub status: Status,
    pub entries: usize,
    /// Total file bytes the layer's entries add.
    pub bytes: u64,
    /// Chunk references (with repeats).
    pub chunk_refs: usize,
    /// `Some(false)`: built on a different stack than the one below it (advisory only).
    pub built_on_matches: Option<bool>,
}

impl LayerReport {
    pub fn usable(&self) -> bool {
        self.status == Status::Ok
    }
}

#[derive(Debug, Clone)]
pub struct StackReport {
    /// Index 0 is the base.
    pub layers: Vec<LayerReport>,
    /// Unique chunks the usable layers reference: what must exist in the store.
    pub chunks: Vec<Digest>,
    pub error: Option<String>,
}

impl StackReport {
    /// Every layer is usable: the stack can be mounted.
    pub fn ok(&self) -> bool {
        self.error.is_none() && self.layers.iter().all(|l| l.usable())
    }

    /// Line format for the page (tab separated, one record per line):
    /// `E msg` | `L idx status entries bytes chunk_refs built_on(1/0/-) detail` | `C hexdigest`
    pub fn to_text(&self) -> String {
        let mut s = String::new();
        if let Some(e) = &self.error {
            s += &format!("E\t{}\n", e.replace(['\t', '\n'], " "));
        }
        for (i, l) in self.layers.iter().enumerate() {
            let bo = match l.built_on_matches {
                Some(true) => "1",
                Some(false) => "0",
                None => "-",
            };
            s += &format!("L\t{i}\t{}\t{}\t{}\t{}\t{bo}\t{}\n", l.status.word(), l.entries, l.bytes, l.chunk_refs, l.status.detail().replace(['\t', '\n'], " "));
        }
        for c in &self.chunks {
            s += &format!("C\t{}\n", hex(c));
        }
        s
    }
}

pub fn check_stack(store: &dyn Store, base: &Digest, layers: &[Digest], limits: &Limits) -> StackReport {
    let all: Vec<Digest> = std::iter::once(*base).chain(layers.iter().copied()).collect();
    let mut out = Vec::new();
    let mut map = BTreeMap::new();
    let mut chunks = Vec::new();
    let mut seen = HashSet::new();
    let mut bad: Option<usize> = None;
    let error = (layers.len() > MAX_LAYERS).then(|| format!("too many layers (max {MAX_LAYERS})"));
    for (i, d) in all.iter().enumerate() {
        let mut r = LayerReport { digest: *d, status: Status::Ok, entries: 0, bytes: 0, chunk_refs: 0, built_on_matches: None };
        if let Some(b) = bad {
            r.status = Status::Blocked(b);
            out.push(r);
            continue;
        }
        let manifest = match fetch(store, d) {
            Ok(bytes) => Manifest::decode(&bytes, limits).map_err(Status::Invalid),
            Err(StoreError::Missing(_)) => Err(Status::Missing),
            Err(StoreError::Corrupt(_)) => Err(Status::Corrupt),
        };
        let status = match manifest {
            Err(s) => s,
            Ok(m) if m.sealed => Status::Sealed,
            Ok(m) => {
                r.entries = m.entries.len();
                if i > 0 {
                    r.built_on_matches = m.built_on.map(|b| b == stack_id(base, &layers[..i - 1]));
                }
                for e in &m.entries {
                    if let Kind::File { size, chunks: c } = &e.kind {
                        r.bytes += size;
                        r.chunk_refs += c.len();
                    }
                }
                match apply_layer(&mut map, &m) {
                    Err(e) => Status::Invalid(e),
                    Ok(()) if map.len() > limits.max_entries => Status::Invalid("too many entries after merging layers".into()),
                    Ok(()) => {
                        for e in &m.entries {
                            if let Kind::File { chunks: c, .. } = &e.kind {
                                chunks.extend(c.iter().map(|(d, _)| *d).filter(|d| seen.insert(*d)));
                            }
                        }
                        Status::Ok
                    }
                }
            }
        };
        if status != Status::Ok {
            bad = Some(i);
        }
        r.status = status;
        out.push(r);
    }
    StackReport { layers: out, chunks, error }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{dir_entry, file_entry, put_layer, whiteout_entry};

    fn fixture() -> (MemStore, Digest, Digest, Digest) {
        let st = MemStore::default();
        let base = put_layer(&st, vec![dir_entry("etc", false), file_entry(&st, "etc/a", b"A", 0o644)], None);
        let l1 = put_layer(&st, vec![file_entry(&st, "etc/b", b"B", 0o644)], Some(stack_id(&base, &[])));
        let l2 = put_layer(&st, vec![whiteout_entry("etc/a")], Some(stack_id(&base, &[l1])));
        (st, base, l1, l2)
    }

    #[test]
    fn a_good_stack_is_ok_and_lists_its_chunks() {
        let (st, base, l1, l2) = fixture();
        let r = check_stack(&st, &base, &[l1, l2], &Limits::default());
        assert!(r.ok(), "{r:?}");
        assert_eq!(r.layers.iter().map(|l| l.entries).collect::<Vec<_>>(), [2, 1, 1]);
        assert_eq!(r.layers[1].built_on_matches, Some(true));
        assert_eq!(r.layers[2].built_on_matches, Some(true));
        assert_eq!(r.chunks.len(), 2, "A and B");
        assert!(r.to_text().contains("L\t1\tok\t1\t1\t1\t1\t"));
    }

    #[test]
    fn a_bad_layer_blocks_everything_above_it() {
        let (st, base, l1, l2) = fixture();
        st.put_raw(l1, b"tampered".to_vec());
        let r = check_stack(&st, &base, &[l1, l2], &Limits::default());
        assert!(!r.ok());
        assert_eq!(r.layers[0].status, Status::Ok);
        assert_eq!(r.layers[1].status, Status::Corrupt);
        assert_eq!(r.layers[2].status, Status::Blocked(1));
        assert!(!r.layers[2].usable());
        assert!(r.to_text().contains("blocked"));
    }

    #[test]
    fn a_missing_base_blocks_all_layers() {
        let (st, _, l1, l2) = fixture();
        let nothing = crate::sha256::sha256(b"nothing");
        let r = check_stack(&st, &nothing, &[l1, l2], &Limits::default());
        assert_eq!(r.layers[0].status, Status::Missing);
        assert_eq!(r.layers[1].status, Status::Blocked(0));
        assert!(r.chunks.is_empty(), "nothing is listed as needed from an unusable stack");
    }

    #[test]
    fn invalid_manifests_and_orphans_are_reported_with_a_reason() {
        let (st, base, _, _) = fixture();
        let orphan = put_layer(&st, vec![file_entry(&st, "nodir/x", b"x", 0o644)], None);
        let r = check_stack(&st, &base, &[orphan], &Limits::default());
        assert!(matches!(&r.layers[1].status, Status::Invalid(m) if m.contains("no parent")), "{:?}", r.layers[1].status);
        let junk = st.put(b"subimago-layer 1\nbuilt_on -\nsealed 0\nD ../x 755 0 0 0\n");
        let r = check_stack(&st, &base, &[junk], &Limits::default());
        assert!(matches!(&r.layers[1].status, Status::Invalid(m) if m.contains("bad path")));
        let sealed = st.put(b"subimago-layer 1\nbuilt_on -\nsealed 1\n");
        assert_eq!(check_stack(&st, &base, &[sealed], &Limits::default()).layers[1].status, Status::Sealed);
    }

    #[test]
    fn built_on_mismatch_is_a_warning_not_a_failure() {
        let (st, base, l1, l2) = fixture();
        let r = check_stack(&st, &base, &[l2, l1], &Limits::default()); // wrong order
        assert!(r.ok());
        assert_eq!(r.layers[1].built_on_matches, Some(false));
    }

    #[test]
    fn too_many_layers_is_an_error() {
        let (st, base, l1, _) = fixture();
        let r = check_stack(&st, &base, &[l1; 9], &Limits::default());
        assert!(!r.ok() && r.error.is_some());
    }
}
