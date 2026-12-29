//! `subimago init` starts a project: its file, and the kernel and the bases of this version in its state. `subimago sync` gets what
//! `subimago.lock` says into the state of a project that exists, or changes the lock file when `kernel` in the project's file did.
//!
//! The state is `.subimago` next to the project's file, and has a `.gitignore` that ignores all of it. The archive with the kernel and
//! the bases is kept in `~/.cache/subimago`, so the next project needs no network.
//!
//! Where the archive comes from need not be trusted if its checksum is known: from the lock file, or for the command line's own version
//! from when it was built (`SUBIMAGO_KERNEL_SHA256`, see `scripts/build-downloads.py`). One built from source, or another version that
//! no lock file has yet, goes by the SHA256SUMS next to the archive.
//!
//! `curl` and `tar` do the work, which every system we build for has.

use crate::config::{self, Config, PROJECT_FILE, STATE_DIR};
use crate::lock::{Lock, LOCK_FILE};
use subimago_store::release::check_project_name;
use std::path::{Path, PathBuf};
use std::process::Command;
use subimago_machine::vfs::sha256::sha256;
use subimago_machine::vfs::{hex, parse_hex};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const EXPECTED: Option<&str> = option_env!("SUBIMAGO_KERNEL_SHA256");
const DOWNLOADS: &str = "https://github.com/ghhwer/subimago/releases/download";
/// The environment variable with another place, a folder or an address, for trying builds that are not public. `scripts/install.sh` reads it too.
const DOWNLOADS_FROM: &str = "SUBIMAGO_DOWNLOADS";
use subimago_store::INITRAMFS;
/// Next to the kernel: the checksum of the archive it came from. Without it, the kernel is one that somebody built.
const MARK: &str = "download.sha256";
/// What the mark says while the files are being replaced.
const UNFINISHED: &str = "unfinished";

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
        let url = format!("{}/{name}", from.trim_end_matches('/'));
        run("curl", &["-fL".as_ref(), "--retry".as_ref(), "3".as_ref(), "--progress-bar".as_ref(), "-o".as_ref(), file.as_ref(), "--".as_ref(), url.as_ref()]).map_err(|e| format!("cannot download {url}: {e}"))?;
    } else {
        let source = Path::new(from).join(name);
        at(&source, std::fs::copy(&source, &file))?;
    }
    Ok(file)
}

/// The line of `name` in a SHA256SUMS.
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

/// Put what is in `new`, an unpacked archive, into `kernels` and `store`. The names of the bases go last: they say that all is there.
fn install(new: &Path, kernels: &Path, store: &Path) -> Result<(), String> {
    let data = files(&new.join("store"))?;
    for f in &data {
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if parse_hex(name).is_none_or(|d| std::fs::read(f).map_or(true, |bytes| sha256(&bytes) != d)) {
            return Err(format!("the archive is damaged: {name}"));
        }
        // One of this name may be damaged, and is replaced.
        replace(f, &store.join(name))?;
    }
    let licenses = new.join("licenses");
    let mut dirs = vec![licenses.clone()];
    while let Some(dir) = dirs.pop() {
        for f in files(&dir)? {
            replace(&f, &kernels.join("licenses").join(f.strip_prefix(&licenses).expect("is in it")))?;
        }
        dirs.extend(at(&dir, std::fs::read_dir(&dir))?.flatten().map(|e| e.path()).filter(|p| p.is_dir()));
    }
    for name in [INITRAMFS, "Image"] {
        replace(&new.join(name), &kernels.join(name))?;
    }
    for f in files(&new.join("store/names"))? {
        replace(&f, &store.join("names").join(f.file_name().expect("has a name")))?;
    }
    Ok(())
}

fn archive_name(version: &str) -> String {
    format!("subimago-kernel-and-bases-{version}.tar.gz")
}

/// Whether the file is there and has this checksum.
fn is(file: &Path, sum: &str) -> bool {
    std::fs::read(file).is_ok_and(|data| hex(&sha256(&data)) == sum)
}

/// Which kernel and bases to get: those of a version, and what is known about them.
struct Wanted {
    version: String,
    /// The checksum of the archive.
    sum: Option<String>,
    bases: Option<[String; 2]>,
}

impl Wanted {
    /// Those of a version that no lock file has yet.
    fn new(version: &str) -> Self {
        Self { version: version.into(), sum: EXPECTED.filter(|_| version == VERSION).map(String::from), bases: None }
    }

    fn locked(lock: &Lock) -> Result<Self, String> {
        if let Some(own) = Self::new(&lock.version).sum.filter(|own| *own != lock.archive) {
            return Err(format!("{LOCK_FILE} has the checksum {} for the kernel of {}, which is {own}. Get the file back from git, or delete it and run `subimago sync`", lock.archive, lock.version));
        }
        Ok(Self { version: lock.version.clone(), sum: Some(lock.archive.clone()), bases: Some(lock.bases.clone()) })
    }
}

/// The archive and its checksum: from the cache if it is there, or from `from`, and then the cache has it too.
fn archive(want: &Wanted, from: &str, cache: Option<&Path>, temp: &Path) -> Result<(PathBuf, String), String> {
    let name = archive_name(&want.version);
    let expected = match &want.sum {
        Some(d) => d.clone(),
        None => {
            let sums = fetch(from, "SHA256SUMS", temp)?;
            listed(&at(&sums, std::fs::read_to_string(&sums))?, &name).ok_or_else(|| format!("SHA256SUMS does not list {name}"))?
        }
    };
    let kept = cache.map(|c| c.join(&name));
    if let Some(kept) = kept.as_ref().filter(|k| is(k, &expected)) {
        eprintln!("subimago: {name} was downloaded before");
        return Ok((kept.clone(), expected));
    }
    eprintln!("subimago: getting {name} from {from}");
    let file = fetch(from, &name, temp)?;
    let got = hex(&sha256(&at(&file, std::fs::read(&file))?));
    if got != expected {
        return Err(format!("{name} is not the right file: its SHA-256 is {got}, not {expected}. Nothing was changed"));
    }
    if let Some(Err(e)) = kept.map(|k| replace(&file, &k)) {
        eprintln!("subimago: the next project will download it again: {e}");
    }
    Ok((file, expected))
}

/// The first file that a state needs and this one lacks.
fn missing(state: &Path) -> Option<PathBuf> {
    ["Image", INITRAMFS, "store/names/alpine.digest", "store/names/hello.digest"].iter().map(|f| state.join(f)).find(|f| !f.is_file())
}

fn mark(state: &Path) -> Option<String> {
    std::fs::read_to_string(state.join(MARK)).ok().map(|t| t.trim().to_string())
}

/// The digests of alpine and hello in a store.
fn bases(store: &Path) -> Result<[String; 2], String> {
    let read = |name: &str| {
        let file = store.join("names").join(name).with_extension("digest");
        let text = at(&file, std::fs::read_to_string(&file))?.trim().to_string();
        if parse_hex(&text).is_some() { Ok(text) } else { Err(format!("{}: not a digest", file.display())) }
    };
    Ok([read("alpine")?, read("hello")?])
}

/// Why the commands cannot use this state, and what to do. A kernel that somebody built is theirs to choose, whatever the lock file says.
pub fn problem(state: &Path, config: &Config) -> Result<Option<String>, String> {
    let command = if config.project().is_some() { "sync" } else { "init" };
    if let Some(file) = missing(state) {
        return Ok(Some(format!("{} is not there: `subimago {command}` gets the kernel and the bases", file.display())));
    }
    let Some(mark) = mark(state) else { return Ok(None) };
    if mark == UNFINISHED {
        return Ok(Some(format!("the kernel and the bases in {} are not complete: `subimago {command}` gets them", state.display())));
    }
    let Some(lock) = config.project().map(Lock::load).transpose()?.flatten() else { return Ok(None) };
    if let Some(kernel) = config.kernel().filter(|k| *k != lock.version) {
        return Ok(Some(format!("the project is to use the kernel of Subimago {kernel}, and {LOCK_FILE} has that of {}: `subimago sync` gets it", lock.version)));
    }
    Ok((mark != lock.archive).then(|| format!("the kernel and the bases in {} are not those in {LOCK_FILE}: `subimago sync` gets them", state.display())))
}

/// Put the kernel and the bases in `state`. Returns what is there now, and whether it was before.
fn fill(state: &Path, want: &Wanted, from: Option<&str>, cache: Option<&Path>, force: bool) -> Result<(Lock, bool), String> {
    let (marked, store) = (mark(state), state.join("store"));
    let there = |archive: &str| Ok::<_, String>(Lock { version: want.version.clone(), archive: archive.into(), bases: bases(&store)? });
    if let Some(sum) = want.sum.as_ref().filter(|sum| !force && marked.as_ref() == Some(sum) && missing(state).is_none()) {
        if let Ok(lock) = there(sum).and_then(|l| if want.bases.as_ref().is_none_or(|b| *b == l.bases) { Ok(l) } else { Err(String::new()) }) {
            return Ok((lock, true));
        }
    }
    let own = [state.join("Image"), store.join("names/alpine.digest")].into_iter().find(|f| f.exists());
    if let (None, Some(own), false) = (&marked, own, force) {
        return Err(format!("{} is there, and was not downloaded: --force replaces the kernel and the bases. Layers are kept, with the base they were made on", own.display()));
    }

    let from = from.map(String::from).or_else(|| std::env::var(DOWNLOADS_FROM).ok().filter(|v| !v.is_empty()));
    let from = from.unwrap_or_else(|| format!("{DOWNLOADS}/v{}", want.version));
    let new = !state.exists();
    at(state, std::fs::create_dir_all(state))?;
    let done = (|| {
        // Only in a folder of our own: in another there may be files that belong in git. First, as we may be interrupted.
        let ignore = state.join(".gitignore");
        if (new || state.ends_with(STATE_DIR)) && !ignore.exists() {
            at(&ignore, std::fs::write(&ignore, "# made by Subimago: this folder can be made again\n*\n"))?;
        }
        let temp = Temp(state.join(format!(".init-{}", std::process::id())));
        at(&temp.0, std::fs::create_dir(&temp.0))?;
        let (archive, sum) = archive(want, &from, cache, &temp.0)?;
        run("tar", &["-xzf".as_ref(), archive.as_ref(), "-C".as_ref(), temp.0.as_ref()])?;
        let unpacked = temp.0.join(archive_name(&want.version).trim_end_matches(".tar.gz"));
        let found = bases(&unpacked.join("store"))?;
        if want.bases.as_ref().is_some_and(|b| *b != found) {
            return Err(format!("{LOCK_FILE} has other bases than the archive it names. Get the file back from git, or delete it and run `subimago sync`"));
        }
        // Not until everything is in place does the mark say so.
        let mark = state.join(MARK);
        at(&mark, std::fs::write(&mark, UNFINISHED))?;
        install(&unpacked, state, &store)?;
        at(&mark, std::fs::write(&mark, format!("{sum}\n")))?;
        there(&sum)
    })();
    if new && done.is_err() {
        let _ = std::fs::remove_dir_all(state); // all of it is from here
    }
    done.map(|lock| (lock, false))
}

/// Write the lock file, unless it says this already. Returns whether it did not.
fn write_lock(dir: &Path, lock: &Lock) -> Result<bool, String> {
    let file = dir.join(LOCK_FILE);
    if Lock::load(dir).is_ok_and(|l| l.as_ref() == Some(lock)) {
        return Ok(false);
    }
    at(&file, std::fs::write(&file, lock.text())).map(|_| true)
}

#[derive(Default)]
pub struct Options {
    pub name: Option<String>,
    /// As it is to be in the project's file.
    pub state: Option<String>,
    pub from: Option<String>,
    pub force: bool,
}

/// The name of the directory, made to fit.
fn name_of(dir: &Path) -> Result<String, String> {
    let name = at(dir, dir.canonicalize())?.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let name: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect();
    check_project_name(&name).map_err(|e| format!("the directory's name does not do for the project, so give one with --name: {e}"))?;
    Ok(name)
}

fn report(state: &Path, before: bool) -> String {
    format!("the kernel and the bases alpine and hello {} in {}", if before { "were already" } else { "are" }, state.display())
}

/// Returns what to tell the user.
pub fn init(dir: &Path, o: &Options) -> Result<String, String> {
    init_with(dir, o, config::cache_dir().as_deref())
}

fn init_with(dir: &Path, o: &Options, cache: Option<&Path>) -> Result<String, String> {
    let file = dir.join(PROJECT_FILE);
    if file.exists() {
        return Err(format!("{} is there already, so this is a project: `subimago sync` gets its kernel and bases", file.display()));
    }
    if let Some(name) = &o.name {
        check_project_name(name)?;
    }
    let settings = Config::load_with(None)?;
    let new_dir = !dir.exists();
    at(dir, std::fs::create_dir_all(dir))?;
    let done: Result<_, String> = (|| {
        let text = config::new_project(&match &o.name { Some(n) => n.clone(), None => name_of(dir)? }, VERSION, o.state.as_deref())?;
        // The environment wins, as for every command.
        let state = settings.state().unwrap_or_else(|| dir.join(o.state.as_deref().unwrap_or(STATE_DIR)));
        let (lock, before) = fill(&state, &Wanted::new(VERSION), o.from.as_deref(), cache, o.force)?;
        write_lock(dir, &lock)?;
        // Last: a directory with this file is a project.
        at(&file, std::fs::write(&file, text))?;
        Ok(report(&state, before))
    })();
    if new_dir && done.is_err() {
        let _ = std::fs::remove_dir(dir); // if nothing got there
    }
    let go = if dir == Path::new(".") { String::new() } else { format!("cd {} && ", dir.display()) };
    Ok(format!("{}\nstarted a project: {}\nTry: {go}subimago run alpine", done?, file.display()))
}

/// Get what the project's lock file says, or bring that up to date with the project's file. Returns what to tell the user.
pub fn sync(from: Option<&str>, force: bool) -> Result<String, String> {
    sync_with(&Config::load()?, from, config::cache_dir().as_deref(), force)
}

fn sync_with(config: &Config, from: Option<&str>, cache: Option<&Path>, force: bool) -> Result<String, String> {
    let dir = config.project().ok_or(config::NO_PROJECT)?;
    let state = config.state().expect("a project has one");
    let lock = Lock::load(dir)?;
    let version = config.kernel().or_else(|| lock.as_ref().map(|l| l.version.clone())).unwrap_or(VERSION.into());
    let want = match lock.as_ref().filter(|l| l.version == version) {
        Some(lock) => Wanted::locked(lock)?,
        None => Wanted::new(&version),
    };
    if want.sum.is_none() && version != VERSION {
        eprintln!("subimago: this is {VERSION}, which does not know the checksum of the kernel of {version}: the one next to the download counts, and {LOCK_FILE} will have it");
    }
    let (new, before) = fill(&state, &want, from, cache, force)?;
    let mut out = report(&state, before);
    if write_lock(dir, &new)? {
        out += &format!("\n{} has them now, for git", dir.join(LOCK_FILE).display());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An archive as `scripts/build-downloads.py` makes it, with one base.
    fn archive(dir: &Path, version: &str, base: &[u8]) {
        let name = archive_name(version).trim_end_matches(".tar.gz").to_string();
        let top = dir.join(&name);
        let _ = std::fs::remove_dir_all(&top);
        std::fs::create_dir_all(top.join("store/names")).unwrap();
        std::fs::create_dir_all(top.join("licenses/linux")).unwrap();
        let d = hex(&sha256(base));
        for (path, data) in [("Image", &b"kernel"[..]), (INITRAMFS, b"initramfs"), (&format!("store/{d}"), base), ("store/names/alpine.digest", d.as_bytes()), ("store/names/hello.digest", d.as_bytes()), ("licenses/linux/COPYING", b"GPL")] {
            std::fs::write(top.join(path), data).unwrap();
        }
        let file = dir.join(format!("{name}.tar.gz"));
        run("tar", &["-czf".as_ref(), file.as_ref(), "-C".as_ref(), dir.as_ref(), name.as_ref()]).unwrap();
        std::fs::write(dir.join("SHA256SUMS"), format!("{}  {name}.tar.gz\n", hex(&sha256(&std::fs::read(file).unwrap())))).unwrap();
    }

    fn temp(what: &str) -> Temp {
        let t = Temp(std::env::temp_dir().join(format!("subimago-{what}-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&t.0);
        std::fs::create_dir_all(t.0.join("from")).unwrap();
        t
    }

    #[test]
    fn what_is_installed_is_checked_and_what_somebody_built_is_kept() {
        let t = temp("fill");
        let (from, kernels) = (t.0.join("from"), t.0.join("state"));
        let store = kernels.join("store");
        let go = |force| fill(&kernels, &Wanted::new(VERSION), from.to_str(), None, force);
        assert!(go(false).unwrap_err().contains("No such file"));
        assert!(!kernels.exists(), "nothing stays of what failed");
        archive(&from, VERSION, b"one");
        go(false).unwrap();
        assert_eq!(std::fs::read(kernels.join("Image")).unwrap(), b"kernel");
        assert_eq!(std::fs::read(kernels.join("licenses/linux/COPYING")).unwrap(), b"GPL");
        assert_eq!(std::fs::read_to_string(store.join("names/alpine.digest")).unwrap(), hex(&sha256(b"one")));

        // A newer one replaces it. What layers were made on stays.
        archive(&from, VERSION, b"two");
        go(false).unwrap();
        assert_eq!(std::fs::read_to_string(store.join("names/alpine.digest")).unwrap(), hex(&sha256(b"two")));
        assert!(store.join(hex(&sha256(b"one"))).exists());

        // A kernel of one's own is not replaced unless asked.
        std::fs::remove_file(kernels.join(MARK)).unwrap();
        std::fs::write(kernels.join("Image"), "mine").unwrap();
        assert!(go(false).unwrap_err().contains("--force"));
        assert_eq!(std::fs::read(kernels.join("Image")).unwrap(), b"mine");
        go(true).unwrap();
        assert_eq!(std::fs::read(kernels.join("Image")).unwrap(), b"kernel");

        // Another file than the list says.
        std::fs::write(kernels.join("Image"), "before").unwrap();
        std::fs::write(from.join(archive_name(VERSION)), "junk").unwrap();
        assert!(go(true).unwrap_err().contains("Nothing was changed"));
        assert_eq!(std::fs::read(kernels.join("Image")).unwrap(), b"before");
        let mut left: Vec<_> = std::fs::read_dir(&kernels).unwrap().flatten().map(|e| e.file_name()).filter(|n| n.to_string_lossy().starts_with('.')).collect();
        left.retain(|n| n != ".gitignore");
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn a_download_is_kept_for_the_next_project() {
        let t = temp("cache");
        let (from, cache) = (t.0.join("from"), t.0.join("cache"));
        archive(&from, VERSION, b"one");
        let go = |state: &str| fill(&t.0.join(state), &Wanted::new(VERSION), from.to_str(), Some(&cache), false);
        go("a").unwrap();
        std::fs::remove_file(from.join(archive_name(VERSION))).unwrap();
        go("b").unwrap();
        assert_eq!(std::fs::read(t.0.join("b/Image")).unwrap(), b"kernel");
        // A damaged one is not used, but got again.
        std::fs::write(cache.join(archive_name(VERSION)), "junk").unwrap();
        assert!(go("c").unwrap_err().contains("No such file"));
        archive(&from, VERSION, b"one");
        go("c").unwrap();
        std::fs::remove_file(from.join(archive_name(VERSION))).unwrap();
        go("d").unwrap();
    }

    #[test]
    fn a_project_starts_with_its_file_and_a_state_that_git_ignores() {
        let t = temp("init");
        let from = t.0.join("from");
        let options = |name: Option<&str>, state: Option<&str>| Options { name: name.map(String::from), state: state.map(String::from), from: from.to_str().map(String::from), force: false };
        let go = |dir: &str, o: &Options| init_with(&t.0.join(dir), o, None);
        let read = |path: &str| std::fs::read_to_string(t.0.join(path)).unwrap();

        // What fails leaves nothing.
        assert!(go("My App", &options(None, None)).is_err());
        assert!(!t.0.join("My App").exists());
        archive(&from, VERSION, b"one");
        assert!(go("alpine", &options(None, None)).unwrap_err().contains("--name"));
        assert!(!t.0.join("alpine").exists());
        assert!(go("x", &options(Some("a/b/c"), None)).is_err());

        go("My App", &options(None, None)).unwrap();
        let text = read("My App/subimago.toml");
        assert!(text.contains("name = \"my-app\"") && text.contains(&format!("kernel = \"{VERSION}\"")), "{text}");
        assert!(read("My App/.subimago/.gitignore").ends_with("\n*\n"));
        assert_eq!(Config::load_with(Some(t.0.join("My App/subimago.toml"))).unwrap().kernel().as_deref(), Some(VERSION));

        assert!(read("My App/subimago.lock").contains(&format!("alpine = \"{}\"", hex(&sha256(b"one")))));
        assert!(go("My App", &options(None, None)).unwrap_err().contains("subimago sync"));

        // The state elsewhere: in a folder with other things, those stay visible to git.
        std::fs::create_dir_all(t.0.join("shared")).unwrap();
        go("b", &options(Some("acme/b"), Some("../shared"))).unwrap();
        assert!(t.0.join("shared/Image").exists() && !t.0.join("shared/.gitignore").exists() && !t.0.join("b/.subimago").exists());
        assert!(read("b/subimago.toml").contains("state = \"../shared\""));

    }

    #[test]
    fn a_clone_gets_what_the_lock_file_says_and_another_version_when_asked() {
        let t = temp("sync");
        let (from, dir) = (t.0.join("from"), t.0.join("p"));
        let state = dir.join(STATE_DIR);
        archive(&from, VERSION, b"one");
        let first_archive = std::fs::read(from.join(archive_name(VERSION))).unwrap(); // packing again gives another: it has the time
        init_with(&dir, &Options { from: from.to_str().map(String::from), ..Default::default() }, None).unwrap();
        let load = || Config::load_with(Some(dir.join(PROJECT_FILE))).unwrap();
        let go = || sync_with(&load(), from.to_str(), None, false);
        let why = || problem(&state, &load()).unwrap();
        let lock = || std::fs::read_to_string(dir.join(LOCK_FILE)).unwrap();
        let first = lock();
        assert_eq!(why(), None);
        assert!(go().unwrap().contains("were already"));

        // As after a clone. What a build started, or an interruption left, is completed, and git ignores it.
        std::fs::remove_dir_all(&state).unwrap();
        assert!(why().unwrap().contains("`subimago sync`"));
        std::fs::create_dir_all(state.join("store")).unwrap();
        assert!(!go().unwrap().contains("for git"));
        assert_eq!((why(), lock()), (None, first.clone()));
        assert!(std::fs::read_to_string(state.join(".gitignore")).unwrap().ends_with("\n*\n"));
        std::fs::write(state.join(MARK), UNFINISHED).unwrap();
        assert!(why().unwrap().contains("not complete"));
        go().unwrap();
        assert_eq!(why(), None);

        // Another archive under the same version is not what the project uses, wherever it is.
        archive(&from, VERSION, b"two");
        std::fs::remove_dir_all(&state).unwrap();
        assert!(go().unwrap_err().contains("not the right file"));
        assert!(!state.exists() && lock() == first);
        archive(&from, VERSION, b"one");
        std::fs::write(from.join(archive_name(VERSION)), &first_archive).unwrap();
        go().unwrap();

        // Another version, which the lock file then has.
        let file = dir.join(PROJECT_FILE);
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, text.replace(&format!("kernel = \"{VERSION}\""), "kernel = \"99.0.0\"")).unwrap();
        assert!(why().unwrap().contains("99.0.0"));
        assert!(go().unwrap_err().contains("99.0.0"));
        assert_eq!(lock(), first);
        archive(&from, "99.0.0", b"new");
        assert!(go().unwrap().contains("for git"));
        assert_eq!(why(), None);
        assert!(lock().contains("99.0.0") && lock().contains(&hex(&sha256(b"new"))));

        // Somebody else's change of the lock file reaches this state with `sync`.
        std::fs::write(&file, text).unwrap();
        std::fs::write(dir.join(LOCK_FILE), &first).unwrap();
        assert!(why().unwrap().contains("not those in subimago.lock"));
        go().unwrap();
        assert_eq!((why(), lock()), (None, first.clone()));

        // Bases that are not in the archive, and a lock file that is gone.
        std::fs::write(dir.join(LOCK_FILE), first.replace(&hex(&sha256(b"one")), &hex(&sha256(b"x")))).unwrap();
        assert!(go().unwrap_err().contains("other bases"));
        std::fs::remove_file(dir.join(LOCK_FILE)).unwrap();
        std::fs::write(from.join("SHA256SUMS"), format!("{}  {}\n", hex(&sha256(&first_archive)), archive_name(VERSION))).unwrap();
        go().unwrap();
        assert_eq!(lock(), first);

        // A kernel of one's own is used, and not replaced unless asked.
        std::fs::remove_file(state.join(MARK)).unwrap();
        assert_eq!(why(), None);
        assert!(go().unwrap_err().contains("--force"));
    }
}
