//! A release: what the command line pushes, `subimago-server` keeps and an app boots. It is the only thing they exchange, and all that
//! a server knows of a project.
//!
//! Text that can be written in one way only, so that the same release is the same bytes:
//!
//! ```text
//! subimago-release 1
//! name acme/python
//! version 0.1.0            or `dev`, which can be replaced
//! kernel DIGEST BYTES
//! initramfs DIGEST BYTES
//! layer DIGEST             one or more, the base first
//! data /home               what belongs to who uses it: any number, sorted
//! secret API_KEY           what its layers ask for: any number, sorted
//! ```
//!
//! The first line has the number of the format. `sdk/remote.js` reads the same.

use crate::check_name;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use subimago_vfs::check::check_stack;
use subimago_vfs::template::valid_param;
use subimago_vfs::tree::MAX_LAYERS;
use subimago_vfs::{hex, parse_hex, Digest, Limits, Manifest, Store};

const MAGIC: &str = "subimago-release 1";
/// The version that `push --dev` makes. It can be replaced, and nobody gets it without asking for it.
pub const DEV: &str = "dev";
/// Of the text, in bytes.
pub const MAX_TEXT: usize = 64 << 10;

/// A file by its digest, and its length.
pub type Blob = (Digest, u64);

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub name: String,
    pub version: String,
    pub kernel: Blob,
    pub initramfs: Blob,
    /// The base first.
    pub layers: Vec<Digest>,
    pub data: Vec<String>,
    pub secrets: Vec<String>,
}

/// `python` or `acme/python`.
pub fn check_project_name(name: &str) -> Result<(), String> {
    let (owner, own) = name.split_once('/').map_or((None, name), |(a, b)| (Some(a), b));
    owner.map_or(Ok(()), check_name).and_then(|_| check_name(own)).map_err(|e| format!("the project's name is written python or acme/python: {e}"))
}

pub fn check_version(key: &str, v: &str) -> Result<(), String> {
    let number = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && (p == "0" || !p.starts_with('0')) && p.parse::<u32>().is_ok();
    if v.split('.').count() == 3 && v.split('.').all(number) { Ok(()) } else { Err(format!("{key} is three numbers, such as \"0.1.0\"")) }
}

/// Paths in the guest, written in one way only, so that they can be compared.
pub fn check_data(key: &str, paths: &[String]) -> Result<(), String> {
    for (i, p) in paths.iter().enumerate() {
        let parts = p.strip_prefix('/').ok_or(format!("{key}: {p:?} does not start with /"))?;
        if parts.split('/').any(|c| matches!(c, "" | "." | "..")) || p.chars().any(char::is_control) {
            return Err(format!("{key}: {p:?} must be a directory below /, without . or .. and no / at its end"));
        }
        if let Some(o) = paths[..i].iter().find(|o| Path::new(p).starts_with(o) || Path::new(o).starts_with(p)) {
            return Err(format!("{key}: {p:?} and {o:?} overlap"));
        }
    }
    Ok(())
}

/// A release says whose it is: `acme/python`.
pub fn check_release_name(name: &str) -> Result<(), String> {
    if !name.contains('/') {
        return Err(format!("a release is called by whose it is and its own name, such as acme/{name}"));
    }
    check_project_name(name)
}

/// The numbers of a version, to compare. None for `dev`, and for what is not a version.
pub fn number(version: &str) -> Option<[u32; 3]> {
    check_version("version", version).ok()?;
    let mut parts = version.split('.').map(|p| p.parse().expect("checked"));
    Some(std::array::from_fn(|_| parts.next().expect("there are three")))
}

fn sorted(what: &str, all: &[String]) -> Result<(), String> {
    if all.windows(2).all(|w| w[0] < w[1]) { Ok(()) } else { Err(format!("{what} are not sorted, or one is there twice")) }
}

impl Release {
    fn check(&self) -> Result<(), String> {
        check_release_name(&self.name)?;
        if self.version != DEV {
            check_version("version", &self.version)?;
        }
        if self.layers.is_empty() || self.layers.len() > MAX_LAYERS + 1 {
            return Err(format!("a release has 1 to {} layers", MAX_LAYERS + 1));
        }
        check_data("data", &self.data)?;
        sorted("the data directories", &self.data)?;
        sorted("the secrets", &self.secrets)?;
        self.secrets.iter().find(|s| !valid_param(s)).map_or(Ok(()), |s| Err(format!("{s:?} is not the name of a secret")))
    }

    pub fn encode(&self) -> Result<String, String> {
        self.check()?;
        let file = |what: &str, b: &Blob| format!("{what} {} {}\n", hex(&b.0), b.1);
        let mut out = format!("{MAGIC}\nname {}\nversion {}\n", self.name, self.version) + &file("kernel", &self.kernel) + &file("initramfs", &self.initramfs);
        self.layers.iter().for_each(|d| out += &format!("layer {}\n", hex(d)));
        self.data.iter().for_each(|d| out += &format!("data {d}\n"));
        self.secrets.iter().for_each(|s| out += &format!("secret {s}\n"));
        if out.len() > MAX_TEXT { Err("the release is too large".into()) } else { Ok(out) }
    }

    pub fn decode(text: &str) -> Result<Self, String> {
        if text.len() > MAX_TEXT {
            return Err("the release is too large".into());
        }
        let mut lines = text.lines();
        match lines.next() {
            Some(MAGIC) => {}
            Some(l) if l.starts_with("subimago-release ") => return Err(format!("this is a release of another format ({l}): one of the two programs is older than the other")),
            _ => return Err("this is not a release".into()),
        }
        let mut one = |what: &str| lines.next().and_then(|l| l.strip_prefix(what)?.strip_prefix(' ')).ok_or(format!("the release has no {what} where it should be"));
        let file = |text: &str| text.split_once(' ').and_then(|(d, n)| Some((parse_hex(d)?, n.parse().ok()?))).ok_or("a file of the release is not written as its digest and length");
        let (name, version) = (one("name")?.into(), one("version")?.into());
        let (kernel, initramfs) = (file(one("kernel")?)?, file(one("initramfs")?)?);
        let mut r = Self { name, version, kernel, initramfs, layers: vec![], data: vec![], secrets: vec![] };
        for l in lines {
            match l.split_once(' ') {
                Some(("layer", d)) => r.layers.push(parse_hex(d).ok_or("a layer of the release is not a digest")?),
                Some(("data", d)) => r.data.push(d.into()),
                Some(("secret", s)) => r.secrets.push(s.into()),
                _ => return Err(format!("the release has a line that is not understood: {l:?}")),
            }
        }
        // In another order, or with another way to write a number, it is refused.
        if r.encode()? == text { Ok(r) } else { Err("the release is not written as it should be".into()) }
    }

    /// Everything the release refers to, with its length: the kernel, the initramfs, the layers and their data. Fails if a layer is not
    /// in `store` or cannot be used on those below it, or if the release says something else about them. Whether the data is there is
    /// for the caller to see.
    pub fn blobs(&self, store: &dyn Store) -> Result<HashMap<Digest, u64>, String> {
        let limits = Limits::default();
        let report = check_stack(store, &self.layers[0], &self.layers[1..], &limits);
        if let Some(e) = report.error {
            return Err(e);
        }
        if let Some((i, l)) = report.layers.iter().enumerate().find(|(_, l)| !l.usable()) {
            return Err(format!("layer {i}, {}, cannot be used: {}", &hex(&l.digest)[..12], l.status.detail()));
        }
        let mut out = HashMap::new();
        let mut add = |(d, len): Blob| if *out.entry(d).or_insert(len) == len { Ok(()) } else { Err(format!("{} is said to have two lengths", &hex(&d)[..12])) };
        let mut secrets = BTreeSet::new();
        for (i, d) in self.layers.iter().enumerate() {
            if i > 0 && report.layers[i].built_on_matches == Some(false) {
                return Err(format!("layer {i}, {}, was made on other layers than those below it", &hex(d)[..12]));
            }
            let text = store.get(d).ok_or("a layer has just gone")?;
            add((*d, text.len() as u64))?;
            let m = Manifest::decode(&text, &limits)?;
            m.entries.iter().flat_map(|e| e.kind.chunks()).try_for_each(|c| add((c.0, c.1 as u64)))?;
            secrets.extend(m.params);
        }
        add(self.kernel)?;
        add(self.initramfs)?;
        if !secrets.iter().eq(&self.secrets) {
            return Err("the release does not say which secrets its layers ask for".into());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use subimago_vfs::layer::stack_id;
    use subimago_vfs::tree::{file_entry, put_layer};
    use subimago_vfs::MemStore;

    fn release(layers: Vec<Digest>) -> Release {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect();
        Release { name: "acme/python".into(), version: "0.1.0".into(), kernel: ([1; 32], 7), initramfs: ([2; 32], 8), layers, data: s(&["/home", "/work space"]), secrets: s(&["A", "B"]) }
    }

    #[test]
    fn a_release_is_written_in_one_way_and_anything_else_refused() {
        let r = release(vec![[3; 32], [4; 32]]);
        let text = r.encode().unwrap();
        assert_eq!(Release::decode(&text), Ok(r));
        // tests/release.txt is what the SDK's test reads.
        assert_eq!(text, include_str!("../../../tests/release.txt"));
        for (from, to, why) in [
            ("release 1", "release 2", "another format"),
            ("subimago-", "", "not a release"),
            ("acme/python", "python", "whose it is"),
            ("acme/python", "../python", "cannot be a name"),
            ("0.1.0", "0.1", "three numbers"),
            ("0.1.0", "../x", "three numbers"),
            (" 7\n", " 07\n", "as it should be"),
            (" 7\n", "\n", "digest and length"),
            ("kernel", "colonel", "no kernel"),
            ("data /home\n", "data /home/../x\n", "without . or .."),
            ("data /home\n", "data /zzz\n", "sorted"),
            ("secret A", "secret B", "sorted"),
            ("secret A", "secret a b", "sorted"),
            ("secret A\n", "what A\n", "not understood"),
            ("secret B\n", "secret B", "as it should be"),
        ] {
            let e = Release::decode(&text.replacen(from, to, 1)).unwrap_err();
            assert!(e.contains(why), "{from:?} -> {to:?}: {e}");
        }
        assert!(release(vec![]).encode().is_err());
        assert_eq!(Release { version: DEV.into(), ..release(vec![[3; 32]]) }.encode().map(|t| Release::decode(&t).unwrap().version), Ok(DEV.into()));
    }

    #[test]
    fn versions_are_compared_as_numbers() {
        assert!(number("0.10.0") > number("0.9.9") && number("1.0.0") > number("0.10.0"));
        assert_eq!([number(DEV), number("1.0"), number("1.0.x")], [None; 3]);
    }

    #[test]
    fn a_release_needs_layers_that_go_together_and_names_all_it_refers_to() {
        let s = MemStore::default();
        let base = put_layer(&s, vec![file_entry(&s, "a", b"shared", 0o644)], None);
        let one = put_layer(&s, vec![file_entry(&s, "b", b"one", 0o644)], Some(stack_id(&base, &[])));
        let two = put_layer(&s, vec![file_entry(&s, "c", b"shared", 0o644)], Some(stack_id(&base, &[one])));
        let plain = |layers| Release { secrets: vec![], ..release(layers) };
        let all = plain(vec![base, one, two]).blobs(&s).unwrap();
        assert_eq!(all.len(), 7, "two files, three layers and two pieces of data");
        assert_eq!((all[&[1; 32]], all[&subimago_vfs::sha256::sha256(b"one")]), (7, 3));
        assert!(plain(vec![base, two]).blobs(&s).unwrap_err().contains("other layers"));
        assert!(plain(vec![base, [9; 32]]).blobs(&s).unwrap_err().contains("not in the store"));
        assert!(release(vec![base]).blobs(&s).unwrap_err().contains("secrets"));
        assert!(Release { kernel: (base, 1), ..plain(vec![base]) }.blobs(&s).unwrap_err().contains("two lengths"));
    }
}
