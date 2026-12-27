//! `subimago setup`: get the kernel and the base layers that belong to this version and put them where the settings say.
//!
//! The command line of a download knows the checksum of the archive (`SUBIMAGO_KERNEL_SHA256` when it was built, see
//! `scripts/build-downloads.py`), so where the archive comes from need not be trusted. One built from source does not, and
//! believes the SHA256SUMS next to the archive.
//!
//! `curl` and `tar` do the work, which every system we build for has.

use std::path::{Path, PathBuf};
use std::process::Command;
use subimago_machine::vfs::sha256::sha256;
use subimago_machine::vfs::{hex, parse_hex};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const EXPECTED: Option<&str> = option_env!("SUBIMAGO_KERNEL_SHA256");
const DOWNLOADS: &str = "https://github.com/ghhwer/subimago/releases/download";
pub const INITRAMFS: &str = "initramfs-9p.cpio.gz";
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
    let new = to.with_file_name(format!(".tmp-{}", to.file_name().expect("has a name").to_string_lossy()));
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

/// Returns what to tell the user.
pub fn setup(from: Option<&str>, kernels: &Path, store: &Path, force: bool) -> Result<String, String> {
    let mark = kernels.join(MARK);
    let have = std::fs::read_to_string(&mark).ok().map(|t| t.trim().to_string());
    let complete = [kernels.join("Image"), kernels.join(INITRAMFS), store.join("names/alpine.digest"), store.join("names/hello.digest")].iter().all(|f| f.is_file());
    if EXPECTED.is_some() && have.as_deref() == EXPECTED && complete && !force {
        return Ok(format!("the kernel and the bases of version {VERSION} are here already, in {}", kernels.display()));
    }
    let own = [kernels.join("Image"), store.join("names/alpine.digest")].into_iter().find(|f| f.exists());
    if let (None, Some(own), false) = (&have, own, force) {
        return Err(format!("{} is there, and `subimago setup` did not put it there: --force replaces the kernel and the bases. Layers are kept, with the base they were made on", own.display()));
    }

    let name = format!("subimago-kernel-and-bases-{VERSION}.tar.gz");
    let from = from.map_or_else(|| format!("{DOWNLOADS}/v{VERSION}"), String::from);
    at(kernels, std::fs::create_dir_all(kernels))?;
    let temp = Temp(kernels.join(format!(".setup-{}", std::process::id())));
    at(&temp.0, std::fs::create_dir(&temp.0))?;
    eprintln!("subimago: getting {name} from {from}");
    let archive = fetch(&from, &name, &temp.0)?;
    let expected = match EXPECTED {
        Some(d) => d.to_string(),
        None => {
            let sums = fetch(&from, "SHA256SUMS", &temp.0)?;
            listed(&at(&sums, std::fs::read_to_string(&sums))?, &name).ok_or_else(|| format!("SHA256SUMS does not list {name}"))?
        }
    };
    let got = hex(&sha256(&at(&archive, std::fs::read(&archive))?));
    if got != expected {
        return Err(format!("{name} is not the file that belongs to this version: its SHA-256 is {got}, not {expected}. Nothing was changed"));
    }
    run("tar", &["-xzf".as_ref(), archive.as_ref(), "-C".as_ref(), temp.0.as_ref()])?;
    // Not until everything is in place does the mark say so.
    if let Err(e) = std::fs::remove_file(&mark) {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(format!("{}: {e}", mark.display()));
        }
    }
    install(&temp.0.join(name.trim_end_matches(".tar.gz")), kernels, store)?;
    at(&mark, std::fs::write(&mark, got + "\n"))?;
    Ok(format!("the kernel and the bases alpine and hello are in {}. Try: subimago run alpine", kernels.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An archive as `scripts/build-downloads.py` makes it, with one base.
    fn archive(dir: &Path, base: &[u8]) {
        let name = format!("subimago-kernel-and-bases-{VERSION}");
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

    #[test]
    fn what_is_installed_is_checked_and_what_somebody_built_is_kept() {
        let t = Temp(std::env::temp_dir().join(format!("subimago-setup-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&t.0);
        let (from, kernels) = (t.0.join("from"), t.0.join("home"));
        let store = kernels.join("store");
        std::fs::create_dir_all(&from).unwrap();
        let go = |force| setup(from.to_str(), &kernels, &store, force);
        assert!(go(false).unwrap_err().contains("No such file"));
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
        std::fs::write(from.join(format!("subimago-kernel-and-bases-{VERSION}.tar.gz")), "junk").unwrap();
        assert!(go(true).unwrap_err().contains("Nothing was changed"));
        assert_eq!(std::fs::read(kernels.join("Image")).unwrap(), b"before");
        let left: Vec<_> = std::fs::read_dir(&kernels).unwrap().flatten().map(|e| e.file_name()).filter(|n| n.to_string_lossy().starts_with('.')).collect();
        assert!(left.is_empty(), "{left:?}");
    }
}
