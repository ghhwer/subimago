//! `subimago init` starts a project: its file, and a state folder with nothing in it yet. `subimago sync` gets what the project uses, as after a
//! clone; the commands that need an image pull it by themselves (`images.rs`).

use crate::build::{base_names, read_recipe};
use crate::config::{self, Config, PROJECT_FILE, STATE_DIR};
use crate::images::{prepare, Images};
use std::path::Path;
use subimago_store::release::check_project_name;

fn at<T>(path: &Path, r: std::io::Result<T>) -> Result<T, String> {
    r.map_err(|e| format!("{}: {e}", path.display()))
}

#[derive(Default)]
pub struct Options {
    pub name: Option<String>,
    /// As it is to be in the project's file.
    pub state: Option<String>,
}

/// The name of the directory, made to fit.
fn name_of(dir: &Path) -> Result<String, String> {
    let name = at(dir, dir.canonicalize())?.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let name: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect();
    check_project_name(&name).map_err(|e| format!("the directory's name does not do for the project, so give one with --name: {e}"))?;
    Ok(name)
}

/// Returns what to tell the user.
pub fn init(dir: &Path, o: &Options) -> Result<String, String> {
    let file = dir.join(PROJECT_FILE);
    if file.exists() {
        return Err(format!("{} is there already, so this is a project: `subimago sync` gets the kernel and the bases it uses", file.display()));
    }
    if let Some(name) = &o.name {
        check_project_name(name)?;
    }
    let settings = Config::load_with(None)?;
    let new_dir = !dir.exists();
    at(dir, std::fs::create_dir_all(dir))?;
    let done: Result<_, String> = (|| {
        let text = config::new_project(&match &o.name { Some(n) => n.clone(), None => name_of(dir)? }, o.state.as_deref())?;
        // The environment wins, as for every command.
        prepare(&settings.state().unwrap_or_else(|| dir.join(o.state.as_deref().unwrap_or(STATE_DIR))))?;
        // Last: a directory with this file is a project.
        at(&file, std::fs::write(&file, text))
    })();
    if new_dir && done.is_err() {
        let _ = std::fs::remove_dir(dir); // if nothing got there
    }
    done?;
    let go = if dir == Path::new(".") { String::new() } else { format!("cd {} && ", dir.display()) };
    Ok(format!("started a project: {}\nTry: {go}subimago run alpine", file.display()))
}

/// Get the kernel and the bases that the project uses: those in its lock file, and what its recipes and releases name besides. Returns what
/// to tell the user.
pub fn sync(from: Option<&str>, force: bool, upgrade: bool) -> Result<String, String> {
    let config = Config::load()?;
    config.project().ok_or(config::NO_PROJECT)?;
    let state = config.state().expect("a project has one");
    let mut images = Images::new(&state, &config, from);
    (images.force, images.upgrade) = (force, upgrade);
    images.kernel()?;
    let mut have = images.locked()?;
    let mut wanted: Vec<String> = config.releases().into_iter().filter_map(|r| r.layer).collect();
    for (_, recipe) in config.layers() {
        wanted.extend(base_names(&read_recipe(&recipe)?));
    }
    for base in wanted.into_iter().filter(|w| subimago_store::base_of(w).is_some()) {
        if !have.contains(&base) {
            images.base(&base)?;
            have.push(base);
        }
    }
    let bases = if have.is_empty() { "no base is used yet".into() } else { format!("the bases it uses: {}", have.join(", ")) };
    Ok(format!("the kernel is in {}, and {bases}", state.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_starts_with_its_file_and_a_state_that_git_ignores() {
        let t = std::env::temp_dir().join(format!("subimago-init-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let go = |dir: &str, name: Option<&str>, state: Option<&str>| init(&t.join(dir), &Options { name: name.map(String::from), state: state.map(String::from) });
        let read = |path: &str| std::fs::read_to_string(t.join(path)).unwrap();

        // What fails leaves nothing.
        assert!(go("alpine", None, None).unwrap_err().contains("--name"));
        assert!(!t.join("alpine").exists());
        assert!(go("x", Some("a/b/c"), None).is_err());

        go("My App", None, None).unwrap();
        assert!(read("My App/subimago.toml").contains("name = \"my-app\""));
        assert!(read("My App/.subimago/.gitignore").ends_with("\n*\n"));
        assert!(!t.join("My App/subimago.lock").exists(), "nothing is used yet");
        assert!(go("My App", None, None).unwrap_err().contains("subimago sync"));

        // The state elsewhere: in a folder with other things, those stay visible to git.
        std::fs::create_dir_all(t.join("shared")).unwrap();
        go("b", Some("acme/b"), Some("../shared")).unwrap();
        assert!(t.join("shared/store").exists() && !t.join("shared/.gitignore").exists() && !t.join("b/.subimago").exists());
        assert!(read("b/subimago.toml").contains("state = \"../shared\""));
        std::fs::remove_dir_all(&t).unwrap();
    }
}
