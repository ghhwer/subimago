//! What need not be given on every command line. A flag wins over the environment (`SUBIMAGO_KERNELS`, `SUBIMAGO_STORE`), then
//! come `subimago.toml` of the project (in this directory or the nearest above), the user's `~/.config/subimago/config.toml`
//! and the defaults.
//!
//! ```toml
//! kernels = "kernels"            # the folder with the kernel and its initramfs
//! store = "/srv/layers"          # the layers and their names; `store` in `kernels` if left out
//!
//! [build]                        # as in a recipe's BUILD line, which wins over this
//! memory = 1024
//! cores = 4
//!
//! [layers]                       # what the project consists of: `subimago build` makes them all
//! python = "recipes/python.recipe"
//! ```
//!
//! Without a setting they are in `~/.subimago`, or in `image/cache/linux` inside Subimago's own repository, where `make` puts them.
//!
//! Relative paths start at the file's own directory. The files are a small part of TOML: strings and whole numbers.

use super::build::Settings;
use super::store::check_name;
use std::path::{Path, PathBuf};

const PROJECT_FILE: &str = "subimago.toml";
const PATHS: [&str; 2] = ["kernels", "store"];
const BUILD: [&str; 4] = ["build.memory", "build.disk", "build.cores", "build.timeout"];

/// A setting and where it was set.
#[derive(Debug, Clone, PartialEq)]
struct Found {
    key: String,
    value: String,
    from: String,
}

#[derive(Debug, Default)]
pub struct Config {
    /// The first of a key counts.
    found: Vec<Found>,
}

/// `key = value` of a line, or the `[section]` it starts, or neither.
enum Line {
    Section(String),
    Pair(String, String),
    Nothing,
}

fn parse_line(line: &str) -> Result<Line, String> {
    let only_comment = |rest: &str| rest.trim_start().is_empty() || rest.trim_start().starts_with('#');
    let line = line.trim();
    if only_comment(line) {
        return Ok(Line::Nothing);
    }
    if let Some(rest) = line.strip_prefix('[') {
        let (name, rest) = rest.split_once(']').ok_or("a section is written [name]")?;
        return if only_comment(rest) { Ok(Line::Section(name.trim().into())) } else { Err("unexpected text after the section".into()) };
    }
    let (key, value) = line.split_once('=').ok_or("expected key = value")?;
    let value = value.trim_start();
    let (value, rest) = if let Some(text) = value.strip_prefix('\'') {
        text.split_once('\'').map(|(v, rest)| (v.to_string(), rest)).ok_or("the closing quote is missing")?
    } else if let Some(text) = value.strip_prefix('"') {
        let (mut out, mut chars) = (String::new(), text.chars());
        loop {
            match chars.next().ok_or("the closing quote is missing")? {
                '"' => break,
                '\\' => out.push(chars.next().filter(|c| matches!(c, '"' | '\\')).ok_or("only \\\" and \\\\ can follow a backslash; '...' takes text as it is")?),
                c => out.push(c),
            }
        }
        (out, chars.as_str())
    } else {
        let end = value.find(|c: char| !c.is_ascii_digit()).unwrap_or(value.len());
        if end == 0 {
            return Err("a value is a \"text\" or a whole number".into());
        }
        (value[..end].into(), &value[end..])
    };
    if !only_comment(rest) {
        return Err("unexpected text after the value".into());
    }
    Ok(Line::Pair(key.trim().into(), value))
}

/// Whether the value is a path, relative to the file.
fn is_path(key: &str) -> bool {
    PATHS.contains(&key) || key.starts_with("layers.")
}

/// Refuse a key there is not, or a value it cannot have.
fn check(key: &str, value: &str) -> Result<(), String> {
    if let Some(name) = key.strip_prefix("build.").filter(|_| BUILD.contains(&key)) {
        return Settings::default().set(name, value);
    }
    if let Some(name) = key.strip_prefix("layers.") {
        check_name(name)?;
    } else if !PATHS.contains(&key) {
        return Err(format!("unknown setting {key:?}: there are {} and layers.NAME", [&PATHS[..], &BUILD[..]].concat().join(", ")));
    }
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(format!("{key} is the path of a {}", if PATHS.contains(&key) { "directory" } else { "recipe" }));
    }
    if value.contains("://") {
        return Err(format!("{key} is a path on this computer, not an address"));
    }
    Ok(())
}

fn parse(text: &str, file: &Path) -> Result<Vec<Found>, String> {
    let (mut section, mut out) = (String::new(), Vec::<Found>::new());
    for (i, line) in text.lines().enumerate() {
        let bad = |e: String| format!("{}:{}: {e}", file.display(), i + 1);
        match parse_line(line).map_err(bad)? {
            Line::Section(name) => section = name + ".",
            Line::Pair(key, value) => {
                let key = section.clone() + &key;
                check(&key, &value).map_err(bad)?;
                if out.iter().any(|f| f.key == key) {
                    return Err(bad(format!("{key} is set twice")));
                }
                let value = if is_path(&key) { file.parent().unwrap_or(Path::new("")).join(value).display().to_string() } else { value };
                out.push(Found { key, value, from: file.display().to_string() });
            }
            Line::Nothing => {}
        }
    }
    Ok(out)
}

/// `text` with `key` set to `value`, everything else as it was.
fn edit(text: &str, key: &str, value: &str) -> Result<String, String> {
    let (section, name) = key.split_once('.').unwrap_or(("", key));
    let value = if is_path(key) { format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"")) } else { value.into() };
    let new = format!("{name} = {value}");
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    // After the last setting of the section, if the key is not there yet.
    let (mut at, mut here) = (section.is_empty().then_some(0), String::new());
    for i in 0..lines.len() {
        match parse_line(&lines[i])? {
            Line::Section(s) => {
                here = s;
                if here == section {
                    at = Some(i + 1);
                }
            }
            Line::Pair(k, _) if here == section => {
                if k == name {
                    lines[i] = new;
                    return Ok(lines.join("\n") + "\n");
                }
                at = Some(i + 1);
            }
            _ => {}
        }
    }
    match at {
        Some(i) => lines.insert(i, new),
        None => {
            if !lines.is_empty() {
                lines.push(String::new());
            }
            lines.extend([format!("[{section}]"), new]);
        }
    }
    Ok(lines.join("\n") + "\n")
}

/// Subimago's own repository, if this is in it.
pub fn repository() -> Option<PathBuf> {
    std::env::current_dir().ok()?.ancestors().find(|d| d.join("scripts/build-layer.sh").is_file() && d.join("crates/cli/Cargo.toml").is_file()).map(PathBuf::from)
}

/// Where the kernel and the layers are, if nothing says so.
fn default_kernels() -> PathBuf {
    match (repository(), std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_absolute())) {
        (Some(d), _) => d.join("image/cache/linux"),
        (None, Some(home)) => home.join(".subimago"),
        (None, None) => ".subimago".into(),
    }
}

fn project_file() -> Option<PathBuf> {
    std::env::current_dir().ok()?.ancestors().map(|d| d.join(PROJECT_FILE)).find(|f| f.is_file())
}

fn user_file() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    Some(set("XDG_CONFIG_HOME").or_else(|| Some(set("HOME")?.join(".config")))?.join("subimago/config.toml"))
}

impl Config {
    pub fn load() -> Result<Self, String> {
        let mut found = Vec::new();
        for (key, name) in PATHS.iter().zip(["SUBIMAGO_KERNELS", "SUBIMAGO_STORE"]) {
            if let Some(value) = std::env::var_os(name).filter(|v| !v.is_empty()) {
                let value = value.into_string().map_err(|_| format!("{name} is not UTF-8"))?;
                check(key, &value).map_err(|e| format!("{name}: {e}"))?;
                found.push(Found { key: key.to_string(), value, from: name.into() });
            }
        }
        for file in [project_file(), user_file()].into_iter().flatten() {
            match std::fs::read_to_string(&file) {
                Ok(text) => found.extend(parse(&text, &file)?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{}: {e}", file.display())),
            }
        }
        Ok(Self { found })
    }

    fn get(&self, key: &str) -> Option<&Found> {
        self.found.iter().find(|f| f.key == key)
    }

    pub fn kernels(&self) -> PathBuf {
        self.get("kernels").map_or_else(default_kernels, |f| f.value.clone().into())
    }

    /// The store, given where the kernel is.
    pub fn store(&self, kernels: &Path) -> PathBuf {
        self.get("store").map_or_else(|| kernels.join("store"), |f| f.value.clone().into())
    }

    pub fn build(&self) -> Settings {
        let mut s = Settings::default();
        for (name, f) in BUILD.iter().filter_map(|key| Some((&key[6..], self.get(key)?))) {
            s.set(name, &f.value).expect("checked when it was read");
        }
        s
    }

    /// The project's layers and their recipes, as written: `(name, recipe)`.
    pub fn layers(&self) -> Vec<(String, PathBuf)> {
        let mut out: Vec<(String, PathBuf)> = Vec::new();
        for f in &self.found {
            if let Some(name) = f.key.strip_prefix("layers.").filter(|n| out.iter().all(|o| o.0 != *n)) {
                out.push((name.into(), f.value.clone().into()));
            }
        }
        out
    }

    pub fn show(&self) -> String {
        let kernels = self.kernels();
        let defaults = [kernels.display().to_string(), self.store(&kernels).display().to_string()];
        let mut out = String::new();
        for (i, key) in PATHS.iter().chain(&BUILD).enumerate() {
            let (value, from) = match self.get(key) {
                Some(f) => (f.value.as_str(), f.from.as_str()),
                None => (defaults.get(i).map_or("-", |s| s), "default"),
            };
            out += &format!("{key:<14} {value}   ({from})\n");
        }
        for (name, recipe) in self.layers() {
            let key = format!("layers.{name}");
            out += &format!("{key:<14} {}   ({})\n", recipe.display(), self.get(&key).map_or("", |f| &f.from));
        }
        out
    }
}

/// Set `key` in the project's file, or the user's, and return which file that is.
pub fn set(key: &str, value: &str, user: bool) -> Result<PathBuf, String> {
    check(key, value)?;
    let here = std::env::current_dir().map_err(|e| e.to_string())?;
    let file = if user { user_file().ok_or("there is no home directory")? } else { project_file().unwrap_or_else(|| here.join(PROJECT_FILE)) };
    let dir = file.parent().expect("a file is in a directory");
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", file.display())),
    };
    parse(&text, &file)?;
    // The path was typed relative to here, not to the file.
    let value = if is_path(key) && dir != here { here.join(value).display().to_string() } else { value.into() };
    let text = edit(&text, key, &value)?;
    std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&file, text)).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(text: &str) -> Vec<(String, String)> {
        parse(text, Path::new("/p/subimago.toml")).unwrap().into_iter().map(|f| (f.key, f.value)).collect()
    }

    #[test]
    fn files_are_read_and_mistakes_named() {
        let got = values("# mine\nkernels = \"a # b\" # why\nstore='/abs\\x'\n\n[build]\nmemory = 1024#x\n");
        assert_eq!(got, [("kernels", "/p/a # b"), ("store", "/abs\\x"), ("build.memory", "1024")].map(|(a, b)| (a.to_string(), b.to_string())));
        for (bad, why) in [
            ("stor = \"x\"", "unknown setting"),
            ("a", "key = value"),
            ("kernels = x", "a value is"),
            ("kernels = \"x", "closing quote"),
            ("kernels = \"a\\n\"", "backslash"),
            ("kernels = \"\"", "a directory"),
            ("store = \"https://example.com\"", "on this computer"),
            ("[build]\ncores = 99", "1 to 16"),
            ("[build]\ncores = 1.5", "after the value"),
            ("[build]\ncores = 1\ncores = 2", "twice"),
            ("[layers]\nalpine = \"x\"", "name of a base"),
            ("[layers]\nx = \"\"", "a recipe"),
            ("[build\ncores = 1", "[name]"),
        ] {
            let e = parse(bad, Path::new("f.toml")).unwrap_err();
            assert!(e.contains(why) && e.starts_with(&format!("f.toml:{}: ", bad.lines().count().min(if why == "[name]" { 1 } else { 9 }))), "{bad:?}: {e}");
        }
    }

    #[test]
    fn the_first_place_that_sets_something_wins() {
        let c = Config { found: [parse("store = \"s\"\n[build]\ncores = 2", Path::new("/p/f")).unwrap(), parse("store = \"u\"\n[build]\ncores = 4\ndisk = 9", Path::new("/u/f")).unwrap()].concat() };
        assert_eq!(c.store(Path::new("i")), Path::new("/p/s"));
        assert_eq!(c.build(), Settings { cores: Some(2), disk: Some(9), ..Default::default() });
        let c = Config { found: parse("[layers]\nb = \"r/b\"\na = \"/a\"", Path::new("/p/f")).unwrap() };
        assert_eq!(c.layers(), [("b".to_string(), PathBuf::from("/p/r/b")), ("a".to_string(), PathBuf::from("/a"))]);
        assert_eq!(Config::default().store(Path::new("i")), Path::new("i/store"));
    }

    #[test]
    fn setting_a_value_leaves_the_rest_alone() {
        let mut text = String::new();
        for (key, value) in [("build.cores", "2"), ("store", "a \"b\" \\c"), ("build.memory", "512"), ("build.cores", "4"), ("kernels", "i")] {
            text = edit(&text, key, value).unwrap();
        }
        assert_eq!(text, "store = \"a \\\"b\\\" \\\\c\"\nkernels = \"i\"\n\n[build]\ncores = 4\nmemory = 512\n".replacen("\n\n", "\n", 1));
        assert_eq!(values(&text)[0].1, "/p/a \"b\" \\c");
        let kept = edit("# top\nstore = \"x\" # note\n\n[build] # how\ncores = 1\n", "build.disk", "7").unwrap();
        assert_eq!(kept, "# top\nstore = \"x\" # note\n\n[build] # how\ncores = 1\ndisk = 7\n");
    }
}
