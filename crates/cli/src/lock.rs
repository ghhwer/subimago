//! `subimago.lock`, next to `subimago.toml`: exactly which kernel and bases the project uses, so that everybody who has it gets
//! the same ones. Each is added when it is first used, and the file belongs in git.
//!
//! The layers built here are not in it: the same recipe makes a layer with another digest each time.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;
use subimago_machine::vfs::parse_hex;
use subimago_store::toml::{pairs, Value};
use subimago_store::{base_of, check_pulled_version};

pub const LOCK_FILE: &str = "subimago.lock";
/// What the kernel is called here. Bases have the name that the project uses: `alpine`, or `alpine:3.25.1`.
pub const KERNEL: &str = "kernel";

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Locked {
    pub version: String,
    /// The SHA-256 of the archive it comes in.
    pub archive: String,
    /// Of a base: the layer.
    pub digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Lock(pub BTreeMap<String, Locked>);

impl Lock {
    /// The lock file of the project in `dir`. Without one, nothing is locked yet.
    pub fn load(dir: &Path) -> Result<Self, String> {
        let file = dir.join(LOCK_FILE);
        match std::fs::read_to_string(&file) {
            Ok(text) => Self::parse(&text, &file).map_err(|e| format!("{e}. It is not written by hand: get it back from git, or delete it and run `subimago sync`")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("{}: {e}", file.display())),
        }
    }

    fn parse(text: &str, file: &Path) -> Result<Self, String> {
        let mut found = BTreeMap::<String, [Option<String>; 3]>::new();
        for (line, key, value) in pairs(text, file)? {
            let bad = |e: String| format!("{}:{line}: {e}", file.display());
            let (section, setting) = key.rsplit_once('.').unwrap_or(("", &key));
            let name = section.strip_prefix("bases.").filter(|b| base_of(b).is_some()).or((section == KERNEL).then_some(KERNEL));
            let i = ["version", "archive", "digest"].iter().position(|s| *s == setting).filter(|i| *i < 2 || name != Some(KERNEL));
            let (Some(name), Some(i)) = (name, i) else { return Err(bad(format!("unknown {key:?}, perhaps of another version of Subimago"))) };
            let Value::One(value) = value else { return Err(bad(format!("{key} is one value, not a list"))) };
            if i == 0 {
                check_pulled_version(&value).map_err(bad)?;
            } else if parse_hex(&value).is_none() {
                return Err(bad(format!("{key} is not a SHA-256")));
            }
            if found.entry(name.into()).or_default()[i].replace(value).is_some() {
                return Err(bad(format!("{key} is there twice")));
            }
        }
        let mut out = BTreeMap::new();
        for (name, [version, archive, digest]) in found {
            let lacks = |what: &str| format!("{}: {name} has no {what}", file.display());
            if name != KERNEL && digest.is_none() {
                return Err(lacks("digest"));
            }
            if let Some((_, Some(tag))) = base_of(&name).filter(|(_, tag)| tag.is_some() && *tag != version.as_deref()) {
                return Err(format!("{}: {name} is not of version {tag}", file.display()));
            }
            let locked = Locked { version: version.ok_or_else(|| lacks("version"))?, archive: archive.ok_or_else(|| lacks("archive"))?, digest };
            out.insert(name, locked);
        }
        Ok(Self(out))
    }

    fn text(&self) -> String {
        let mut out = "# The kernel and the bases that this project uses. Subimago adds one when it is first used. It belongs in git.\n".to_string();
        let kernel_first = self.0.iter().filter(|i| i.0 == KERNEL).chain(self.0.iter().filter(|i| i.0 != KERNEL));
        for (name, l) in kernel_first {
            let section = if name == KERNEL { name.clone() } else if name.contains(':') { format!("bases.\"{name}\"") } else { format!("bases.{name}") };
            out += &format!("\n[{section}]\nversion = \"{}\"\narchive = \"{}\"\n", l.version, l.archive);
            if let Some(d) = &l.digest {
                out += &format!("digest = \"{d}\"\n");
            }
        }
        out
    }

    /// Put one in the file of the project in `dir`, next to what others have put there meanwhile. One that is there stays as it is,
    /// unless `upgrade`. Returns whether the file changed.
    pub fn add(dir: &Path, name: &str, new: Locked, upgrade: bool) -> Result<bool, String> {
        // One at a time: on the folder, as the file is replaced. Held until this returns.
        let _held = File::open(dir).and_then(|f| f.lock().map(|_| f)).map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut lock = Self::load(dir)?;
        match lock.0.get(name) {
            Some(l) if *l == new => return Ok(false),
            Some(_) if !upgrade => return Err(format!("another command changed {name} in {LOCK_FILE} meanwhile: run this one again")),
            _ => {}
        }
        lock.0.insert(name.into(), new);
        // Whoever reads it sees the old one or the new one, also if this is interrupted.
        let (file, next) = (dir.join(LOCK_FILE), dir.join(format!(".{LOCK_FILE}.new")));
        std::fs::write(&next, lock.text()).and_then(|_| std::fs::rename(&next, &file)).map_err(|e| format!("{}: {e}", file.display()))?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_is_read_and_anything_else_is_named() {
        let d = |c: char| c.to_string().repeat(64);
        let locked = |version: &str, digest| Locked { version: version.into(), archive: d('a'), digest };
        let lock = Lock([("alpine", locked("3.25.1", Some(d('b')))), ("alpine:3.24.0-2", locked("3.24.0-2", Some(d('c')))), (KERNEL, locked("6.12.122-1", None))].map(|(n, l)| (n.to_string(), l)).into());
        let text = lock.text();
        let parse = |text: &str| Lock::parse(text, Path::new("subimago.lock"));
        assert_eq!(parse(&text).unwrap(), lock);
        assert!(text.contains("[bases.alpine]\n") && text.contains("[bases.\"alpine:3.24.0-2\"]\n") && text.find("[kernel]") < text.find("[bases"), "{text}");
        assert_eq!(parse("").unwrap(), Lock::default());
        for (from, to, why) in [
            ("[bases.alpine]", "[bases.debian]", "another version of Subimago"),
            ("[bases.alpine]", "[bases]", "another version of Subimago"),
            ("[kernel]", "[kernel]\ndigest = \"x\"", "another version of Subimago"),
            ("version = \"3.25.1\"\n", "", "has no version"),
            (&format!("digest = \"{}\"\n", d('c')), "", "has no digest"),
            ("\"6.12.122-1\"", "\"../x\"", "a version"),
            ("version = \"3.24.0-2\"", "version = \"3.24.0\"", "not of version 3.24.0-2"),
            (&d('b'), "b", "SHA-256"),
            ("[kernel]", "[kernel]\nversion = \"1\"", "twice"),
            ("[kernel]", "<<<<<<< HEAD\n[kernel]", "key = value"),
        ] {
            assert!(text.contains(from));
            let e = parse(&text.replacen(from, to, 1)).unwrap_err();
            assert!(e.starts_with("subimago.lock:") && e.contains(why), "{to}: {e}");
        }
    }
}
