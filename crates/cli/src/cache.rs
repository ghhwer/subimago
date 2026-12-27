//! What builds leave for the next one, in `.build` inside the store: finished steps to go on from, and which layer a recipe
//! gave. Each is found by a key, a hash of everything that led to it: the layers a recipe starts from, and every step up to
//! there with the files it copies.
//!
//! A step is a layer manifest that covers all changes so far. It is not in the store itself, where it would be listed. While
//! a build runs, new data goes here too, and only a finished layer is put in the store: a build that fails leaves nothing
//! there. The two are links to the same file where the filesystem allows, so that the data is there once.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use subimago_machine::vfs::sha256::Sha256;
use subimago_machine::vfs::{hex, parse_hex, Digest, DirStore, Limits, Manifest, Store};

/// Starts the key of a build, or adds a step to it. The parts cannot run into each other.
pub fn key(before: Option<&Digest>, parts: &[&[u8]]) -> Digest {
    let mut h = Sha256::new();
    h.update(b"subimago-build 1\n");
    h.update(before.map_or(&[][..], |d| d));
    for p in parts {
        h.update(&(p.len() as u64).to_le_bytes());
        h.update(p);
    }
    h.finish()
}

/// A hash of a file, link or directory on the host, as COPY would take it.
pub fn hash_source(path: &Path) -> io::Result<Digest> {
    use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
    let md = fs::symlink_metadata(path)?;
    let mode = md.permissions().mode().to_le_bytes();
    if md.is_symlink() {
        return Ok(key(None, &[b"link", fs::read_link(path)?.as_os_str().as_bytes()]));
    }
    if !md.is_dir() {
        return Ok(key(None, &[b"file", &mode, &fs::read(path)?]));
    }
    let mut names = fs::read_dir(path)?.map(|e| e.map(|e| e.file_name())).collect::<Result<Vec<_>, _>>()?;
    names.sort();
    let mut all = key(None, &[b"dir", &mode]);
    for n in names {
        all = key(Some(&all), &[n.as_bytes(), &hash_source(&path.join(&n))?]);
    }
    Ok(all)
}

/// The store as a build sees it: it reads from both, and writes here.
pub struct BuildStore {
    store: DirStore,
    cache: DirStore,
}

impl Store for BuildStore {
    fn get(&self, d: &Digest) -> Option<Vec<u8>> {
        self.store.get(d).or_else(|| self.cache.get(d))
    }
    fn put(&self, data: &[u8]) -> Digest {
        let d = subimago_machine::vfs::sha256::sha256(data);
        // What the store has already takes no more room.
        let _ = fs::hard_link(self.store.0.join(hex(&d)), self.cache.0.join(hex(&d)));
        if self.cache.has(&d) { d } else { self.cache.put(data) }
    }
    fn has(&self, d: &Digest) -> bool {
        self.store.has(d) || self.cache.has(d)
    }
}

pub struct Cache {
    store: PathBuf,
    dir: PathBuf,
    /// Held while in use, so that nobody cleans up under a build.
    lock: File,
    /// Which recipe the records are for: they last until its next build.
    recipe: String,
}

impl Cache {
    pub fn open(store: &Path, recipe: &Path) -> Result<Self, String> {
        let dir = store.join(".build");
        let bad = |e: io::Error| format!("{}: {e}", dir.display());
        fs::create_dir_all(&dir).map_err(bad)?;
        let lock = File::create(dir.join("lock")).map_err(bad)?;
        lock.lock_shared().map_err(bad)?;
        let recipe = recipe.canonicalize().unwrap_or(recipe.into()).display().to_string();
        Ok(Self { store: store.into(), dir, lock, recipe })
    }

    pub fn store(&self) -> BuildStore {
        BuildStore { store: DirStore(self.store.clone()), cache: DirStore(self.dir.clone()) }
    }

    /// `Some(None)`: there were no changes. A record whose data is gone, or damaged, is none.
    fn read(&self, kind: &str, key: &Digest, store: &dyn Store) -> Option<Option<Digest>> {
        let text = fs::read_to_string(self.dir.join(format!("{kind}-{}", hex(key)))).ok()?;
        let line = text.lines().next()?;
        if line == "-" {
            return Some(None);
        }
        let d = parse_hex(line)?;
        let m = manifest(store, &d)?;
        m.entries.iter().flat_map(|e| e.kind.chunks()).all(|c| store.has(&c.0)).then_some(Some(d))
    }
    fn write(&self, kind: &str, key: &Digest, d: Option<Digest>) -> io::Result<()> {
        let (file, tmp) = (self.dir.join(format!("{kind}-{}", hex(key))), self.dir.join(format!(".tmp-{}", std::process::id())));
        fs::write(&tmp, format!("{}\n{}\n", d.map_or("-".into(), |d| hex(&d)), self.recipe))?;
        fs::rename(tmp, file)
    }

    /// The changes up to a step, to mount as a draft.
    pub fn step(&self, key: &Digest) -> Option<Option<Digest>> {
        self.read("step", key, &self.store())
    }
    pub fn save_step(&self, key: &Digest, d: Option<Digest>) {
        let _ = self.write("step", key, d); // the next build is slower, that is all
    }
    /// The layer a whole recipe gave, if the store still has it.
    pub fn layer(&self, key: &Digest) -> Option<Option<Digest>> {
        self.read("layer", key, &DirStore(self.store.clone()))
    }

    /// Put a finished layer in the store, its manifest last.
    pub fn publish(&self, key: Option<&Digest>, d: Option<Digest>) -> Result<(), String> {
        if let Some(d) = d {
            let m = manifest(&self.store(), &d).ok_or("the new layer is damaged")?;
            let chunks: HashSet<Digest> = m.entries.iter().flat_map(|e| e.kind.chunks()).map(|c| c.0).collect();
            for c in chunks.iter().chain([&d]) {
                self.link(c).map_err(|e| format!("could not save the layer: {}: {e}", self.store.join(hex(c)).display()))?;
            }
        }
        if let Some(key) = key {
            let _ = self.write("layer", key, d);
        }
        Ok(())
    }
    fn link(&self, d: &Digest) -> io::Result<()> {
        let (from, to) = (self.dir.join(hex(d)), self.store.join(hex(d)));
        if to.exists() {
            return Ok(());
        }
        // New to the store, whatever its age here: what is old there and in no layer gets cleaned up.
        File::options().append(true).open(&from)?.set_modified(SystemTime::now())?;
        match fs::hard_link(&from, &to) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
                let tmp = self.store.join(format!(".tmp-{}", hex(d)));
                fs::copy(&from, &tmp)?;
                fs::rename(tmp, to)
            }
            _ => Ok(()),
        }
    }

    /// After a build: forget what its recipe no longer leads to, and recipes that are gone.
    pub fn tidy(self, keys: &[Digest]) {
        let keep: HashSet<String> = keys.iter().map(hex).collect();
        for e in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let file = e.file_name().to_string_lossy().into_owned();
            let Some((_, key)) = file.split_once('-').filter(|(kind, _)| matches!(*kind, "step" | "layer")) else { continue };
            let text = fs::read_to_string(e.path()).unwrap_or_default();
            let recipe = text.lines().nth(1).unwrap_or("");
            if (recipe == self.recipe && !keep.contains(key)) || !Path::new(recipe).exists() {
                let _ = fs::remove_file(e.path());
            }
        }
        let _ = self.lock.unlock();
        sweep(&self.dir);
    }
}

fn manifest(store: &dyn Store, d: &Digest) -> Option<Manifest> {
    subimago_machine::vfs::layer::fetch(store, d).ok().and_then(|data| Manifest::decode(&data, &Limits::default()).ok())
}

/// Remove the data no saved step needs. Not while a build runs: another time will do.
fn sweep(dir: &Path) {
    let Ok(lock) = File::create(dir.join("lock")) else { return };
    if lock.try_lock().is_err() {
        return;
    }
    let files: Vec<String> = fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let store = DirStore(dir.into());
    let mut used = HashSet::new();
    for d in files.iter().filter(|f| f.starts_with("step-")).filter_map(|f| parse_hex(fs::read_to_string(dir.join(f)).ok()?.lines().next()?)) {
        if let Some(m) = manifest(&store, &d) {
            used.extend(m.entries.iter().flat_map(|e| e.kind.chunks()).map(|c| c.0));
            used.insert(d);
        }
    }
    for f in files {
        if parse_hex(&f).map_or(f.starts_with(".tmp-"), |d| !used.contains(&d)) {
            let _ = fs::remove_file(dir.join(f));
        }
    }
}

/// Forget everything builds have saved. Returns the bytes freed, without what the store's layers have in common with it.
pub fn clear(store: &Path) -> Result<u64, String> {
    use std::os::unix::fs::MetadataExt;
    let dir = store.join(".build");
    if !dir.exists() {
        return Ok(0);
    }
    let bad = |e: io::Error| format!("{}: {e}", dir.display());
    let lock = File::create(dir.join("lock")).map_err(bad)?;
    lock.try_lock().map_err(|_| "a build is running")?;
    let mut freed = 0;
    for e in fs::read_dir(&dir).map_err(bad)?.flatten().filter(|e| e.file_name() != "lock") {
        let md = e.metadata().map_err(bad)?;
        fs::remove_file(e.path()).map_err(bad)?;
        freed += if md.nlink() == 1 { md.len() } else { 0 };
    }
    Ok(freed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use subimago_machine::vfs::tree::{file_entry, put_layer};

    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn temp(test: &str) -> Temp {
        let dir = std::env::temp_dir().join(format!("subimago-cache-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("store")).unwrap();
        fs::write(dir.join("r.recipe"), "").unwrap();
        Temp(dir)
    }

    #[test]
    fn a_source_hash_covers_names_contents_modes_and_links() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let t = temp("hash");
        let d = t.0.join("src");
        fs::create_dir_all(d.join("sub")).unwrap();
        fs::write(d.join("sub/a"), "one").unwrap();
        let mut seen = HashSet::from([hash_source(&d).unwrap()]);
        assert_eq!(hash_source(&d).unwrap(), *seen.iter().next().unwrap(), "stable");
        let mut changed = |what: &str| assert!(seen.insert(hash_source(&d).unwrap()), "{what}");
        fs::write(d.join("sub/a"), "two").unwrap();
        changed("contents");
        fs::rename(d.join("sub/a"), d.join("sub/b")).unwrap();
        changed("a name");
        fs::set_permissions(d.join("sub/b"), fs::Permissions::from_mode(0o755)).unwrap();
        changed("a mode");
        symlink("sub/b", d.join("l")).unwrap();
        changed("a link");
        fs::create_dir(d.join("empty")).unwrap();
        changed("an empty directory");
        assert_ne!(key(None, &[b"ab", b"c"]), key(None, &[b"a", b"bc"]));
    }

    #[test]
    fn steps_stay_out_of_the_store_until_a_layer_is_done() {
        let t = temp("steps");
        let (dir, recipe) = (t.0.join("store"), t.0.join("r.recipe"));
        let files = |d: &Path| fs::read_dir(d).unwrap().flatten().filter(|e| parse_hex(&e.file_name().to_string_lossy()).is_some()).count();
        let (k1, k2, k3) = (key(None, &[b"1"]), key(None, &[b"2"]), key(None, &[b"3"]));
        let c = Cache::open(&dir, &recipe).unwrap();
        let s = c.store();
        let step = put_layer(&s, vec![file_entry(&s, "a", b"kept", 0o644), file_entry(&s, "tmp", b"dropped", 0o644)], None);
        c.save_step(&k1, Some(step));
        c.save_step(&k2, None);
        assert_eq!((c.step(&k1), c.step(&k2), c.step(&k3)), (Some(Some(step)), Some(None), None));
        assert_eq!((files(&dir), files(&dir.join(".build"))), (0, 3), "nothing in the store yet");
        assert!(clear(&dir).is_err(), "in use");
        let done = put_layer(&s, vec![file_entry(&s, "a", b"kept", 0o644)], None);
        c.publish(Some(&k3), Some(done)).unwrap();
        assert_eq!((files(&dir), c.layer(&k3)), (2, Some(Some(done))));
        fs::remove_file(dir.join(hex(&done))).unwrap();
        assert_eq!(c.layer(&k3), None, "it was removed since");

        // The next build of the recipe goes another way.
        c.tidy(&[k2]);
        let c = Cache::open(&dir, &recipe).unwrap();
        assert_eq!((c.step(&k1), c.step(&k2), files(&dir.join(".build"))), (None, Some(None), 0));

        // Damaged or missing data: as if the step had not been saved.
        let step = put_layer(&s, vec![file_entry(&s, "b", b"data", 0o644)], None);
        c.save_step(&k1, Some(step));
        assert!(c.step(&k1).is_some());
        fs::remove_file(dir.join(".build").join(hex(&s.put(b"data")))).unwrap();
        assert_eq!(c.step(&k1), None);
        drop(c);
        // A program that another test starts right now holds our files, and so the lock, until it runs.
        let freed = (0..500).find_map(|_| clear(&dir).map_err(|_| std::thread::sleep(std::time::Duration::from_millis(10))).ok());
        assert!(freed.expect("the lock is free") > 0);
        assert_eq!(fs::read_dir(dir.join(".build")).unwrap().count(), 1, "the lock");
    }
}
