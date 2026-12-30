//! The store of a project, which is the layers in a directory: what is there, by what name, and removing it. Only the command line
//! uses it. What it shares with `subimago-server` is [`release`], and how settings files are written ([`toml`]).
//!
//! A name is a file `names/NAME.digest` in the store. `alpine` and `hello` are the bases, which are downloaded or come from `make layer`.
//! `alpine:3.25.1` is the base of that version.

pub mod release;
pub mod toml;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};
use subimago_vfs::{layer::stack_id, sha256::sha256 as sha256_of};
use subimago_vfs::{hex, parse_hex, Digest, DirStore, Limits, Manifest};

/// Next to the kernel (`Image`): the initramfs that mounts layers.
pub const INITRAMFS: &str = "initramfs-9p.cpio.gz";
const MAGIC: &[u8] = b"subimago-layer 1\n";
pub const BASES: [&str; 2] = ["alpine", "hello"];
/// Unused data younger than this may belong to a layer that is being saved.
const RECENT: Duration = Duration::from_secs(600);

pub struct Layer {
    pub digest: Digest,
    /// `None`: damaged.
    pub manifest: Option<Manifest>,
    pub saved: SystemTime,
    /// The stack it was made on, base first, when that can be worked out.
    pub chain: Option<Vec<Digest>>,
}

impl Layer {
    /// The data it refers to, each once.
    pub fn chunks(&self) -> HashMap<Digest, u64> {
        self.manifest.iter().flat_map(|m| &m.entries).flat_map(|e| e.kind.chunks()).map(|c| (c.0, c.1 as u64)).collect()
    }
    pub fn bytes(&self) -> u64 {
        self.chunks().values().sum()
    }
}

/// What was, or would be, deleted.
#[derive(Debug, Default, PartialEq)]
pub struct Freed {
    pub blobs: usize,
    pub bytes: u64,
    /// Left alone because it is new.
    pub recent: usize,
}

pub struct Layers {
    pub store: DirStore,
    /// By digest.
    pub all: BTreeMap<Digest, Layer>,
    names: BTreeMap<String, Digest>,
}

fn valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase()) && name.len() <= 64 && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
}

impl Layers {
    pub fn open(store: PathBuf) -> Result<Self, String> {
        let mut names = BTreeMap::new();
        for e in std::fs::read_dir(store.join("names")).into_iter().flatten().flatten() {
            let file = e.file_name().to_string_lossy().into_owned();
            let Some(stem) = file.strip_suffix(".digest") else { continue };
            let Some(d) = std::fs::read_to_string(e.path()).ok().and_then(|t| parse_hex(t.trim())) else { continue };
            names.insert(stem.to_string(), d);
        }
        let mut all = BTreeMap::new();
        let dir = std::fs::read_dir(&store).map_err(|e| format!("the store {}: {e}", store.display()))?;
        for e in dir {
            let e = e.map_err(|e| e.to_string())?;
            let Some(digest) = e.file_name().to_str().and_then(parse_hex) else { continue };
            // It may be gone by now.
            let Ok(md) = e.metadata() else { continue };
            let Ok(Some(data)) = read_manifest(&e.path()) else { continue };
            let manifest = if sha256_of(&data) == digest { Manifest::decode(&data, &Limits::default()).ok() } else { None };
            all.insert(digest, Layer { digest, manifest, saved: md.modified().unwrap_or(SystemTime::UNIX_EPOCH), chain: None });
        }
        let mut layers = Self { store: DirStore(store), all, names };
        layers.add_chains();
        Ok(layers)
    }

    /// `built_on` is only a hash, so grow stacks up from the layers made on nothing and see which hashes turn up.
    fn add_chains(&mut self) {
        let mut built: HashMap<Digest, Vec<Digest>> = HashMap::new();
        let mut stacks = Vec::new();
        for l in self.all.values() {
            match l.manifest.as_ref().map(|m| m.built_on) {
                Some(Some(on)) => built.entry(on).or_default().push(l.digest),
                Some(None) => stacks.push(vec![l.digest]),
                None => {}
            }
        }
        while let Some(stack) = stacks.pop() {
            for child in built.remove(&stack_id(&stack[0], &stack[1..])).unwrap_or_default() {
                self.all.get_mut(&child).expect("from the list").chain = Some(stack.clone());
                if stack.len() <= subimago_vfs::tree::MAX_LAYERS {
                    stacks.push([&stack[..], &[child]].concat());
                }
            }
        }
    }

    fn bases(&self) -> HashSet<Digest> {
        self.names.iter().filter(|(name, _)| base_of(name).is_some()).map(|(_, d)| *d).collect()
    }
    pub fn is_base(&self, d: &Digest) -> bool {
        self.bases().contains(d)
    }
    pub fn names_of(&self, d: &Digest) -> Vec<&str> {
        self.names.iter().filter(|n| n.1 == d).map(|n| n.0.as_str()).collect()
    }
    /// How to call a layer in a message.
    pub fn call(&self, d: &Digest) -> String {
        self.names_of(d).first().map_or_else(|| hex(d)[..12].to_string(), |n| n.to_string())
    }

    /// A layer by its name, its digest or the start of that.
    pub fn find(&self, what: &str) -> Result<&Layer, String> {
        if let Some(d) = self.names.get(what) {
            return self.all.get(d).ok_or_else(|| format!("{what} is layer {}, which is not in the store", &hex(d)[..12]));
        }
        let hits: Vec<_> = if what.len() < 4 || !what.bytes().all(|b| b.is_ascii_hexdigit()) { Vec::new() } else { self.all.values().filter(|l| hex(&l.digest).starts_with(&what.to_ascii_lowercase())).collect() };
        match hits[..] {
            [l] => Ok(l),
            [] => Err(format!("no layer {what:?} in {}: see `subimago layer list`", self.store.0.display())),
            _ => Err(format!("{what} is the start of {} digests: give more of it", hits.len())),
        }
    }

    /// What to mount to run a layer: the base and the layers on it.
    pub fn stack(&self, l: &Layer) -> Result<Vec<Digest>, String> {
        let m = l.manifest.as_ref().ok_or_else(|| format!("layer {} is damaged", self.call(&l.digest)))?;
        if let Some(chain) = &l.chain {
            return Ok([&chain[..], &[l.digest]].concat());
        }
        if m.built_on.is_some() {
            return Err(format!("the layers that {} was made on are not in the store", self.call(&l.digest)));
        }
        // Made from a directory, for any base.
        match self.names.get("alpine") {
            _ if self.is_base(&l.digest) => Ok(vec![l.digest]),
            Some(base) => Ok(vec![*base, l.digest]),
            None => Err(format!("{} goes on the base alpine, which is not here: `subimago run alpine` gets it", self.call(&l.digest))),
        }
    }

    /// Give a layer a name, which another may have had.
    pub fn set_name(&mut self, name: &str, d: &Digest) -> Result<(), String> {
        check_name(name)?;
        let file = self.name_file(name);
        std::fs::create_dir_all(self.store.0.join("names")).and_then(|_| std::fs::write(&file, hex(d) + "\n")).map_err(|e| format!("{}: {e}", file.display()))?;
        self.names.insert(name.into(), *d);
        Ok(())
    }

    pub fn remove_name(&mut self, name: &str) -> Result<(), String> {
        check_name(name)?;
        self.names.remove(name).ok_or_else(|| format!("no layer is called {name}"))?;
        let file = self.name_file(name);
        std::fs::remove_file(&file).map_err(|e| format!("{}: {e}", file.display()))
    }

    /// Whether every reference in the store can be trusted: a damaged layer may have lost some.
    fn intact(&self) -> bool {
        self.all.values().all(|l| l.manifest.is_some()) && !self.bases().is_empty() && self.bases().iter().all(|b| self.all.contains_key(b))
    }

    /// Everything the layers refer to, and they themselves.
    fn used(&self) -> HashSet<Digest> {
        self.all.values().flat_map(|l| l.chunks().into_keys()).chain(self.all.keys().copied()).collect()
    }

    fn name_file(&self, name: &str) -> PathBuf {
        self.store.0.join("names").join(format!("{name}.digest"))
    }

    fn blob(&self, d: &Digest) -> PathBuf {
        self.store.0.join(hex(d))
    }

    /// Remove a layer, its names, and the data only it used. `None`: the data was kept, as others may need it.
    pub fn remove(&mut self, d: &Digest) -> Result<Option<Freed>, String> {
        let name = self.call(d);
        if self.is_base(d) {
            return Err(format!("{name} is a base, which is protected"));
        }
        let on_it: Vec<_> = self.all.values().filter(|l| l.chain.as_ref().is_some_and(|c| c.contains(d))).map(|l| self.call(&l.digest)).collect();
        if !on_it.is_empty() {
            return Err(format!("{name} has layers made on it: remove {} first", on_it.join(", ")));
        }
        if self.all.values().any(|l| l.chunks().contains_key(d)) {
            return Err(format!("another layer uses {name} as file data"));
        }
        let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
        std::fs::remove_file(self.blob(d)).or_else(|e| if gone(&e) { Ok(()) } else { Err(format!("{}: {e}", self.blob(d).display())) })?;
        let layer = self.all.remove(d).ok_or("no such layer")?;
        for n in self.names_of(d).into_iter().map(String::from).collect::<Vec<_>>() {
            let _ = std::fs::remove_file(self.name_file(&n));
            self.names.remove(&n);
        }
        if !self.intact() {
            return Ok(None);
        }
        // A layer may name anything as its data, so never a base or another layer: they are in `used`.
        let used = self.used();
        let mut freed = Freed::default();
        for c in layer.chunks().into_keys().filter(|c| !used.contains(c)) {
            let path = self.blob(&c);
            let Ok(md) = path.metadata() else { continue };
            std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            freed.blobs += 1;
            freed.bytes += md.len();
        }
        Ok(Some(freed))
    }

    /// Count, and with `delete` remove, what no layer refers to: an upload or a build that did not finish leaves it.
    pub fn prune(&self, delete: bool) -> Result<Freed, String> {
        if !self.intact() {
            return Err("the store has a damaged layer or lacks a base, so what is unused cannot be told".into());
        }
        let (used, now) = (self.used(), SystemTime::now());
        let mut freed = Freed::default();
        for e in std::fs::read_dir(&self.store.0).map_err(|e| e.to_string())?.flatten() {
            let file = e.file_name().to_string_lossy().into_owned();
            let unused = parse_hex(&file).map_or(file.starts_with(".tmp-"), |d| !used.contains(&d));
            let Some(md) = unused.then(|| e.metadata().ok()).flatten().filter(|m| m.is_file()) else { continue };
            if !md.modified().ok().and_then(|t| now.duration_since(t).ok()).is_some_and(|age| age >= RECENT) {
                freed.recent += 1;
                continue;
            }
            if delete {
                std::fs::remove_file(e.path()).map_err(|err| format!("{}: {err}", e.path().display()))?;
            }
            freed.blobs += 1;
            freed.bytes += md.len();
        }
        Ok(freed)
    }

    /// How many of a layer's pieces of data are missing, and with `verify` how many are damaged.
    pub fn check(&self, l: &Layer, verify: bool) -> (usize, usize) {
        let (mut missing, mut damaged) = (0, 0);
        for (c, len) in l.chunks() {
            match self.blob(&c).metadata() {
                Err(_) => missing += 1,
                Ok(md) if md.len() != len || verify && std::fs::read(self.blob(&c)).map_or(true, |data| sha256_of(&data) != c) => damaged += 1,
                _ => {}
            }
        }
        (missing, damaged)
    }

    /// The data that only this layer uses, in bytes.
    pub fn own_bytes(&self, l: &Layer) -> u64 {
        let others: HashSet<_> = self.all.values().filter(|o| o.digest != l.digest).flat_map(|o| o.chunks().into_keys()).collect();
        l.chunks().into_iter().filter(|c| !others.contains(&c.0)).map(|c| c.1).sum()
    }
}

/// The base that a name is of, and the version if it says one: `alpine`, `alpine:3.25.1`.
pub fn base_of(name: &str) -> Option<(&str, Option<&str>)> {
    let (base, version) = name.split_once(':').map_or((name, None), |(base, version)| (base, Some(version)));
    (BASES.contains(&base) && version.is_none_or(|v| check_pulled_version(v).is_ok())).then_some((base, version))
}

/// The version of a kernel or a base, such as 6.12.122-1. It is part of addresses and the names of files.
pub fn check_pulled_version(version: &str) -> Result<(), String> {
    let ok = version.starts_with(|c: char| c.is_ascii_digit()) && version.len() <= 64 && version.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b));
    if ok { Ok(()) } else { Err(format!("{version:?} cannot be a version of a kernel or a base, such as 6.12.122-1")) }
}

/// Before a long build, so that a bad name does not show at its end.
pub fn check_name(name: &str) -> Result<(), String> {
    if base_of(name).is_some() {
        return Err(format!("{name} is the name of a base"));
    }
    if !valid_name(name) || name.len() >= 4 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{name:?} cannot be a name: a letter, then lower-case letters, digits, `.`, `_` and `-`, and not like the start of a digest"));
    }
    Ok(())
}

/// The file's content if it is a manifest.
fn read_manifest(path: &std::path::Path) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut data = Vec::new();
    f.by_ref().take(MAGIC.len() as u64).read_to_end(&mut data)?;
    if data != MAGIC {
        return Ok(None);
    }
    f.read_to_end(&mut data)?;
    Ok(Some(data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use subimago_vfs::tree::{file_entry, put_layer};
    use subimago_vfs::Store;

    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    /// A base, a layer on it, one on that, and one made from a directory. They share some data.
    fn sample(test: &str) -> (Temp, Layers, [Digest; 4]) {
        let dir = std::env::temp_dir().join(format!("subimago-store-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("names")).unwrap();
        let s = DirStore(dir.clone());
        let layer = |files: &[(&str, &str)], on| put_layer(&s, files.iter().map(|(p, d)| file_entry(&s, p, d.as_bytes(), 0o644)).collect(), on);
        let base = layer(&[("a", "shared")], None);
        let one = layer(&[("b", "shared"), ("c", "only one")], Some(stack_id(&base, &[])));
        let two = layer(&[("d", "only two")], Some(stack_id(&base, &[one])));
        let loose = layer(&[("e", "only loose")], None);
        for (n, d) in [("alpine", base), ("one", one)] {
            std::fs::write(dir.join(format!("names/{n}.digest")), hex(&d)).unwrap();
        }
        let l = Layers::open(dir.clone()).unwrap();
        (Temp(dir), l, [base, one, two, loose])
    }
    fn age(path: PathBuf) {
        std::fs::File::options().write(true).open(path).unwrap().set_modified(SystemTime::now() - RECENT * 2).unwrap();
    }

    #[test]
    fn layers_are_found_with_what_they_were_made_on() {
        let (_t, mut l, [base, one, two, loose]) = sample("find");
        assert_eq!(l.all.len(), 4);
        for (what, d) in [("alpine", base), ("one", one), (&hex(&two), two), (&hex(&loose)[..10], loose)] {
            assert_eq!(l.find(what).unwrap().digest, d, "{what}");
        }
        for bad in ["base", "two", "", "ab", "../one"] {
            assert!(l.find(bad).is_err(), "{bad:?}");
        }
        let stack = |l: &Layers, d| l.stack(&l.all[d]).unwrap();
        assert_eq!(stack(&l, &two), [base, one, two]);
        assert_eq!(stack(&l, &base), [base]);
        assert_eq!(stack(&l, &loose), [base, loose], "goes on the default base");
        for bad in ["alpine", "hello", "Two", "a/b", "..", "beef", ""] {
            assert!(l.set_name(bad, &two).is_err(), "{bad:?}");
        }
        l.set_name("two", &two).unwrap();
        assert_eq!(Layers::open(l.store.0.clone()).unwrap().find("two").unwrap().digest, two);
        l.remove_name("two").unwrap();
        assert!(l.find("two").is_err() && l.remove_name("two").is_err() && l.remove_name("alpine").is_err());
        assert_eq!((l.own_bytes(&l.all[&one]), l.all[&one].bytes()), (8, 14));
    }

    #[test]
    fn a_base_can_be_there_in_several_versions() {
        assert_eq!((base_of("alpine"), base_of("alpine:3.25.1-2")), (Some(("alpine", None)), Some(("alpine", Some("3.25.1-2")))));
        for not in ["python", "python:3", "alpine:", "alpine:../x", "alpine:latest", "alpine:1:2", "alpine:1/2", ""] {
            assert_eq!(base_of(not), None, "{not:?}");
        }
        let (_t, l, [base, _, _, loose]) = sample("versions");
        std::fs::rename(l.name_file("alpine"), l.name_file("alpine:3.25.1")).unwrap();
        let mut l = Layers::open(l.store.0.clone()).unwrap();
        assert_eq!(l.find("alpine:3.25.1").unwrap().digest, base);
        assert!(l.remove(&base).unwrap_err().contains("protected") && l.set_name("alpine:3", &loose).is_err());
        assert!(l.stack(&l.all[&loose]).unwrap_err().contains("run alpine"));
    }

    #[test]
    fn removing_a_layer_keeps_what_others_need() {
        let (_t, mut l, [base, one, two, _]) = sample("remove");
        let has = |l: &Layers, text: &str| l.store.has(&sha256_of(text.as_bytes()));
        assert!(l.remove(&base).unwrap_err().contains("protected"));
        assert!(l.remove(&one).unwrap_err().contains("made on it"));
        assert_eq!(l.remove(&two).unwrap(), Some(Freed { blobs: 1, bytes: 8, recent: 0 }));
        assert_eq!(l.remove(&one).unwrap(), Some(Freed { blobs: 1, bytes: 8, recent: 0 }));
        assert!(has(&l, "shared") && has(&l, "only loose") && !has(&l, "only one"));
        assert!(!l.name_file("one").exists(), "its name went with it");
        assert!(l.find("one").is_err());
    }

    #[test]
    fn unused_data_goes_only_when_old_and_the_store_is_sound() {
        let (_t, l, [_, one, two, _]) = sample("prune");
        let old = l.store.put(b"left over");
        l.store.put(b"on its way");
        std::fs::write(l.store.0.join(".tmp-x"), "half").unwrap();
        age(l.store.0.join(".tmp-x"));
        age(l.blob(&old));
        std::fs::write(l.store.0.join("notes.txt"), "not ours").unwrap();
        age(l.store.0.join("notes.txt"));
        let want = Freed { blobs: 2, bytes: 13, recent: 1 };
        assert_eq!(l.prune(false).unwrap(), want);
        assert!(l.store.has(&old), "only counted");
        assert_eq!(l.prune(true).unwrap(), want);
        assert_eq!(l.prune(true).unwrap(), Freed { recent: 1, ..Default::default() });
        assert!(l.store.0.join("notes.txt").exists());

        // Damaged: listed, not run, and nothing is swept while it is there.
        let mut text = std::fs::read(l.blob(&one)).unwrap();
        text.push(b' ');
        std::fs::write(l.blob(&one), text).unwrap();
        let mut l = Layers::open(l.store.0.clone()).unwrap();
        assert!(l.all[&one].manifest.is_none() && l.stack(&l.all[&one]).is_err());
        assert!(l.stack(&l.all[&two]).is_err(), "made on the damaged one");
        assert!(l.prune(true).is_err());
        assert_eq!(l.remove(&two).unwrap(), None);
        assert!(l.store.has(&sha256_of(b"only two")));
    }

    #[test]
    fn missing_and_damaged_data_is_noticed() {
        let (_t, l, [base, one, ..]) = sample("check");
        assert_eq!(l.check(&l.all[&one], true), (0, 0));
        std::fs::remove_file(l.blob(&sha256_of(b"only one"))).unwrap();
        std::fs::write(l.blob(&sha256_of(b"shared")), "SHARED").unwrap();
        assert_eq!(l.check(&l.all[&one], false), (1, 0));
        assert_eq!(l.check(&l.all[&one], true), (1, 1));
        assert_eq!(l.check(&l.all[&base], true), (0, 1));
    }
}
