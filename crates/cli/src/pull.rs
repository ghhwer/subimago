//! Pulling what a project uses and did not make: the kernel, with its initramfs, and the bases. Each has a version of its own
//! (`kernel-and-bases/manifest.toml`), and all of them are files of one release on GitHub. `run`, `build`, `push` and `sync` pull one the first
//! time it is used, and write in `subimago.lock` which it was. From then on that is the one, until somebody asks for another.
//!
//! Where one comes from need not be trusted if its checksum is known: from the lock file, or, for the versions this command line was
//! released with, from when it was built. Any other goes by the `.sha256` next to it, once.
//!
//! What somebody built is theirs: a kernel or a base that was not downloaded is used as it is, and is not in the lock file. One that is in the
//! lock file is used only if it is what the lock file says: a base by the digest of its layer (what is in a layer is checked when it is read), the
//! kernel by what its files are in the archive.
//!
//! `curl` and `tar` do the work, which every system we build for has.

use crate::config::{self, Config, STATE_DIR};
use crate::lock::{Lock, Locked, KERNEL, LOCK_FILE};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;
use subimago_machine::vfs::sha256::sha256;
use subimago_machine::vfs::{hex, parse_hex};
use subimago_store::toml::pairs;
use subimago_store::{base_of, INITRAMFS};
use subimago_term::format::{rate, size};
use subimago_term::progress::{self, Status};
use subimago_term::style::{fancy, Stream};
use crate::SAY;

const MANIFEST: &str = include_str!(concat!(env!("OUT_DIR"), "/manifest.toml"));
const DOWNLOADS: &str = "https://github.com/ghhwer/subimago/releases/download";
/// The environment variable with another place, a folder or an address, for trying builds that are not public. `scripts/install.sh` reads it too.
const DOWNLOADS_FROM: &str = "SUBIMAGO_DOWNLOADS";
/// The release that has every version of the kernel and the bases.
const RELEASE: &str = "kernel-and-bases";
/// In the state: a file for each of them that was downloaded, with its version and the checksum of its archive.
const MARKS: &str = "pulled";
/// What the mark says while the files are being replaced.
const UNFINISHED: &str = "unfinished";
const KERNEL_FILES: [&str; 2] = ["Image", INITRAMFS];

fn at<T>(path: &Path, r: std::io::Result<T>) -> Result<T, String> {
    r.map_err(|e| format!("{}: {e}", path.display()))
}

fn run(program: &str, args: &[&std::ffi::OsStr]) -> Result<(), String> {
    match Command::new(program).args(args).status() {
        Ok(s) if s.success() => Ok(()),
        Ok(_) => Err(format!("{program} failed")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!("{program} is needed for this, and it is not installed")),
        Err(e) => Err(format!("{program}: {e}")),
    }
}

/// An unpacked archive must be files and folders: a link would have us read or copy what is elsewhere on this machine.
fn plain(path: &Path) -> Result<(), String> {
    let kind = at(path, std::fs::symlink_metadata(path))?.file_type();
    if kind.is_dir() {
        at(path, std::fs::read_dir(path))?.try_for_each(|e| plain(&at(path, e)?.path()))
    } else if kind.is_file() {
        Ok(())
    } else {
        Err(format!("the archive is damaged: {} is not a file or a folder", path.file_name().unwrap_or_default().to_string_lossy()))
    }
}

/// Removed when it goes out of scope.
struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Copy `name` from a folder or an address.
fn fetch(from: &str, name: &str, to: &Path) -> Result<PathBuf, String> {
    let file = to.join(name);
    if from.contains("://") {
        let url = format!("{from}/{name}");
        if name.ends_with(".sha256") { run("curl", &["-fsSL".as_ref(), "--retry".as_ref(), "3".as_ref(), "-o".as_ref(), file.as_ref(), "--".as_ref(), url.as_ref()]) } else { download(&url, name, &file) }.map_err(|e| format!("cannot download {url}: {e}"))?;
    } else {
        let source = Path::new(from).join(name);
        at(&source, std::fs::copy(&source, &file))?;
    }
    Ok(file)
}

/// Get `url` into `file`. On a terminal a line of ours says how far it is, and in a log curl's does.
fn download(url: &str, name: &str, file: &Path) -> Result<(), String> {
    let get = |how: &str| run("curl", &[how.as_ref(), "--retry".as_ref(), "3".as_ref(), "-o".as_ref(), file.as_ref(), "--".as_ref(), url.as_ref()]);
    if !fancy(Stream::Err) {
        return run("curl", &["-fL".as_ref(), "--retry".as_ref(), "3".as_ref(), "--progress-bar".as_ref(), "-o".as_ref(), file.as_ref(), "--".as_ref(), url.as_ref()]);
    }
    let total = length(url);
    let here = || std::fs::metadata(file).map_or(0, |m| m.len());
    let began = Instant::now();
    progress::wait(|| Status { what: format!("downloading {name}"), bytes: Some((here(), total)) }, || get("-fsSL"))?;
    let took = began.elapsed();
    SAY.ok(&format!("downloaded {name}, {} in {:.1}s, {}", size(here()), took.as_secs_f64(), rate(here(), took)));
    Ok(())
}

/// How long the file at `url` says it is. Only for showing how far a download is.
fn length(url: &str) -> Option<u64> {
    let head = Command::new("curl").args(["-fsSIL", "--max-time", "10", "--", url]).output().ok().filter(|o| o.status.success())?;
    // The last one: those before it are of the answers that sent us on.
    let lines = String::from_utf8_lossy(&head.stdout).to_ascii_lowercase();
    lines.lines().rev().find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok()).filter(|n| *n > 0)
}

/// The line of `name` in a file with checksums.
fn listed(sums: &str, name: &str) -> Option<String> {
    let mut lines = sums.lines().filter_map(|l| l.split_once("  "));
    lines.find(|(_, n)| *n == name).map(|(d, _)| d.to_string()).filter(|d| parse_hex(d).is_some())
}

/// Write a file so that whoever reads it sees the old one or the new one.
fn replace(from: &Path, to: &Path) -> Result<(), String> {
    let dir = to.parent().expect("a file is in a directory");
    at(dir, std::fs::create_dir_all(dir))?;
    let new = to.with_file_name(format!(".tmp-{}-{}", std::process::id(), to.file_name().expect("has a name").to_string_lossy()));
    at(&new, std::fs::copy(from, &new))?;
    at(to, std::fs::rename(&new, to))
}

fn files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out: Vec<_> = at(dir, std::fs::read_dir(dir))?.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
    out.sort();
    Ok(out)
}

/// The digest that a file has in it.
fn read_digest(file: &Path) -> Result<String, String> {
    let text = at(file, std::fs::read_to_string(file))?.trim().to_string();
    if parse_hex(&text).is_some() { Ok(text) } else { Err(format!("{}: not a digest", file.display())) }
}

/// `file` is in the place of `called`, which the project uses in this version, and is something else.
fn changed(file: &Path, called: &str, version: &str) -> String {
    format!("{} is not of the {called} {version} that the project uses: it was changed, or built here. `subimago sync --force` puts that one back. To use your own, give the folder with it as --state", file.display())
}

/// What `kernel-and-bases/manifest.toml` says of the kernel or a base: its version and, if that was published, the checksum of its archive.
fn manifest(text: &str, name: &str) -> (String, Option<String>) {
    let all = pairs(text, Path::new("kernel-and-bases/manifest.toml")).expect("it is ours");
    let get = |setting: &str| all.iter().find(|(_, key, _)| *key == format!("{name}.{setting}")).map(|(.., v)| v.to_string());
    (get("version").expect("each has one"), get("archive"))
}

/// The state folder, with a `.gitignore` that ignores all of it, and the store in it.
pub fn prepare(state: &Path) -> Result<(), String> {
    let new = !state.exists();
    let store = state.join("store");
    at(&store, std::fs::create_dir_all(&store))?;
    // Only in a folder of our own: in another there may be files that belong in git.
    let ignore = state.join(".gitignore");
    if (new || state.ends_with(STATE_DIR)) && !ignore.exists() {
        at(&ignore, std::fs::write(&ignore, "# made by Subimago: this folder can be made again\n*\n"))?;
    }
    Ok(())
}

/// The kernel or a base, as the project calls it: `kernel`, `alpine` or `alpine:3.25.1`.
struct Part<'a> {
    called: &'a str,
    /// Without the version.
    name: &'a str,
    /// The version it must have, if the project says so.
    version: Option<String>,
}

pub struct Pull<'a> {
    state: &'a Path,
    /// Where the lock file is. There is none outside a project.
    project: Option<&'a Path>,
    /// The version that the project's file names.
    kernel: Option<String>,
    from: String,
    cache: Option<PathBuf>,
    manifest: &'a str,
    /// Replace what somebody built, and what is damaged.
    pub force: bool,
    /// Go to the versions that this command line was released with.
    pub upgrade: bool,
}

impl<'a> Pull<'a> {
    pub fn new(state: &'a Path, config: &'a Config, from: Option<&str>) -> Self {
        let from = from.map(String::from).or_else(|| std::env::var(DOWNLOADS_FROM).ok().filter(|v| !v.is_empty())).unwrap_or(DOWNLOADS.into());
        Self { state, project: config.project(), kernel: config.kernel(), from: from.trim_end_matches('/').into(), cache: config::cache_dir(), manifest: MANIFEST, force: false, upgrade: false }
    }

    /// Have the kernel in the state. Returns whether that took a pull.
    pub fn kernel(&self) -> Result<bool, String> {
        self.pull(&Part { called: KERNEL, name: KERNEL, version: self.kernel.clone() })
    }

    /// Have a base in the store, by the name that `what` is. Anything else is not pulled, and nothing is done.
    pub fn base(&self, what: &str) -> Result<bool, String> {
        match base_of(what) {
            Some((name, version)) => self.pull(&Part { called: what, name, version: version.map(String::from) }),
            None => Ok(false),
        }
    }

    /// Have all that the lock file names.
    pub fn locked(&self) -> Result<Vec<String>, String> {
        let bases: Vec<String> = self.lock()?.0.into_keys().filter(|i| i != KERNEL).collect();
        bases.iter().try_for_each(|b| self.base(b).map(|_| ()))?;
        Ok(bases)
    }

    fn lock(&self) -> Result<Lock, String> {
        self.project.map_or(Ok(Lock::default()), Lock::load)
    }

    fn mark(&self, i: &Part) -> PathBuf {
        self.state.join(MARKS).join(i.called)
    }

    fn name_file(&self, called: &str) -> PathBuf {
        self.state.join("store/names").join(format!("{called}.digest"))
    }

    /// The layer that a base's name is of, if both are there.
    fn digest(&self, i: &Part) -> Option<String> {
        read_digest(&self.name_file(i.called)).ok().filter(|d| self.state.join("store").join(d).is_file())
    }

    fn is_there(&self, i: &Part) -> bool {
        if i.name == KERNEL { KERNEL_FILES.iter().all(|f| self.state.join(f).is_file()) } else { self.digest(i).is_some() }
    }

    fn pull(&self, i: &Part) -> Result<bool, String> {
        let lock = self.lock()?;
        let (mark, there) = (std::fs::read_to_string(self.mark(i)).ok(), self.is_there(i));
        let known = lock.0.get(i.called);
        if mark.is_none() && there && !self.force && known.is_none() {
            return Ok(false); // somebody built it
        }
        let locked = known;
        if let (Some(wanted), Some(l), false) = (&i.version, known, self.upgrade) {
            if *wanted != l.version {
                return Err(format!("the project is to use the {} {wanted}, and {LOCK_FILE} has {}: `subimago sync --upgrade` changes that", i.name, l.version));
            }
        }
        let known = known.filter(|_| !self.upgrade);
        let (released, released_sum) = manifest(self.manifest, i.name);
        let version = i.version.clone().or(known.map(|l| l.version.clone())).unwrap_or(released.clone());
        let own_sum = released_sum.filter(|_| version == released);
        if let (Some(own), Some(l)) = (&own_sum, known) {
            if *own != l.archive {
                return Err(format!("{LOCK_FILE} has the checksum {} for the {} {version}, which is {own}. Get the file back from git, or delete it and run `subimago sync`", l.archive, i.name));
            }
        }
        // What is there may be the right one. It was checked when it came, so its checksum will do if nothing else says one.
        // Without a mark, that is what the lock file has, if the check below agrees.
        let has = mark.as_deref().map_or_else(|| locked.filter(|_| there).map(|l| (l.version.as_str(), l.archive.as_str())), |m| m.trim().split_once(' '));
        let (has_version, has_sum) = has.unwrap_or_default();
        let sum = known.map(|l| l.archive.clone()).or(own_sum);
        let same_layer = known.is_none_or(|l| l.digest.is_none() || l.digest == self.digest(i));
        let right = there && has_version == version && sum.as_ref().is_none_or(|s| s == has_sum) && same_layer;
        // What runs is what the lock file names, or what was downloaded: nothing else passes for it.
        if there && !self.force && self.project.is_some() {
            if let (None, Some(l)) = (&mark, locked) {
                if l.digest.is_some() && l.digest != self.digest(i) {
                    return Err(changed(&self.name_file(i.called), i.called, &l.version));
                }
            }
            if i.name == KERNEL && (mark.is_none() || right) {
                self.check_kernel(has_version, has_sum)?;
            }
        }
        let sum = if right && !self.force { has_sum.to_string() } else { self.get(i, &version, sum, known.and_then(|l| l.digest.as_deref()))? };
        let new = Locked { version, archive: sum, digest: if i.name == KERNEL { None } else { self.digest(i) } };
        if let Some(dir) = self.project.filter(|_| lock.0.get(i.called) != Some(&new)) {
            let said = format!("locked {} {} in {LOCK_FILE}", i.name, new.version);
            if Lock::add(dir, i.called, new, self.upgrade)? {
                SAY.info(&said);
            }
        }
        Ok(!right || self.force)
    }

    /// Whether the kernel's files are those in the archive with the checksum `sum`.
    fn check_kernel(&self, version: &str, sum: &str) -> Result<(), String> {
        let unpacked = if KERNEL_FILES.iter().all(|f| self.kept_file(sum, f).is_some_and(|k| k.is_file())) {
            None
        } else {
            let (temp, new, _) = self.unpack(KERNEL, version, Some(sum.into())).map_err(|e| format!("cannot check the kernel in {}: {e}", self.state.display()))?;
            self.keep_kernel(&new, sum);
            Some((temp, new))
        };
        let read = |file: &Path| at(file, std::fs::read(file));
        for name in KERNEL_FILES {
            let right = unpacked.as_ref().map(|(_, new)| new.join(name)).or_else(|| self.kept_file(sum, name)).expect("one or the other");
            let file = self.state.join(name);
            if read(&file)? != read(&right)? {
                return Err(changed(&file, KERNEL, version));
            }
        }
        Ok(())
    }

    /// A file of the kernel as the archive has it: next to the downloads, not in the state, which is what is checked.
    fn kept_file(&self, sum: &str, name: &str) -> Option<PathBuf> {
        Some(self.cache.as_ref()?.join(format!("subimago-{sum}-{name}.kernel")))
    }

    /// Keep the files in `new`, an unpacked archive, so that it is not unpacked for every command.
    fn keep_kernel(&self, new: &Path, sum: &str) {
        for name in KERNEL_FILES {
            if let Some(Err(e)) = self.kept_file(sum, name).map(|kept| replace(&new.join(name), &kept)) {
                SAY.warn(&format!("the next command will unpack the kernel again: {e}"));
            }
        }
    }

    /// The archive, unpacked in a folder of its own, and its checksum.
    fn unpack(&self, name: &str, version: &str, sum: Option<String>) -> Result<(Temp, PathBuf, String), String> {
        prepare(self.state)?;
        let temp = Temp(self.state.join(format!(".pull-{}", std::process::id())));
        at(&temp.0, std::fs::create_dir(&temp.0))?;
        let folder = format!("subimago-{name}-{version}");
        let (archive, sum) = self.archive(&folder, sum, &temp.0)?;
        run("tar", &["-xzf".as_ref(), archive.as_ref(), "-C".as_ref(), temp.0.as_ref()])?;
        let new = temp.0.join(folder);
        plain(&new)?; // before anything in it is read
        Ok((temp, new, sum))
    }

    /// Download the kernel or a base and put it in place. Returns the checksum of its archive.
    fn get(&self, i: &Part, version: &str, sum: Option<String>, layer: Option<&str>) -> Result<String, String> {
        let (_temp, new, sum) = self.unpack(i.name, version, sum)?;
        let digest = if i.name == KERNEL { None } else { Some(read_digest(&new.join("store/names").join(format!("{}.digest", i.name)))?) };
        if layer.is_some() && layer != digest.as_deref() {
            return Err(format!("{LOCK_FILE} has another layer for {} than the archive it names. Get the file back from git, or delete it and run `subimago sync`", i.called));
        }
        // Not until everything is in place does the mark say so.
        let mark = self.mark(i);
        at(&mark, std::fs::create_dir_all(self.state.join(MARKS)).and_then(|_| std::fs::write(&mark, UNFINISHED)))?;
        self.install(i, &new, digest.as_deref())?;
        if i.name == KERNEL {
            self.keep_kernel(&new, &sum);
        }
        at(&mark, std::fs::write(&mark, format!("{version} {sum}\n")))?;
        Ok(sum)
    }

    /// The archive and its checksum: from the cache if it is there, or else downloaded, and then the cache has it too.
    fn archive(&self, folder: &str, sum: Option<String>, temp: &Path) -> Result<(PathBuf, String), String> {
        let (from, name) = (&format!("{}/{RELEASE}", self.from), &format!("{folder}.tar.gz"));
        let expected = match sum {
            Some(d) => d,
            None => {
                let sums = fetch(from, &format!("{folder}.sha256"), temp)?;
                listed(&at(&sums, std::fs::read_to_string(&sums))?, name).ok_or_else(|| format!("{folder}.sha256 does not list {name}"))?
            }
        };
        let kept = self.cache.as_ref().map(|c| c.join(name));
        if let Some(kept) = kept.as_ref().filter(|k| std::fs::read(k).is_ok_and(|data| hex(&sha256(&data)) == expected)) {
            SAY.info(&format!("{name} was downloaded before"));
            return Ok((kept.clone(), expected));
        }
        SAY.info(&format!("getting {name} from {from}"));
        let file = fetch(from, name, temp)?;
        let got = hex(&sha256(&at(&file, std::fs::read(&file))?));
        if got != expected {
            return Err(format!("{name} is not the right file: its SHA-256 is {got}, not {expected}. Nothing was changed"));
        }
        if let Some(Err(e)) = kept.map(|k| replace(&file, &k)) {
            SAY.warn(&format!("the next project will download it again: {e}"));
        }
        Ok((file, expected))
    }

    /// Put what is in `new`, an unpacked archive, into the state. A base's name goes last: it says that all of it is there.
    fn install(&self, i: &Part, new: &Path, digest: Option<&str>) -> Result<(), String> {
        let licenses = new.join("licenses");
        let mut dirs = vec![licenses.clone()];
        while let Some(dir) = dirs.pop() {
            for f in files(&dir)? {
                replace(&f, &self.state.join("licenses").join(i.name).join(f.strip_prefix(&licenses).expect("is in it")))?;
            }
            dirs.extend(at(&dir, std::fs::read_dir(&dir))?.flatten().map(|e| e.path()).filter(|p| p.is_dir()));
        }
        let Some(digest) = digest else {
            return [INITRAMFS, "Image"].iter().try_for_each(|name| replace(&new.join(name), &self.state.join(name)));
        };
        let data = files(&new.join("store"))?;
        for f in &data {
            let name = f.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if parse_hex(name).is_none_or(|d| std::fs::read(f).map_or(true, |bytes| sha256(&bytes) != d)) {
                return Err(format!("the archive is damaged: {name}"));
            }
            // One of this name may be damaged, and is replaced.
            replace(f, &self.state.join("store").join(name))?;
        }
        if !data.iter().any(|f| f.ends_with(digest)) {
            return Err(format!("the archive is damaged: it lacks {digest}"));
        }
        replace(&new.join("store/names").join(format!("{}.digest", i.name)), &self.name_file(i.called))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    const OURS: &str = "[kernel]\nversion = \"6.1-1\"\n[alpine]\nversion = \"3.1\"\n[hello]\nversion = \"1\"\n";

    /// An archive as `kernel-and-bases/pack.py` makes it. Returns the digest of its layer, or of the kernel.
    fn archive(from: &Path, name: &str, version: &str, content: &[u8]) -> String {
        let (dir, folder) = (from.join(RELEASE), format!("subimago-{name}-{version}"));
        let top = dir.join(&folder);
        std::fs::create_dir_all(top.join("licenses/x")).unwrap();
        let d = hex(&sha256(content));
        let put = |path: &str, data: &[u8]| {
            std::fs::create_dir_all(top.join(path).parent().unwrap()).unwrap();
            std::fs::write(top.join(path), data).unwrap();
        };
        put("licenses/x/COPYING", b"GPL");
        if name == KERNEL {
            put("Image", content);
            put(INITRAMFS, b"initramfs");
        } else {
            put(&format!("store/{d}"), content);
            put(&format!("store/names/{name}.digest"), d.as_bytes());
        }
        let file = dir.join(format!("{folder}.tar.gz"));
        run("tar", &["-czf".as_ref(), file.as_ref(), "-C".as_ref(), dir.as_ref(), folder.as_ref()]).unwrap();
        std::fs::remove_dir_all(top).unwrap();
        std::fs::write(dir.join(format!("{folder}.sha256")), format!("{}  {folder}.tar.gz\n", sum(from, name, version))).unwrap();
        d
    }

    fn sum(from: &Path, name: &str, version: &str) -> String {
        hex(&sha256(&std::fs::read(from.join(format!("{RELEASE}/subimago-{name}-{version}.tar.gz"))).unwrap()))
    }

    struct Project {
        t: Temp,
        state: PathBuf,
        from: PathBuf,
    }

    impl Project {
        fn new(what: &str) -> Self {
            let t = Temp(std::env::temp_dir().join(format!("subimago-pull-{what}-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&t.0);
            std::fs::create_dir_all(&t.0).unwrap();
            let (state, from) = (t.0.join(STATE_DIR), t.0.join("from"));
            archive(&from, KERNEL, "6.1-1", b"kernel");
            archive(&from, "alpine", "3.1", b"alpine");
            Self { t, state, from }
        }
        fn pull(&self) -> Pull<'_> {
            Pull { state: &self.state, project: Some(&self.t.0), kernel: None, from: self.from.display().to_string(), cache: None, manifest: OURS, force: false, upgrade: false }
        }
        fn lock(&self) -> Vec<(String, String)> {
            Lock::load(&self.t.0).unwrap().0.into_iter().map(|(n, l)| (n, l.version)).collect()
        }
        fn read(&self, path: &str) -> String {
            std::fs::read_to_string(self.t.0.join(path)).unwrap()
        }
    }

    fn pair(a: &str, b: &str) -> (String, String) {
        (a.into(), b.into())
    }

    #[test]
    fn the_manifest_names_a_version_of_each() {
        for name in [KERNEL].iter().chain(&subimago_store::BASES) {
            let (version, archive) = manifest(MANIFEST, name);
            subimago_store::check_pulled_version(&version).unwrap();
            assert!(archive.is_none_or(|a| parse_hex(&a).is_some()), "{name}");
        }
    }

    #[test]
    fn only_what_is_used_is_pulled_and_locked() {
        let p = Project::new("use");
        let pull = || Pull { cache: Some(p.t.0.join("cache")), ..p.pull() };
        assert!(pull().base("alpine").unwrap());
        assert_eq!(p.lock(), [pair("alpine", "3.1")]);
        assert!(!p.state.join("Image").exists());
        assert!(pull().kernel().unwrap());
        assert_eq!(p.lock(), [pair("alpine", "3.1"), pair(KERNEL, "6.1-1")]);
        assert_eq!((p.read(".subimago/Image"), p.read(".subimago/licenses/kernel/x/COPYING")), ("kernel".into(), "GPL".into()));
        assert!(p.read(".subimago/.gitignore").ends_with("\n*\n"));
        // Once. And a layer of the project is not pulled.
        std::fs::remove_dir_all(&p.from).unwrap();
        assert!(!pull().base("alpine").unwrap() && !pull().kernel().unwrap() && !pull().base("python").unwrap());
        assert!(pull().base("hello").unwrap_err().contains("No such file"));
        assert_eq!(p.lock().len(), 2);
        // The lock file can be made again from what is there.
        let before = p.read(LOCK_FILE);
        std::fs::remove_file(p.t.0.join(LOCK_FILE)).unwrap();
        pull().base("alpine").and_then(|_| pull().kernel()).unwrap();
        assert_eq!(p.read(LOCK_FILE), before);
        assert_eq!(std::fs::read_dir(&p.state).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(".pull")).count(), 0);
    }

    #[test]
    fn a_version_stays_until_another_is_asked_for() {
        let p = Project::new("upgrade");
        p.pull().base("alpine").unwrap();
        p.pull().kernel().unwrap();
        let (new, newer) = (archive(&p.from, "alpine", "3.2", b"new"), OURS.replace("3.1", "3.2").replace("6.1-1", "6.2-1"));
        archive(&p.from, KERNEL, "6.2-1", b"new kernel");
        // A newer command line changes nothing by itself.
        let after = |upgrade| Pull { manifest: &newer, upgrade, ..p.pull() };
        assert!(!after(false).base("alpine").unwrap());
        // By its version it is another, next to the first.
        p.pull().base("alpine:3.2").unwrap();
        assert_eq!(p.lock(), [pair("alpine", "3.1"), pair("alpine:3.2", "3.2"), pair(KERNEL, "6.1-1")]);
        assert_eq!(p.read(".subimago/store/names/alpine:3.2.digest"), new);
        assert!(after(true).base("alpine").unwrap() && after(true).kernel().unwrap());
        assert_eq!(p.lock(), [pair("alpine", "3.2"), pair("alpine:3.2", "3.2"), pair(KERNEL, "6.2-1")]);
        assert_eq!((p.read(".subimago/store/names/alpine.digest"), p.read(".subimago/Image")), (new, "new kernel".into()));
        // What layers were made on stays.
        assert!(p.state.join("store").join(hex(&sha256(b"alpine"))).exists());

        let old = Pull { kernel: Some("6.1-1".into()), ..p.pull() };
        assert!(old.kernel().unwrap_err().contains("--upgrade"));
        assert!(Pull { upgrade: true, ..old }.kernel().unwrap());
        assert_eq!(p.read(".subimago/Image"), "kernel");
        assert!(p.pull().base("alpine:9").is_err());
    }

    #[test]
    fn a_clone_gets_what_is_locked_and_nothing_else() {
        let p = Project::new("clone");
        p.pull().base("alpine").unwrap();
        p.pull().kernel().unwrap();
        let (lock, kept) = (p.read(LOCK_FILE), p.t.0.join("kept"));
        run("cp", &["-R".as_ref(), p.from.as_ref(), kept.as_ref()]).unwrap();
        std::fs::remove_dir_all(&p.state).unwrap();
        // As a build that went first would leave it, and as after an interruption.
        prepare(&p.state).unwrap();
        assert_eq!(p.pull().locked().unwrap(), ["alpine"]);
        std::fs::write(p.state.join("pulled/alpine"), UNFINISHED).unwrap();
        assert!(p.pull().base("alpine").unwrap());
        assert_eq!(p.read(LOCK_FILE), lock);
        // A layer that is gone is pulled again.
        std::fs::remove_file(p.state.join("store").join(hex(&sha256(b"alpine")))).unwrap();
        assert!(p.pull().base("alpine").unwrap());

        // Another archive of the same version is not what the project uses, wherever it is.
        archive(&p.from, "alpine", "3.1", b"other");
        std::fs::remove_dir_all(&p.state).unwrap();
        assert!(p.pull().base("alpine").unwrap_err().contains("not the right file"));
        assert!(!p.state.join("store/names").exists());
        let known = format!("{OURS}[alpine]\narchive = \"{}\"\n", sum(&p.from, "alpine", "3.1"));
        assert!(Pull { manifest: &known, ..p.pull() }.base("alpine").unwrap_err().contains("which is"));
        // Another layer than the archive has.
        std::fs::write(p.t.0.join(LOCK_FILE), lock.replace(&hex(&sha256(b"alpine")), &hex(&sha256(b"x")))).unwrap();
        assert!(Pull { from: kept.display().to_string(), ..p.pull() }.base("alpine").unwrap_err().contains("another layer"));
        assert!(!p.state.join("pulled/alpine").exists());
    }

    #[test]
    fn what_somebody_built_is_used_and_kept() {
        let p = Project::new("own");
        std::fs::create_dir_all(&p.state).unwrap();
        for f in ["Image", INITRAMFS] {
            std::fs::write(p.state.join(f), "mine").unwrap();
        }
        assert!(!p.pull().kernel().unwrap());
        assert!(p.lock().is_empty());
        assert!(Pull { force: true, ..p.pull() }.kernel().unwrap());
        assert_eq!((p.read(".subimago/Image"), p.lock()), ("kernel".into(), vec![pair(KERNEL, "6.1-1")]));
    }

    #[test]
    fn what_the_lock_file_names_is_what_is_used() {
        let p = Project::new("verify");
        p.pull().base("alpine").unwrap();
        p.pull().kernel().unwrap();
        let (lock, mark) = (p.read(LOCK_FILE), p.read(".subimago/pulled/kernel"));
        let put = |path: &str, data: &str| std::fs::write(p.state.join(path), data).unwrap();
        let unmark = |name: &str| std::fs::remove_file(p.state.join("pulled").join(name)).unwrap();
        for marked in [true, false] {
            if !marked {
                unmark(KERNEL);
                assert!(!p.pull().kernel().unwrap());
            }
            for (file, was) in [("Image", "kernel"), (INITRAMFS, "initramfs")] {
                put(file, "mine");
                let e = p.pull().kernel().unwrap_err();
                assert!(e.contains(file) && e.contains("--force") && e.contains("--state"), "{e}");
                // Nor does an upgrade put it aside, and nothing is changed.
                assert!(Pull { upgrade: true, ..p.pull() }.kernel().is_err());
                assert_eq!((p.read(&format!(".subimago/{file}")), p.read(LOCK_FILE)), ("mine".into(), lock.clone()));
                put(file, was);
            }
        }
        put("Image", "mine");
        assert!(Pull { force: true, ..p.pull() }.kernel().unwrap());
        assert_eq!((p.read(".subimago/Image"), p.read(".subimago/pulled/kernel")), ("kernel".into(), mark));

        // A base without a mark is the one with the locked layer.
        unmark("alpine");
        assert!(!p.pull().base("alpine").unwrap());
        let other = hex(&sha256(b"mine"));
        put(&format!("store/{other}"), "mine");
        put("store/names/alpine.digest", &other);
        assert!(p.pull().base("alpine").unwrap_err().contains("alpine.digest"));
        assert_eq!(p.read(LOCK_FILE), lock);

        // A lock file is not made of what was changed since it was downloaded.
        std::fs::remove_file(p.t.0.join(LOCK_FILE)).unwrap();
        put("Image", "mine");
        assert!(p.pull().kernel().is_err());
        assert!(!p.t.0.join(LOCK_FILE).exists());
    }

    #[test]
    fn the_kernel_is_unpacked_once_to_be_checked() {
        let p = Project::new("sums");
        let cache = p.t.0.join("cache");
        let pull = || Pull { cache: Some(cache.clone()), ..p.pull() };
        pull().kernel().unwrap();
        let kept = pull().kept_file(&sum(&p.from, KERNEL, "6.1-1"), "Image").unwrap();
        // Without what was kept of it, it is unpacked again, from the archive that was kept.
        std::fs::remove_file(&kept).unwrap();
        std::fs::rename(&p.from, p.t.0.join("away")).unwrap();
        assert!(!pull().kernel().unwrap() && kept.is_file());
        // And with it, the archive is not needed.
        std::fs::remove_file(cache.join("subimago-kernel-6.1-1.tar.gz")).unwrap();
        assert!(!pull().kernel().unwrap());
        std::fs::remove_file(&kept).unwrap();
        assert!(pull().kernel().unwrap_err().contains("cannot check"));
    }

    #[test]
    fn a_download_is_kept_for_the_next_project_and_a_known_one_needs_no_network() {
        let p = Project::new("cache");
        let (cache, file) = (p.t.0.join("cache"), "subimago-alpine-3.1.tar.gz");
        let known = OURS.replace("\"3.1\"", &format!("\"3.1\"\narchive = \"{}\"", sum(&p.from, "alpine", "3.1")));
        let go = |state: &str| Pull { state: &p.t.0.join(state), project: None, cache: Some(cache.clone()), manifest: &known, ..p.pull() }.base("alpine");
        assert!(go("a").unwrap());
        std::fs::rename(&p.from, p.t.0.join("away")).unwrap();
        assert!(go("b").unwrap());
        // A damaged one is not used, but got again.
        std::fs::write(cache.join(file), "junk").unwrap();
        assert!(go("c").unwrap_err().contains("No such file"));
        std::fs::rename(p.t.0.join("away"), &p.from).unwrap();
        assert!(go("c").unwrap());
        // Another file than the command line knows.
        std::fs::remove_dir_all(&cache).unwrap();
        archive(&p.from, "alpine", "3.1", b"other");
        assert!(go("d").unwrap_err().contains("Nothing was changed"));
    }

    /// Make `path` of an archive a link to `to`, and list the archive as it then is.
    fn link(from: &Path, name: &str, version: &str, path: &str, to: &Path) {
        let (dir, folder) = (from.join(RELEASE), format!("subimago-{name}-{version}"));
        let (file, path) = (dir.join(format!("{folder}.tar.gz")), dir.join(&folder).join(path));
        run("tar", &["-xzf".as_ref(), file.as_ref(), "-C".as_ref(), dir.as_ref()]).unwrap();
        std::fs::remove_dir_all(&path).or_else(|_| std::fs::remove_file(&path)).unwrap();
        std::os::unix::fs::symlink(to, &path).unwrap();
        run("tar", &["-czf".as_ref(), file.as_ref(), "-C".as_ref(), dir.as_ref(), folder.as_ref()]).unwrap();
        std::fs::remove_dir_all(dir.join(&folder)).unwrap();
        std::fs::write(dir.join(format!("{folder}.sha256")), format!("{}  {folder}.tar.gz\n", sum(from, name, version))).unwrap();
    }

    #[test]
    fn an_archive_with_a_link_gives_nothing_of_this_machine() {
        let p = Project::new("links");
        let away = p.t.0.join("away");
        std::fs::create_dir_all(away.join("d")).unwrap();
        std::fs::write(away.join("d/secret"), "secret").unwrap();
        std::fs::write(away.join("digest"), hex(&sha256(b"alpine"))).unwrap();
        let (file, folder) = (away.join("d/secret"), away.join("d"));
        for (name, path, to) in [(KERNEL, "Image", &file), (KERNEL, INITRAMFS, &file), (KERNEL, "licenses/x/COPYING", &file), (KERNEL, "licenses/x", &folder), (KERNEL, "licenses", &folder),
                ("alpine", "store/names/alpine.digest", &away.join("digest")), ("alpine", "store", &folder)] {
            std::fs::remove_dir_all(&p.from).unwrap();
            let version = manifest(OURS, name).0;
            archive(&p.from, name, &version, name.as_bytes());
            link(&p.from, name, &version, path, to);
            let e = if name == KERNEL { p.pull().kernel() } else { p.pull().base(name) }.expect_err(path);
            assert!(e.contains("not a file or a folder"), "{path}: {e}");
            assert!(!p.state.join("licenses").exists() && !p.state.join("Image").exists() && p.lock().is_empty(), "{path}");
        }
    }

    #[test]
    fn what_another_command_locks_meanwhile_stays() {
        let p = Project::new("meanwhile");
        // A checksum that does not come until something is written to it, so that one pull waits there with the lock file read.
        let (from, fifo) = (p.t.0.join("slow"), p.t.0.join("slow").join(RELEASE).join("subimago-alpine-3.1.sha256"));
        std::fs::create_dir_all(fifo.parent().unwrap()).unwrap();
        std::fs::copy(p.from.join(RELEASE).join("subimago-alpine-3.1.tar.gz"), fifo.with_file_name("subimago-alpine-3.1.tar.gz")).unwrap();
        run("mkfifo", &[fifo.as_ref()]).unwrap();
        std::thread::scope(|s| {
            let slow = s.spawn(|| Pull { state: &p.t.0.join("other"), from: format!("file://{}", from.display()), ..p.pull() }.base("alpine"));
            let mut sums = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
            p.pull().kernel().unwrap();
            std::io::Write::write_all(&mut sums, std::fs::read(p.from.join(RELEASE).join("subimago-alpine-3.1.sha256")).unwrap().as_slice()).unwrap();
            drop(sums);
            slow.join().unwrap().unwrap();
        });
        assert_eq!(p.lock(), [pair("alpine", "3.1"), pair(KERNEL, "6.1-1")]);
    }

    #[test]
    fn the_lock_file_is_replaced_and_not_written_over() {
        let p = Project::new("atomic");
        p.pull().base("alpine").unwrap();
        let before = p.read(LOCK_FILE);
        std::fs::hard_link(p.t.0.join(LOCK_FILE), p.t.0.join("old")).unwrap();
        p.pull().kernel().unwrap();
        assert_eq!(p.read("old"), before);
        assert_ne!(p.read(LOCK_FILE), before);
    }
}
