//! `subimago.lock`, next to `subimago.toml`: exactly which downloads the project uses, so that everybody who has it gets the same
//! ones. `subimago init` and `subimago sync` write it, and it belongs in git.
//!
//! The layers built here are not in it: the same recipe makes a layer with another digest each time.

use subimago_store::release::check_version;
use subimago_store::toml::{pairs, Value};
use std::path::Path;
use subimago_machine::vfs::parse_hex;

pub const LOCK_FILE: &str = "subimago.lock";
const KEYS: [&str; 4] = ["kernel.version", "kernel.archive", "bases.alpine", "bases.hello"];

#[derive(Debug, Clone, PartialEq)]
pub struct Lock {
    /// The version of Subimago whose kernel and bases these are.
    pub version: String,
    /// The SHA-256 of the archive they come in.
    pub archive: String,
    /// The digests of alpine and hello.
    pub bases: [String; 2],
}

impl Lock {
    /// The lock file of the project in `dir`, if it has one.
    pub fn load(dir: &Path) -> Result<Option<Self>, String> {
        let file = dir.join(LOCK_FILE);
        match std::fs::read_to_string(&file) {
            Ok(text) => Self::parse(&text, &file).map(Some).map_err(|e| format!("{e}. It is not written by hand: get it back from git, or delete it and run `subimago sync`")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", file.display())),
        }
    }

    fn parse(text: &str, file: &Path) -> Result<Self, String> {
        let mut found = [const { None }; KEYS.len()];
        for (line, key, value) in pairs(text, file)? {
            let bad = |e: String| format!("{}:{line}: {e}", file.display());
            let i = KEYS.iter().position(|k| *k == key).ok_or_else(|| bad(format!("unknown {key:?}, perhaps of a newer Subimago")))?;
            let Value::One(value) = value else { return Err(bad(format!("{key} is one value, not a list"))) };
            if i == 0 {
                check_version(&key, &value).map_err(bad)?;
            } else if parse_hex(&value).is_none() {
                return Err(bad(format!("{key} is not a SHA-256")));
            }
            if found[i].replace(value).is_some() {
                return Err(bad(format!("{key} is there twice")));
            }
        }
        if let Some(i) = found.iter().position(Option::is_none) {
            return Err(format!("{}: {} is missing", file.display(), KEYS[i]));
        }
        let [version, archive, alpine, hello] = found.map(|v| v.expect("none is missing"));
        Ok(Self { version, archive, bases: [alpine, hello] })
    }

    pub fn text(&self) -> String {
        let [alpine, hello] = &self.bases;
        format!(
            "# Written by `subimago init` and `subimago sync`. It belongs in git.\n\n[kernel]\nversion = \"{}\"\narchive = \"{}\"\n\n[bases]\nalpine = \"{alpine}\"\nhello = \"{hello}\"\n",
            self.version, self.archive
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_is_read_and_anything_else_refused() {
        let d = |c: char| c.to_string().repeat(64);
        let lock = Lock { version: "0.1.0".into(), archive: d('a'), bases: [d('b'), d('c')] };
        let text = lock.text();
        let parse = |text: &str| Lock::parse(text, Path::new("subimago.lock"));
        assert_eq!(parse(&text), Ok(lock));
        for (from, to, why) in [
            ("0.1.0", "../x", "three numbers"),
            (d('a').as_str(), "abc", "not a SHA-256"),
            ("hello = ", "other = ", "newer Subimago"),
            ("[bases]", "<<<<<<< HEAD\n[bases]", "key = value"),
            ("[kernel]", "[kernel]\nversion = \"0.1.0\"", "twice"),
            ("version = \"0.1.0\"\n", "", "kernel.version is missing"),
        ] {
            let e = parse(&text.replace(from, to)).unwrap_err();
            assert!(e.starts_with("subimago.lock:") && e.contains(why), "{to}: {e}");
        }
    }
}
