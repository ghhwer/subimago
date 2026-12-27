//! `subimago init`: start a project, and get the kernel and the base layers that belong to this version into its state.
//!
//! A project is `subimago.toml` in its directory. The state is `.subimago` next to it, and has a `.gitignore` that ignores all of
//! it. In a directory that is a project already, only a state that is missing is filled.
//!
//! The archive is kept in `~/.cache/subimago`, so the next project needs no network.
//!
//! The command line of a download knows the checksum of the archive (`SUBIMAGO_KERNEL_SHA256` when it was built, see
//! `scripts/build-downloads.py`), so where the archive comes from need not be trusted. One built from source does not, and
//! believes the SHA256SUMS next to the archive.
//!
//! `curl` and `tar` do the work, which every system we build for has.

use crate::config::{self, Config, PROJECT_FILE, STATE_DIR};
use std::path::{Path, PathBuf};
use std::process::Command;
use subimago_machine::vfs::sha256::sha256;
use subimago_machine::vfs::{hex, parse_hex};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const EXPECTED: Option<&str> = option_env!("SUBIMAGO_KERNEL_SHA256");
const DOWNLOADS: &str = "https://github.com/ghhwer/subimago/releases/download";
use subimago_store::INITRAMFS;
/// Next to the kernel: the checksum of the archive it came from. Without it, the kernel is one that somebody built.
const MARK: &str = "download.sha256";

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

fn archive_name() -> String {
    format!("subimago-kernel-and-bases-{VERSION}.tar.gz")
}

/// Whether the file is there and has this checksum.
fn is(file: &Path, sum: &str) -> bool {
    std::fs::read(file).is_ok_and(|data| hex(&sha256(&data)) == sum)
}

/// The archive and its checksum: from the cache if it is there, or from `from`, and then the cache has it too.
fn archive(from: &str, cache: Option<&Path>, temp: &Path) -> Result<(PathBuf, String), String> {
    let name = archive_name();
    let expected = match EXPECTED {
        Some(d) => d.to_string(),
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
        return Err(format!("{name} is not the file that belongs to this version: its SHA-256 is {got}, not {expected}. Nothing was changed"));
    }
    if let Some(Err(e)) = kept.map(|k| replace(&file, &k)) {
        eprintln!("subimago: the next project will download it again: {e}");
    }
    Ok((file, expected))
}

/// The first file that a state needs and this one lacks.
pub fn missing(state: &Path) -> Option<PathBuf> {
    ["Image", INITRAMFS, "store/names/alpine.digest", "store/names/hello.digest"].iter().map(|f| state.join(f)).find(|f| !f.is_file())
}

/// Put the kernel and the bases of this version in `state`. False if they are there.
fn fill(state: &Path, from: Option<&str>, cache: Option<&Path>, force: bool) -> Result<bool, String> {
    let (mark, store) = (state.join(MARK), state.join("store"));
    let have = std::fs::read_to_string(&mark).ok().map(|t| t.trim().to_string());
    if EXPECTED.is_some() && have.as_deref() == EXPECTED && missing(state).is_none() && !force {
        return Ok(false);
    }
    let own = [state.join("Image"), store.join("names/alpine.digest")].into_iter().find(|f| f.exists());
    if let (None, Some(own), false) = (&have, own, force) {
        return Err(format!("{} is there, and `subimago init` did not put it there: --force replaces the kernel and the bases. Layers are kept, with the base they were made on", own.display()));
    }

    let from = from.map_or_else(|| format!("{DOWNLOADS}/v{VERSION}"), String::from);
    let new = !state.exists();
    at(state, std::fs::create_dir_all(state))?;
    let done: Result<(), String> = (|| {
        // Only in a folder of our own: in another there may be files that belong in git. First, as we may be interrupted.
        let ignore = state.join(".gitignore");
        if (new || state.ends_with(STATE_DIR)) && !ignore.exists() {
            at(&ignore, std::fs::write(&ignore, "# made by `subimago init`: this folder can be made again\n*\n"))?;
        }
        let temp = Temp(state.join(format!(".init-{}", std::process::id())));
        at(&temp.0, std::fs::create_dir(&temp.0))?;
        let (archive, sum) = archive(&from, cache, &temp.0)?;
        run("tar", &["-xzf".as_ref(), archive.as_ref(), "-C".as_ref(), temp.0.as_ref()])?;
        // Not until everything is in place does the mark say so.
        if let Err(e) = std::fs::remove_file(&mark) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(format!("{}: {e}", mark.display()));
            }
        }
        install(&temp.0.join(archive_name().trim_end_matches(".tar.gz")), state, &store)?;
        at(&mark, std::fs::write(&mark, sum + "\n"))
    })();
    if new && done.is_err() {
        let _ = std::fs::remove_dir_all(state); // all of it is from here
    }
    done.map(|_| true)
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
    config::check_project_name(&name).map_err(|e| format!("the directory's name does not do for the project, so give one with --name: {e}"))?;
    Ok(name)
}

/// Returns what to tell the user.
pub fn init(dir: &Path, o: &Options) -> Result<String, String> {
    init_with(dir, o, config::cache_dir().as_deref())
}

fn init_with(dir: &Path, o: &Options, cache: Option<&Path>) -> Result<String, String> {
    let file = dir.join(PROJECT_FILE);
    let is_new = !file.exists();
    if let Some(name) = &o.name {
        config::check_project_name(name)?;
    }
    if !is_new && (o.name.is_some() || o.state.is_some()) {
        return Err(format!("{} is there already: --name and --state are for a new project, so change them in the file", file.display()));
    }
    let settings = Config::load_with(Some(file.clone()))?;
    if let Some(kernel) = settings.kernel().filter(|k| k != VERSION) {
        return Err(format!("the project uses the kernel of Subimago {kernel}, and this is {VERSION}: install that version, or change `kernel` in {}", file.display()));
    }
    let new_dir = !dir.exists();
    at(dir, std::fs::create_dir_all(dir))?;
    let done: Result<_, String> = (|| {
        let text = if is_new { Some(config::new_project(&match &o.name { Some(n) => n.clone(), None => name_of(dir)? }, VERSION, o.state.as_deref())?) } else { None };
        // The environment wins, as for every command.
        let state = settings.state().unwrap_or_else(|| dir.join(o.state.as_deref().unwrap_or(STATE_DIR)));
        let filled = fill(&state, o.from.as_deref(), cache, o.force)?;
        // Last: a directory with this file is a project.
        if let Some(text) = &text {
            at(&file, std::fs::write(&file, text))?;
        }
        Ok((filled, state))
    })();
    if new_dir && done.is_err() {
        let _ = std::fs::remove_dir(dir); // if nothing got there
    }
    let (filled, state) = done?;
    let what = format!("the kernel and the bases alpine and hello {} in {}", if filled { "are" } else { "were already" }, state.display());
    if !is_new {
        return Ok(what);
    }
    let go = if dir == Path::new(".") { String::new() } else { format!("cd {} && ", dir.display()) };
    Ok(format!("{what}\nstarted a project: {}\nTry: {go}subimago run alpine", file.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An archive as `scripts/build-downloads.py` makes it, with one base.
    fn archive(dir: &Path, base: &[u8]) {
        let name = archive_name().trim_end_matches(".tar.gz").to_string();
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
        let go = |force| fill(&kernels, from.to_str(), None, force);
        assert!(go(false).unwrap_err().contains("No such file"));
        assert!(!kernels.exists(), "nothing stays of what failed");
        archive(&from, b"one");
        go(false).unwrap();
        assert_eq!(std::fs::read(kernels.join("Image")).unwrap(), b"kernel");
        assert_eq!(std::fs::read(kernels.join("licenses/linux/COPYING")).unwrap(), b"GPL");
        assert_eq!(std::fs::read_to_string(store.join("names/alpine.digest")).unwrap(), hex(&sha256(b"one")));

        // A newer one replaces it. What layers were made on stays.
        archive(&from, b"two");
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
        std::fs::write(from.join(archive_name()), "junk").unwrap();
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
        archive(&from, b"one");
        let go = |state: &str| fill(&t.0.join(state), from.to_str(), Some(&cache), false);
        go("a").unwrap();
        std::fs::remove_file(from.join(archive_name())).unwrap();
        go("b").unwrap();
        assert_eq!(std::fs::read(t.0.join("b/Image")).unwrap(), b"kernel");
        // A damaged one is not used, but got again.
        std::fs::write(cache.join(archive_name()), "junk").unwrap();
        assert!(go("c").unwrap_err().contains("No such file"));
        archive(&from, b"one");
        go("c").unwrap();
        std::fs::remove_file(from.join(archive_name())).unwrap();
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
        archive(&from, b"one");
        assert!(go("alpine", &options(None, None)).unwrap_err().contains("--name"));
        assert!(!t.0.join("alpine").exists());
        assert!(go("x", &options(Some("a/b/c"), None)).is_err());

        go("My App", &options(None, None)).unwrap();
        let text = read("My App/subimago.toml");
        assert!(text.contains("name = \"my-app\"") && text.contains(&format!("kernel = \"{VERSION}\"")), "{text}");
        assert!(read("My App/.subimago/.gitignore").ends_with("\n*\n"));
        assert_eq!(Config::load_with(Some(t.0.join("My App/subimago.toml"))).unwrap().kernel().as_deref(), Some(VERSION));

        // Again: the file stays as it is, and a state that is gone comes back.
        std::fs::write(t.0.join("My App/subimago.toml"), text.clone() + "# mine\n").unwrap();
        std::fs::remove_dir_all(t.0.join("My App/.subimago")).unwrap();
        go("My App", &options(None, None)).unwrap();
        assert_eq!(read("My App/subimago.toml"), text.clone() + "# mine\n");
        assert_eq!(read("My App/.subimago/Image"), "kernel");
        assert!(go("My App", &options(Some("other"), None)).unwrap_err().contains("already"));

        // One that is there in part, as after an interruption, is completed, and git ignores it too.
        let state = t.0.join("My App/.subimago");
        assert_eq!(missing(&state), None);
        std::fs::remove_dir_all(&state).unwrap();
        std::fs::create_dir_all(state.join("store")).unwrap();
        assert_eq!(missing(&state), Some(state.join("Image")));
        go("My App", &options(None, None)).unwrap();
        assert_eq!(missing(&state), None);
        assert!(read("My App/.subimago/.gitignore").ends_with("\n*\n"));

        // The state elsewhere: in a folder with other things, those stay visible to git.
        std::fs::create_dir_all(t.0.join("shared")).unwrap();
        go("b", &options(Some("acme/b"), Some("../shared"))).unwrap();
        assert!(t.0.join("shared/Image").exists() && !t.0.join("shared/.gitignore").exists() && !t.0.join("b/.subimago").exists());
        assert!(read("b/subimago.toml").contains("state = \"../shared\""));

        // Another version's kernel is not replaced by ours.
        std::fs::write(t.0.join("b/subimago.toml"), "[project]\nkernel = \"99.0.0\"\n").unwrap();
        assert!(go("b", &options(None, None)).unwrap_err().contains("99.0.0"));
    }
}
