//! What need not be given on every command line, and what a project is. A flag wins over the environment (`SUBIMAGO_STATE`), then
//! come `subimago.toml` of the project (in this directory or the nearest above), the user's `~/.config/subimago/config.toml`
//! and the defaults.
//!
//! ```toml
//! remote = "https://subimago.example"  # the subimago-server that `subimago push` sends releases to
//!
//! [project]                      # only in subimago.toml, as the releases and [layers]
//! name = "acme/python"           # a name of its own, or with whose it is before a slash
//! version = "0.1.0"
//! kernel = "6.12.122-1"          # only to choose one: otherwise it is the one in subimago.lock
//! state = "build/subimago"       # the folder with the kernel and, in `store`, the layers and their names; default .subimago
//!
//! [release]                      # what others get, under the project's name
//! layer = "python"               # with all it was made on
//! data = ["/workspace", "/home"] # belongs to who uses it: an update leaves it alone
//!
//! [releases."acme/tools"]        # any number of others, with the same settings
//! layer = "tools"
//! version = "1.2.0"              # if it is not the project's
//!
//! [build]                        # as in a recipe's BUILD line, which wins over this
//! memory = 1024
//! cores = 4
//!
//! [layers]                       # what the project consists of: `subimago build` makes them all
//! python = "recipes/python.recipe"
//! ```
//!
//! Relative paths start at the file's own directory. The files are a small part of TOML: strings, whole numbers, and lists of
//! strings on one line.

use super::build::Settings;
use subimago_store::release::{check_data, check_project_name, check_release_name, check_version};
use subimago_store::toml::{pairs, parse_line, Line, Value};
use subimago_store::{base_of, check_name, check_pulled_version};
use std::path::{Path, PathBuf};

pub const PROJECT_FILE: &str = "subimago.toml";
/// The state, in the project's directory, if nothing says so.
pub const STATE_DIR: &str = ".subimago";
/// What to tell who is not in a project.
pub const NO_PROJECT: &str = "there is no project here, nor in a directory above: `subimago init` starts one in this directory, `subimago init DIR` in another";
const STATE: &str = "project.state";
const PROJECT: [&str; 6] = ["project.name", "project.version", "project.kernel", STATE, "release.layer", DATA];
/// The only setting that is a list, here and in each of `releases`.
const DATA: &str = "release.data";
/// The start of `releases.NAME.layer`, `.version` and `.data`.
const RELEASES: &str = "releases.";
/// The only setting outside a section.
const REMOTE: &str = "remote";
const BUILD: [&str; 4] = ["build.memory", "build.disk", "build.cores", "build.timeout"];

/// A setting and where it was set.
#[derive(Debug, Clone, PartialEq)]
struct Found {
    key: String,
    value: Value,
    from: String,
}

/// A release as the project describes it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Declared {
    /// None if it has the project's and that has none.
    pub name: Option<String>,
    /// Its own, or else the project's.
    pub version: Option<String>,
    pub layer: Option<String>,
    pub data: Vec<String>,
    /// Where it is in the file: `[release]` or `[releases."acme/python"]`.
    pub section: String,
}

#[derive(Debug, Default)]
pub struct Config {
    /// The first of a key counts.
    found: Vec<Found>,
    /// The project's directory, if there is one.
    project: Option<PathBuf>,
}

/// Whether the value is a path, relative to the file.
fn is_path(key: &str) -> bool {
    key == STATE || key.starts_with("layers.")
}

/// `releases.acme/python.layer` as the release's name and the setting, which has no dots.
fn release_key(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix(RELEASES)?.rsplit_once('.')
}

fn is_data(key: &str) -> bool {
    key == DATA || release_key(key).is_some_and(|(_, setting)| setting == "data")
}

/// How the section is written in the file.
fn header(section: &str) -> String {
    section.strip_prefix(RELEASES).map_or_else(|| format!("[{section}]"), |name| format!("[{RELEASES}\"{name}\"]"))
}

/// The address of a server. It goes into a file that others see, and on `curl`'s command line, so there is no password in it.
pub fn check_address(address: &str) -> Result<(), String> {
    let host = address.strip_prefix("https://").or_else(|| address.strip_prefix("http://"));
    if host.is_some_and(|h| !h.is_empty() && !h.starts_with('/') && h.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~:/[]%".contains(&b))) {
        return Ok(());
    }
    Err(format!("{address:?} is not the address of a server, such as https://subimago.example"))
}

/// Refuse a key there is not, or a value it cannot have.
fn check(key: &str, value: &Value) -> Result<(), String> {
    if key.starts_with(RELEASES) {
        let (name, setting) = release_key(key).ok_or("a release is a section of its own, such as [releases.\"acme/python\"]")?;
        check_release_name(name)?;
        if !["layer", "version", "data"].contains(&setting) {
            return Err(format!("unknown setting {setting:?}: a release has layer, version and data"));
        }
    }
    let value = match value {
        Value::List(paths) if is_data(key) => return check_data(key, paths),
        Value::One(_) if is_data(key) => return Err(format!("{key} is a list, such as [\"/home\"]")),
        Value::List(_) => return Err(format!("{key} is one value, not a list")),
        Value::One(v) => v,
    };
    if let Some(name) = key.strip_prefix("build.").filter(|_| BUILD.contains(&key)) {
        return Settings::default().set(name, value);
    }
    match release_key(key).map_or(key, |(_, setting)| if setting == "layer" { "release.layer" } else { "project.version" }) {
        "project.name" => return check_project_name(value),
        "project.version" => return check_version(key, value),
        "project.kernel" => return check_pulled_version(value),
        "release.layer" => return if base_of(value).is_some() { Ok(()) } else { check_name(value) },
        REMOTE => return check_address(value),
        STATE => {}
        "kernels" | "store" => return Err(format!("there is no setting {key:?} any more: `state` in [project] is the folder with the kernel, and with the layers in `store`")),
        _ => match key.strip_prefix("layers.") {
            Some(name) => check_name(name)?,
            None => return Err(format!("unknown setting {key:?}: there are {}, layers.NAME and releases.NAME.layer, .version and .data", [&[REMOTE][..], &PROJECT, &BUILD].concat().join(", "))),
        },
    }
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(format!("{key} is the path of a {}", if key == STATE { "directory" } else { "recipe" }));
    }
    if value.contains("://") {
        return Err(format!("{key} is a path on this computer, not an address"));
    }
    Ok(())
}

/// What the user's file cannot say, because it differs between projects.
fn check_file(key: &str, user: bool) -> Result<(), String> {
    if user && key != REMOTE && !BUILD.contains(&key) { Err(format!("{key} belongs in a project's {PROJECT_FILE}")) } else { Ok(()) }
}

fn parse(text: &str, file: &Path, user: bool) -> Result<Vec<Found>, String> {
    let mut out = Vec::<Found>::new();
    let mut released = Vec::new();
    for (line, key, value) in pairs(text, file)? {
        let bad = |e: String| format!("{}:{line}: {e}", file.display());
        check(&key, &value).and_then(|_| check_file(&key, user)).map_err(bad)?;
        if out.iter().any(|f| f.key == key) {
            return Err(bad(format!("{key} is set twice")));
        }
        let value = match value {
            Value::One(v) if is_path(&key) => Value::One(file.parent().unwrap_or(Path::new("")).join(v).display().to_string()),
            v => v,
        };
        if key == "release.layer" || release_key(&key).is_some_and(|(_, setting)| setting == "layer") {
            released.push((line, key.clone(), value.to_string()));
        }
        out.push(Found { key, value, from: file.display().to_string() });
    }
    for (line, key, layer) in released {
        if base_of(&layer).is_none() && !out.iter().any(|f| f.key == format!("layers.{layer}")) {
            return Err(format!("{}:{line}: {key} is {layer:?}, which is not in [layers]", file.display()));
        }
    }
    let name = out.iter().find(|f| f.key == "project.name").map(|f| f.value.to_string());
    if let Some(name) = name.filter(|name| out.iter().any(|f| f.key.starts_with("release.")) && out.iter().any(|f| release_key(&f.key).is_some_and(|(n, _)| n == name))) {
        return Err(format!("{}: {name} is there twice: [release] has the project's name, as {} does", file.display(), header(&format!("{RELEASES}{name}"))));
    }
    Ok(out)
}

/// `text` with `key` set to `value`, everything else as it was.
fn edit(text: &str, key: &str, value: &str) -> Result<String, String> {
    let (section, name) = if key.starts_with(RELEASES) { key.rsplit_once('.') } else { key.split_once('.') }.unwrap_or(("", key));
    let value = if BUILD.contains(&key) { value.into() } else { format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"")) };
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
            lines.extend([header(section), new]);
        }
    }
    Ok(lines.join("\n") + "\n")
}

fn project_file() -> Option<PathBuf> {
    std::env::current_dir().ok()?.ancestors().map(|d| d.join(PROJECT_FILE)).find(|f| f.is_file())
}

/// Our folder in the one that the variable names, or else in this one of the home.
fn user_dir(variable: &str, in_home: &str) -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    Some(set(variable).or_else(|| Some(set("HOME")?.join(in_home)))?.join("subimago"))
}

fn user_file() -> Option<PathBuf> {
    Some(user_dir("XDG_CONFIG_HOME", ".config")?.join("config.toml"))
}

/// Where downloads are kept for the next project.
pub fn cache_dir() -> Option<PathBuf> {
    user_dir("XDG_CACHE_HOME", ".cache")
}

impl Config {
    /// The settings here: of the project this directory is in, if it is in one.
    pub fn load() -> Result<Self, String> {
        Self::load_with(project_file())
    }

    /// The settings with this project file, if it is there.
    pub fn load_with(file: Option<PathBuf>) -> Result<Self, String> {
        let file = file.filter(|f| f.is_file());
        let project = file.as_ref().and_then(|f| f.parent()).map(PathBuf::from);
        let mut found = Vec::new();
        const NAME: &str = "SUBIMAGO_STATE";
        if let Some(value) = std::env::var_os(NAME).filter(|v| !v.is_empty()) {
            let value = Value::One(value.into_string().map_err(|_| format!("{NAME} is not UTF-8"))?);
            check(STATE, &value).map_err(|e| format!("{NAME}: {e}"))?;
            found.push(Found { key: STATE.into(), value, from: NAME.into() });
        }
        for (file, user) in [(file, false), (user_file(), true)] {
            let Some(file) = file else { continue };
            match std::fs::read_to_string(&file) {
                Ok(text) => found.extend(parse(&text, &file, user)?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{}: {e}", file.display())),
            }
        }
        Ok(Self { found, project })
    }

    fn get(&self, key: &str) -> Option<&Found> {
        self.found.iter().find(|f| f.key == key)
    }

    /// The folder with the kernel and the store. There is none outside a project, unless the environment names one.
    pub fn state(&self) -> Option<PathBuf> {
        self.get(STATE).map(|f| f.value.to_string().into()).or_else(|| Some(self.project.as_ref()?.join(STATE_DIR)))
    }

    /// The directory of the project, if this is one.
    pub fn project(&self) -> Option<&Path> {
        self.project.as_deref()
    }

    /// A setting that is one value.
    pub fn text(&self, key: &str) -> Option<String> {
        self.get(key).map(|f| f.value.to_string())
    }

    /// The version of the kernel, if the project's file says one.
    pub fn kernel(&self) -> Option<String> {
        self.text("project.kernel")
    }

    /// What the project releases, in the order of the file, but `[release]` first.
    pub fn releases(&self) -> Vec<Declared> {
        let mut own: Vec<&str> = Vec::new();
        for (name, _) in self.found.iter().filter_map(|f| release_key(&f.key)) {
            if !own.contains(&name) {
                own.push(name);
            }
        }
        let declared = |section: &str, name: Option<String>| Declared {
            name,
            version: self.text(&format!("{section}.version")).or_else(|| self.text("project.version")),
            layer: self.text(&format!("{section}.layer")),
            data: match self.get(&format!("{section}.data")) {
                Some(Found { value: Value::List(l), .. }) => l.clone(),
                _ => vec![],
            },
            section: header(section),
        };
        let first = self.found.iter().any(|f| f.key.starts_with("release.")).then(|| declared("release", self.text("project.name")));
        first.into_iter().chain(own.into_iter().map(|name| declared(&format!("{RELEASES}{name}"), Some(name.into())))).collect()
    }

    pub fn build(&self) -> Settings {
        let mut s = Settings::default();
        for (name, f) in BUILD.iter().filter_map(|key| Some((&key[6..], self.get(key)?))) {
            s.set(name, &f.value.to_string()).expect("checked when it was read");
        }
        s
    }

    /// The project's layers and their recipes, as written: `(name, recipe)`.
    pub fn layers(&self) -> Vec<(String, PathBuf)> {
        let mut out: Vec<(String, PathBuf)> = Vec::new();
        for f in &self.found {
            if let Some(name) = f.key.strip_prefix("layers.").filter(|n| out.iter().all(|o| o.0 != *n)) {
                out.push((name.into(), f.value.to_string().into()));
            }
        }
        out
    }

    pub fn show(&self) -> String {
        let mut out = String::new();
        for key in [REMOTE].iter().chain(&PROJECT).chain(&BUILD) {
            let (value, from) = match self.get(key) {
                Some(f) => (f.value.to_string(), f.from.as_str()),
                None if *key == STATE => (self.state().map_or("-".into(), |s| s.display().to_string()), "default"),
                None => ("-".into(), "default"),
            };
            out += &format!("{key:<15} {value}   ({from})\n");
        }
        for f in self.found.iter().filter(|f| f.key.starts_with(RELEASES)) {
            out += &format!("{:<15} {}   ({})\n", f.key, f.value, f.from);
        }
        for (name, recipe) in self.layers() {
            let key = format!("layers.{name}");
            out += &format!("{key:<15} {}   ({})\n", recipe.display(), self.get(&key).map_or("", |f| &f.from));
        }
        out
    }
}

/// What `subimago init` writes.
pub fn new_project(name: &str, state: Option<&str>) -> Result<String, String> {
    let text = format!(
        "[project]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n\
         # The layers that `subimago build` makes, and their recipes:\n# [layers]\n# python = \"recipes/python.recipe\"\n\n\
         # What `subimago push` releases, from one of them and all it is made on:\n# [release]\n# layer = \"python\"\n\
         # Others, each with a name of its own:\n# [releases.\"acme/tools\"]\n# layer = \"tools\"\n"
    );
    let text = match state {
        Some(dir) => edit(&text, STATE, dir)?,
        None => text,
    };
    parse(&text, Path::new(PROJECT_FILE), false)?;
    Ok(text)
}

/// Set `key` in the project's file, or the user's, and return which file that is.
pub fn set(key: &str, value: &str, user: bool) -> Result<PathBuf, String> {
    if is_data(key) {
        return Err(format!("{key} is a list: write it in {PROJECT_FILE}"));
    }
    check(key, &Value::One(value.into())).and_then(|_| check_file(key, user))?;
    let here = std::env::current_dir().map_err(|e| e.to_string())?;
    let file = if user { user_file().ok_or("there is no home directory")? } else { project_file().ok_or(NO_PROJECT)? };
    let dir = file.parent().expect("a file is in a directory");
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", file.display())),
    };
    parse(&text, &file, user)?;
    // The path was typed relative to here, not to the file.
    let value = if is_path(key) && dir != here { here.join(value).display().to_string() } else { value.into() };
    let text = edit(&text, key, &value)?;
    parse(&text, &file, user)?;
    std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&file, text)).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(text: &str) -> Vec<(String, String)> {
        parse(text, Path::new("/p/subimago.toml"), false).unwrap().into_iter().map(|f| (f.key, f.value.to_string())).collect()
    }

    #[test]
    fn files_are_read_and_mistakes_named() {
        let got = values("# mine\n[project]\nname = 'acme/python'\nversion = \"1.20.3\"\nstate = \"a # b\" # why\n\n[build]\nmemory = 1024#x\n[layers]\nx='/abs\\x'\n");
        assert_eq!(got, [("project.name", "acme/python"), ("project.version", "1.20.3"), (STATE, "/p/a # b"), ("build.memory", "1024"), ("layers.x", "/abs\\x")].map(|(a, b)| (a.to_string(), b.to_string())));
        for (bad, why) in [
            ("stor = \"x\"", "unknown setting"),
            ("kernels = \"x\"", "`state` in [project]"),
            ("a", "key = value"),
            ("[project]\nstate = x", "a value is"),
            ("[project]\nstate = \"x", "closing quote"),
            ("[project]\nstate = \"a\\n\"", "backslash"),
            ("[project]\nstate = \"\"", "a directory"),
            ("[project]\nstate = \"https://example.com\"", "on this computer"),
            ("[project]\nstate = [\"a\"]", "not a list"),
            ("[project]\nname = \"a/b/c\"", "acme/python"),
            ("[project]\nname = \"/python\"", "acme/python"),
            ("[project]\nname = \"Acme/python\"", "acme/python"),
            ("[project]\nversion = \"1.0\"", "three numbers"),
            ("[project]\nversion = \"1.0.01\"", "three numbers"),
            ("[project]\nkernel = \"v1.0.0\"", "6.12.122-1"),
            ("remote = \"example.com\"", "https://"),
            ("remote = \"https://me:pass@example.com\"", "https://"),
            ("remote = \"https://\"", "https://"),
            ("[build]\ncores = 99", "1 to 16"),
            ("[build]\ncores = 1.5", "after the value"),
            ("[build]\ncores = 1\ncores = 2", "twice"),
            ("[layers]\nalpine = \"x\"", "name of a base"),
            ("[layers]\nx = \"\"", "a recipe"),
            ("[build\ncores = 1", "[name]"),
        ] {
            let e = parse(bad, Path::new("f.toml"), false).unwrap_err();
            assert!(e.contains(why) && e.starts_with(&format!("f.toml:{}: ", bad.lines().count().min(if why == "[name]" { 1 } else { 9 }))), "{bad:?}: {e}");
        }
    }

    #[test]
    fn a_release_is_a_layer_of_the_project_and_what_belongs_to_its_user() {
        let data = |list: &str| parse(&format!("[release]\ndata = {list}"), Path::new("f"), false).map(|f| f[0].value.clone());
        assert_eq!(data("[ \"/workspace\" , '/home/a b', ] # mine"), Ok(Value::List(vec!["/workspace".into(), "/home/a b".into()])));
        assert_eq!(data("[]"), Ok(Value::List(vec![])));
        for (bad, why) in [
            ("[\"/a\"", "on one line"),
            ("[", "on one line"),
            ("[\"/a\" \"/b\"]", "on one line"),
            ("[1]", "on one line"),
            ("[\"/a\"] x", "after the value"),
            ("\"/a\"", "is a list"),
            ("[\"home\"]", "start with /"),
            ("[\"/\"]", "below /"),
            ("[\"/a/\"]", "below /"),
            ("[\"/a/../b\"]", "below /"),
            ("[\"/home\", \"/home/me\"]", "overlap"),
            ("[\"/a/b\", \"/a\"]", "overlap"),
        ] {
            let e = data(bad).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }
        assert!(data("[\"/home\", \"/home2\"]").is_ok());
        // The layers may come after it.
        assert_eq!(values("[release]\nlayer = \"x\"\n[layers]\nx = \"r\"").len(), 2);
        assert_eq!(values("[release]\nlayer = \"alpine\"\n[releases.\"a/b\"]\nlayer = \"alpine:3.25.1\"").len(), 2);
        let e = parse("[release]\nlayer = \"y\"\n[layers]\nx = \"r\"", Path::new("f"), false).unwrap_err();
        assert!(e.starts_with("f:2: ") && e.contains("not in [layers]"), "{e}");
    }

    #[test]
    fn a_project_can_have_several_releases() {
        let config = |text: &str| parse(text, Path::new("/p/f"), false).map(|found| Config { found, project: Some("/p".into()) });
        let text = "[project]\nname = \"acme/all\"\nversion = \"0.1.0\"\n[releases.\"acme/tools\"] # mine\nlayer = \"t\"\nversion = \"2.0.0\"\n[releases.'acme/python']\nlayer = \"alpine\"\ndata = [\"/home\"]\n[layers]\nt = \"r\"\n";
        let got = |c: Config| c.releases().into_iter().map(|r| (r.name.unwrap(), r.version.unwrap(), r.layer.unwrap(), r.data)).collect::<Vec<_>>();
        let one = |n: &str, v: &str, l: &str, d: &[&str]| (n.to_string(), v.to_string(), l.to_string(), d.iter().map(|d| d.to_string()).collect::<Vec<_>>());
        let two = [one("acme/tools", "2.0.0", "t", &[]), one("acme/python", "0.1.0", "alpine", &["/home"])];
        assert_eq!(got(config(text).unwrap()), two);
        // [release] is one more, under the project's name.
        let three = got(config(&format!("{text}[release]\nlayer = \"hello\"\n")).unwrap());
        assert_eq!((&three[0], &three[1..]), (&one("acme/all", "0.1.0", "hello", &[]), &two[..]));
        assert_eq!(config("[project]\nname = \"acme/all\"").unwrap().releases(), []);

        let raised = edit(text, "releases.acme/python.version", "0.2.0").and_then(|t| edit(&t, "releases.acme/new.layer", "hello")).unwrap();
        assert!(raised.contains("data = [\"/home\"]\nversion = \"0.2.0\"\n[layers]") && raised.ends_with("\n[releases.\"acme/new\"]\nlayer = \"hello\"\n"), "{raised}");
        assert_eq!(got(config(&raised).unwrap()).len(), 3);
        for (bad, why) in [
            ("[releases.acme/python]\nlayer = \"alpine\"", "in quotes"),
            ("[releases.\"acme/python\"x]\nlayer = \"alpine\"", "after the name"),
            ("[releases.\"python\"]\nlayer = \"alpine\"", "acme/python"),
            ("[releases]\nlayer = \"alpine\"", "a section of its own"),
            ("[releases.\"acme/x\"]\nname = \"a\"", "layer, version and data"),
            ("[releases.\"acme/x\"]\nlayer = \"y\"", "not in [layers]"),
            ("[releases.\"acme/x\"]\nversion = \"1\"", "three numbers"),
            ("[releases.\"acme/x\"]\ndata = \"/a\"", "is a list"),
            ("[releases.\"acme/x\"]\nlayer = \"alpine\"\n[releases.\"acme/x\"]\nlayer = \"hello\"", "twice"),
            ("[project]\nname = \"acme/x\"\n[release]\nlayer = \"alpine\"\n[releases.\"acme/x\"]\nlayer = \"hello\"", "twice"),
        ] {
            let e = config(bad).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }
    }

    #[test]
    fn the_first_place_that_sets_something_wins() {
        let project = "[project]\nstate = \"s\"\n[build]\ncores = 2\n[layers]\nb = \"r/b\"\na = \"/a\"";
        let c = Config { found: [parse(project, Path::new("/p/f"), false).unwrap(), parse("[build]\ncores = 4\ndisk = 9", Path::new("/u/f"), true).unwrap()].concat(), project: Some("/p".into()) };
        assert_eq!(c.state(), Some("/p/s".into()));
        assert_eq!(Config { found: vec![], project: Some("/p".into()) }.state(), Some("/p/.subimago".into()));
        assert_eq!(Config::default().state(), None);
        assert_eq!(c.build(), Settings { cores: Some(2), disk: Some(9), ..Default::default() });
        assert_eq!(c.layers(), [("b".to_string(), PathBuf::from("/p/r/b")), ("a".to_string(), PathBuf::from("/a"))]);
        for only_a_project in ["[project]\nname = \"x\"", "[project]\nstate = \"x\"", "[layers]\nx = \"r\"", "[release]\ndata = []", "[releases.\"a/b\"]\nlayer = \"alpine\""] {
            assert!(parse(only_a_project, Path::new("/u/f"), true).unwrap_err().contains("belongs in a project's subimago.toml"));
        }
    }

    #[test]
    fn setting_a_value_leaves_the_rest_alone() {
        let mut text = String::new();
        for (key, value) in [("build.cores", "2"), (STATE, "a \"b\" \\c"), ("build.memory", "512"), ("build.cores", "4"), ("project.version", "0.1.0")] {
            text = edit(&text, key, value).unwrap();
        }
        assert_eq!(text, "[build]\ncores = 4\nmemory = 512\n\n[project]\nstate = \"a \\\"b\\\" \\\\c\"\nversion = \"0.1.0\"\n");
        assert_eq!(values(&text)[2].1, "/p/a \"b\" \\c");
        let text = edit(&text, REMOTE, "https://a.example").and_then(|t| edit(&t, REMOTE, "http://localhost:8787")).unwrap();
        assert!(text.starts_with("remote = \"http://localhost:8787\"\n[build]\n"), "{text}");
        assert!(parse("remote = \"https://a.example\"", Path::new("/u/f"), true).is_ok());
        let kept = edit("# top\n[release]\ndata = [\"/a\"] # note\n\n[build] # how\ncores = 1\n", "build.disk", "7").unwrap();
        assert_eq!(kept, "# top\n[release]\ndata = [\"/a\"] # note\n\n[build] # how\ncores = 1\ndisk = 7\n");
    }
}
