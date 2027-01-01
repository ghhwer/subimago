//! The releases that were pushed here, and the data they are made of, in a folder of the server's own:
//!
//! ```text
//! server.toml                    the number of the folder's format, and a hash of the push token
//! blobs/DIGEST                   kernels, initramfs, layers and their data, each once
//! releases/acme/python/0.1.0     a release (`subimago_store::release`); `dev` is next to it
//! removed/acme/python/0.0.9      a release that was removed, so that its version is not used again
//! incoming/                      files on their way; emptied when the server starts
//! ```
//!
//! A file in `blobs` was last written, or part of a release that was replaced or removed, at the time it was modified: `prune` goes by that.
//!
//! Anyone may read:
//! - `GET /releases`: the names, each with its versions, the newest first, and whether there is a `dev`
//! - `GET /releases/acme/python`, `GET /releases/acme/python/0.1.0`: a release; without a version the newest, never `dev`
//! - `GET /blob/DIGEST`: a file
//! - `POST /blobs/get`: a JSON list of digests; those files, each as its digest (32 bytes), its length (u32, little endian) and its
//!   bytes, without what is not here or would make the reply larger than 16 MiB: a file that large comes from `/blob` only. The list
//!   may have 4 MiB, and has two minutes to arrive
//!
//! Files are read as they are sent, so that however many and large, each request takes little memory.
//!
//! `subimago push` needs the token. Text goes both ways:
//! - `POST /push/have`: digests, one to a line; those that are not here
//! - `POST /push/blobs`: files, written as `/blobs/get` does
//! - `PUT /push/releases/acme/python/0.1.0`: the release, last. Nobody sees anything of a push before this, and it is refused unless
//!   everything it refers to is here and right

use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path as Segments, Request, State},
    http::{header, StatusCode},
    middleware::{from_fn_with_state, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use futures_util::stream::unfold;
use serde_json::json;
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{ErrorKind, Read, Take, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, SystemTime},
};
use subimago_store::{
    release::{check_release_name, check_version, number, Release, DEV, MAX_TEXT},
    toml::{pairs, Value},
};
use subimago_vfs::{hex, parse_hex, sha256::sha256, Digest, DirStore};

const MAX_REPLY: u64 = 16 << 20;
/// How much of a reply is read at a time.
const PIECE: u64 = 64 << 10;
/// The list of `/blobs/get`, which anyone may send. The SDK asks for 2 MiB of files at a time and counts 36 bytes more for each
/// (`batches` in sdk/transfer.js). So its longest list is 58255 digests, if all files are empty: 3.7 MiB, at 67 bytes for each.
const MAX_LIST: usize = 4 << 20;
/// The list of `/push/have`, of all files of a release: about 250000 of them.
const MAX_HAVE: usize = 16 << 20;
/// Files in one request. A kernel comes whole.
const MAX_UPLOAD: usize = 64 << 20;
const SETTINGS: &str = "server.toml";
const FORMAT: &str = "1";
/// What no release uses stays this long: a push may be under way, or an app still loading what was replaced or removed.
const SPARED: Duration = Duration::from_secs(24 * 60 * 60);

pub struct Releases {
    dir: PathBuf,
    files: AtomicU64,
}

type Shared = Arc<Releases>;
/// What a request is answered if it fails.
type Refused = (StatusCode, String);

fn at<T>(path: &Path, r: std::io::Result<T>) -> Result<T, String> {
    r.map_err(|e| format!("{}: {e}", path.display()))
}

fn new_token(dir: &Path) -> Result<String, String> {
    let token = hex(&rand::random::<Digest>());
    let (file, new) = (dir.join(SETTINGS), dir.join("server.toml.new"));
    let text = format!("# Written by `subimago-server`.\nformat = {FORMAT}\n# The SHA-256 of what `subimago push` has to send. Without this line, nobody can push.\npush_token = \"{}\"\n", hex(&sha256(token.as_bytes())));
    at(&new, fs::write(&new, text))?;
    at(&file, fs::rename(&new, &file))?;
    Ok(token)
}

/// Make the folder of a server. Returns the token for pushing, which is not kept.
pub fn init(dir: &Path) -> Result<String, String> {
    if dir.join(SETTINGS).exists() {
        return Err(format!("{} is the folder of a server already. `subimago-server token` makes another push token", dir.display()));
    }
    if fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some()) {
        return Err(format!("{} has other files in it: give an empty or a new folder", dir.display()));
    }
    for sub in ["blobs", "releases", "removed", "incoming"] {
        at(dir, fs::create_dir_all(dir.join(sub)))?;
    }
    new_token(dir)
}

/// What `Releases::prune` deleted, or would, and what it left although no release uses it.
#[derive(Default)]
pub struct Pruned {
    pub files: usize,
    pub bytes: u64,
    pub recent: usize,
}

/// Each name with its versions, the newest first, and whether there is a `dev`.
type Names = BTreeMap<String, (Vec<String>, bool)>;

fn internal(e: String) -> Refused {
    // It may name a folder of this computer, which is nobody else's business.
    subimago_term::report::Report("subimago-server").error(&e);
    (StatusCode::INTERNAL_SERVER_ERROR, "the server cannot read or write its files".into())
}

fn conflict(why: String) -> Refused {
    (StatusCode::CONFLICT, why)
}

impl Releases {
    pub fn open(dir: PathBuf) -> Result<Self, String> {
        let r = Self { dir, files: AtomicU64::default() };
        r.setting("format")?;
        Ok(r)
    }

    /// Another push token; the one before is of no use any more, also for a server that runs.
    pub fn new_token(&self) -> Result<String, String> {
        new_token(&self.dir)
    }

    fn setting(&self, name: &str) -> Result<Option<String>, String> {
        let file = self.dir.join(SETTINGS);
        let text = fs::read_to_string(&file).map_err(|e| match e.kind() {
            ErrorKind::NotFound => format!("{} is not the folder of a server: `subimago-server init` makes one", self.dir.display()),
            _ => format!("{}: {e}", file.display()),
        })?;
        let (mut found, mut format) = (None, None);
        for (line, key, value) in pairs(&text, &file)? {
            let Value::One(value) = value else { return Err(format!("{}:{line}: {key} is one value, not a list", file.display())) };
            match key.as_str() {
                "format" => format = Some(value.clone()),
                "push_token" => {}
                _ => return Err(format!("{}:{line}: unknown setting {key:?}", file.display())),
            }
            if key == name {
                found = Some(value);
            }
        }
        if format.as_deref() != Some(FORMAT) {
            return Err(format!("{} was made by another version of subimago-server", self.dir.display()));
        }
        Ok(found)
    }

    /// Held while releases or what they use change, by this program or another one with the same folder, until it is dropped.
    fn alone(&self) -> Result<File, String> {
        let dir = self.dir.join("releases");
        at(&dir, File::open(&dir).and_then(|f| f.lock().map(|_| f)))
    }

    /// Remove what earlier uploads did not finish.
    pub fn tidy(&self) {
        for f in fs::read_dir(self.dir.join("incoming")).into_iter().flatten().flatten() {
            let _ = fs::remove_file(f.path());
        }
    }

    fn blobs(&self) -> DirStore {
        DirStore(self.dir.join("blobs"))
    }

    fn blob(&self, d: &Digest) -> PathBuf {
        self.dir.join("blobs").join(hex(d))
    }

    /// Write a file so that whoever reads it sees all of it or, before, what was there.
    fn write(&self, to: &Path, data: &[u8]) -> Result<(), String> {
        let new = self.dir.join("incoming").join(format!("{}-{}", std::process::id(), self.files.fetch_add(1, Ordering::Relaxed)));
        let done = File::create(&new).and_then(|mut f| f.write_all(data)).and_then(|_| fs::rename(&new, to));
        if done.is_err() {
            let _ = fs::remove_file(&new);
        }
        at(to, done)
    }

    /// Whether a file is here and is what its name says. A damaged one is removed, so that the next push sends it again. That it is
    /// on the disk, not only on its way there, `flush` sees to for all of them at once.
    fn sound(&self, d: &Digest) -> Result<bool, String> {
        let path = self.blob(d);
        match fs::read(&path) {
            Ok(data) if sha256(&data) == *d => {
                // Without a way to flush a whole filesystem and know that it worked, one file at a time.
                #[cfg(not(target_os = "linux"))]
                at(&path, File::open(&path).and_then(|f| f.sync_all()))?;
                Ok(true)
            }
            Ok(_) => at(&path, fs::remove_file(&path)).map(|_| false),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => at(&path, Err(e)),
        }
    }

    /// Have the files of releases, and their names, on the disk. One flush for all: one for each file takes minutes for a release.
    #[cfg(target_os = "linux")]
    fn flush(&self) -> Result<(), String> {
        extern "C" {
            fn syncfs(fd: std::ffi::c_int) -> std::ffi::c_int;
        }
        let dir = self.dir.join("blobs");
        let file = at(&dir, File::open(&dir))?;
        // SAFETY: the descriptor is open for as long as `file` is.
        let done = unsafe { syncfs(std::os::fd::AsRawFd::as_raw_fd(&file)) };
        at(&dir, if done == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) })
    }

    #[cfg(not(target_os = "linux"))]
    fn flush(&self) -> Result<(), String> {
        let dir = self.dir.join("blobs");
        at(&dir, File::open(&dir).and_then(|f| f.sync_all()))
    }

    pub fn names(&self) -> Result<Names, String> {
        let inside = |dir: &Path| -> Result<Vec<String>, String> { at(dir, fs::read_dir(dir).and_then(|d| d.filter_map(|e| e.map(|e| e.file_name().into_string().ok()).transpose()).collect())) };
        let (root, mut out) = (self.dir.join("releases"), Names::new());
        for owner in inside(&root)? {
            for own in inside(&root.join(&owner))? {
                let name = format!("{owner}/{own}");
                if check_release_name(&name).is_err() {
                    continue;
                }
                let all = inside(&root.join(&name))?;
                let mut versions: Vec<_> = all.iter().filter(|v| number(v).is_some()).cloned().collect();
                versions.sort_by_key(|v| std::cmp::Reverse(number(v)));
                let dev = all.iter().any(|v| v == DEV);
                if dev || !versions.is_empty() {
                    out.insert(name, (versions, dev));
                }
            }
        }
        Ok(out)
    }

    fn newest(&self, name: &str) -> Result<Option<String>, String> {
        Ok(self.names()?.remove(name).and_then(|(versions, _)| versions.into_iter().next()))
    }

    fn was_removed(&self, name: &str, version: &str) -> bool {
        self.dir.join("removed").join(name).join(version).exists()
    }

    /// The release that was at `name` last, also if it was removed.
    fn last(&self, name: &str) -> Result<Option<Release>, String> {
        let file = match self.newest(name)? {
            Some(v) => self.dir.join("releases").join(name).join(v),
            None => {
                let dir = self.dir.join("removed").join(name);
                let all = match fs::read_dir(&dir) {
                    Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                    d => at(&dir, d.and_then(|d| d.collect::<Result<Vec<_>, _>>()))?,
                };
                let newest = all.iter().filter_map(|e| Some((number(e.file_name().to_str()?)?, e.path()))).max();
                let Some((_, file)) = newest else { return Ok(None) };
                file
            }
        };
        Release::decode(&at(&file, fs::read_to_string(&file))?).map(Some)
    }

    /// Whether `remove` can remove it, and if not why.
    pub fn removable(&self, name: &str, version: &str) -> Result<(), String> {
        check_release_name(name)?;
        if version != DEV {
            check_version("a version", version)?;
        }
        match self.text(name, version)? {
            Some(_) => Ok(()),
            None if self.was_removed(name, version) => Err(format!("{name}@{version} was removed already")),
            None => Err(format!("there is no {name}@{version} here: see `subimago-server list`")),
        }
    }

    /// Withdraw a release. What only it used is for `prune`, later.
    pub fn remove(&self, name: &str, version: &str) -> Result<(), String> {
        let _alone = self.alone()?;
        self.removable(name, version)?;
        self.spare(&self.text(name, version)?.unwrap_or_default())?;
        let (dir, gone) = (self.dir.join("releases").join(name), self.dir.join("removed").join(name));
        let file = dir.join(version);
        let synced = |d: &Path| at(d, File::open(d).and_then(|f| f.sync_all()));
        if version == DEV {
            at(&file, fs::remove_file(&file))?;
        } else {
            at(&gone, fs::create_dir_all(&gone))?;
            at(&file, fs::rename(&file, gone.join(version)))?;
            synced(&gone)?;
        }
        synced(&dir)
    }

    /// Have `prune` leave the files of a release for a while: it is about to go, and an app may be loading it.
    fn spare(&self, text: &str) -> Result<(), String> {
        // Nobody is loading a damaged one.
        let Ok(all) = Release::decode(text).and_then(|r| r.blobs(&self.blobs())) else { return Ok(()) };
        for path in all.keys().map(|d| self.blob(d)) {
            match File::open(&path).and_then(|f| f.set_modified(SystemTime::now())) {
                Err(e) if e.kind() != ErrorKind::NotFound => return at(&path, Err(e)),
                _ => {}
            }
        }
        Ok(())
    }

    /// Delete the files that no release uses, or only count them. If a release cannot be read, what it uses is not known, and nothing
    /// is deleted.
    pub fn prune(&self, delete: bool) -> Result<Pruned, String> {
        let _alone = self.alone()?;
        let mut used = HashSet::new();
        for (name, (versions, dev)) in self.names()? {
            for v in versions.iter().map(String::as_str).chain(dev.then_some(DEV)) {
                let text = self.text(&name, v)?.ok_or_else(|| format!("{name}@{v} has just gone: try again"))?;
                let all = Release::decode(&text).and_then(|r| r.blobs(&self.blobs()));
                used.extend(all.map_err(|e| format!("nothing was deleted, because {name}@{v} is damaged: {e}. Push it again, or remove it"))?.into_keys());
            }
        }
        let (dir, now, mut out) = (self.dir.join("blobs"), SystemTime::now(), Pruned::default());
        for entry in at(&dir, fs::read_dir(&dir))? {
            let entry = at(&dir, entry)?;
            // Whatever else is there is not ours.
            if entry.file_name().to_str().and_then(parse_hex).is_none_or(|d| used.contains(&d)) {
                continue;
            }
            let path = entry.path();
            let (len, modified) = at(&path, entry.metadata().and_then(|m| Ok((m.len(), m.modified()?))))?;
            if now.duration_since(modified).is_ok_and(|age| age >= SPARED) {
                if delete {
                    at(&path, fs::remove_file(&path))?;
                }
                out.files += 1;
                out.bytes += len;
            } else {
                out.recent += 1;
            }
        }
        Ok(out)
    }

    /// The text of a release. The name and the version must have been checked: they become a path.
    fn text(&self, name: &str, version: &str) -> Result<Option<String>, String> {
        let file = self.dir.join("releases").join(name).join(version);
        match fs::read_to_string(&file) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => at(&file, Err(e)),
        }
    }

    fn find(&self, name: &str, version: Option<&str>) -> Result<String, Refused> {
        let none = |why: String| (StatusCode::NOT_FOUND, why);
        check_release_name(name).and_then(|_| version.filter(|v| *v != DEV).map_or(Ok(()), |v| check_version("a version", v))).map_err(none)?;
        let version = match version {
            Some(v) => v.to_string(),
            None => match self.newest(name).map_err(internal)? {
                Some(v) => v,
                None if self.text(name, DEV).map_err(internal)?.is_some() => return Err(none(format!("{name} has no version yet, only {name}@{DEV}"))),
                None => return Err(none(format!("there is no release {name} here"))),
            },
        };
        let why = || if self.was_removed(name, &version) { format!("{name}@{version} was removed") } else { format!("there is no {name}@{version} here") };
        self.text(name, &version).map_err(internal)?.ok_or_else(|| none(why()))
    }

    /// A release and the bytes of all it is made of, for `subimago-server list`.
    pub fn size(&self, name: &str, version: &str) -> Result<u64, String> {
        let text = self.text(name, version)?.ok_or("it has just gone")?;
        Ok(Release::decode(&text)?.blobs(&self.blobs())?.values().sum())
    }

    /// The bytes of all files here, of releases and of pushes that did not finish.
    pub fn used(&self) -> Result<u64, String> {
        let dir = self.dir.join("blobs");
        Ok(at(&dir, fs::read_dir(&dir))?.flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum())
    }

    /// Put a release in its place, or say why not.
    fn accept(&self, name: &str, version: &str, text: &str) -> Result<&'static str, Refused> {
        let bad = |e: String| (StatusCode::UNPROCESSABLE_ENTITY, e);
        let r = Release::decode(text).map_err(bad)?;
        if (r.name.as_str(), r.version.as_str()) != (name, version) {
            return Err(bad(format!("this is {}@{}, not {name}@{version}", r.name, r.version)));
        }
        let _alone = self.alone().map_err(internal)?;
        if self.was_removed(name, version) {
            return Err(conflict(format!("{name}@{version} was removed from this server, and a version is not used again: raise `version` in subimago.toml")));
        }
        let before = self.text(name, version).map_err(internal)?;
        if before.as_deref() != Some(text) {
            if before.is_some() && version != DEV {
                return Err(conflict(format!("{name}@{version} is here already with other contents, and a version never changes: raise `version` in subimago.toml")));
            }
            if let Some(last) = if version == DEV { None } else { self.last(name).map_err(internal)? } {
                let newest = &last.version;
                // One that was removed does not count: it may have been a mistake.
                if !self.was_removed(name, newest) && number(version) < number(newest) {
                    return Err(conflict(format!("{name} is at {newest} already: raise `version` in subimago.toml above that")));
                }
                if last.data != r.data {
                    let list = |d: &[String]| if d.is_empty() { "none".into() } else { d.join(", ") };
                    return Err(conflict(format!("`data` was {} in {newest} and is {} now. It is where the files of {name}'s users are, so it cannot change: use another name", list(&last.data), list(&r.data))));
                }
            }
        }
        // Also if it is here: pushing again repairs what was damaged.
        // The one status that makes `subimago push` send files.
        let gone = |n: usize| (StatusCode::FAILED_DEPENDENCY, format!("{n} of its files are not here, or were damaged: push it again"));
        let lacking = |all: Vec<&Digest>| all.into_iter().try_fold(0, |n, d| Ok::<_, Refused>(n + usize::from(!self.sound(d).map_err(internal)?)));
        match lacking(r.layers.iter().collect())? {
            0 => {}
            n => return Err(gone(n)),
        }
        let all = r.blobs(&self.blobs()).map_err(bad)?;
        match lacking(all.keys().collect())? {
            0 => {}
            n => return Err(gone(n)),
        }
        if let Some((d, _)) = all.iter().find(|(d, len)| self.blob(d).metadata().map_or(true, |m| m.len() != **len)) {
            return Err(bad(format!("{} has another length than the release or its layers say", &hex(d)[..12])));
        }
        // Also for a release that is here: this push may have repaired some of its files.
        self.flush().map_err(internal)?;
        if before.as_deref() == Some(text) {
            return Ok("it was there already\n");
        }
        let dir = self.dir.join("releases").join(name);
        let synced = |d: &Path| at(d, File::open(d).and_then(|f| f.sync_all()));
        let put = || {
            self.spare(before.as_deref().unwrap_or_default())?;
            at(&dir, fs::create_dir_all(&dir))?;
            self.write(&dir.join(version), text.as_bytes())?;
            synced(&dir.join(version))?;
            synced(&dir)
        };
        put().map_err(internal)?;
        Ok("pushed\n")
    }

    /// Take the files of an upload. Each is known by its digest, so a damaged one is found out here.
    fn take(&self, mut body: &[u8]) -> Result<(), Refused> {
        let bad = |why: &str| (StatusCode::BAD_REQUEST, why.to_string());
        while !body.is_empty() {
            let (head, rest) = body.split_at_checked(36).ok_or(bad("the upload ends too early"))?;
            let d: Digest = head[..32].try_into().expect("32 bytes");
            let len = u32::from_le_bytes(head[32..].try_into().expect("4 bytes")) as usize;
            let (data, rest) = rest.split_at_checked(len).ok_or(bad("the upload ends too early"))?;
            if sha256(data) != d {
                return Err(bad("a file was damaged on its way"));
            }
            self.write(&self.blob(&d), data).map_err(internal)?;
            body = rest;
        }
        Ok(())
    }

    /// A file to send, and its length. It can be read to its end also if `prune` deletes it meanwhile.
    fn open_blob(&self, d: &Digest) -> std::io::Result<(File, u64)> {
        let file = File::open(self.blob(d))?;
        let md = file.metadata()?;
        if md.is_file() { Ok((file, md.len())) } else { Err(ErrorKind::NotFound.into()) }
    }
}

/// A reply on its way, read as fast as whoever asked takes it.
struct Sending {
    releases: Shared,
    /// What is left of the file being sent.
    file: Option<Take<File>>,
    /// The files of `/blobs/get` still to come, and the bytes there is room for.
    want: std::vec::IntoIter<Digest>,
    room: u64,
}

impl Sending {
    /// The next bytes of the reply; none at its end.
    fn piece(&mut self) -> std::io::Result<Vec<u8>> {
        let mut out = Vec::new();
        while (out.len() as u64) < PIECE {
            if let Some(file) = &mut self.file {
                let n = file.by_ref().take(PIECE - out.len() as u64).read_to_end(&mut out)?;
                if file.limit() == 0 {
                    self.file = None;
                } else if n == 0 {
                    return Err(ErrorKind::UnexpectedEof.into()); // so that the reply is seen to be cut short
                }
                continue;
            }
            let Some(d) = self.want.next() else { break };
            let Ok((file, len)) = self.releases.open_blob(&d) else { continue };
            if 36 + len > MAX_REPLY {
                continue;
            }
            if 36 + len > self.room {
                self.want = Vec::new().into_iter();
                break;
            }
            self.room -= 36 + len;
            out.extend(d);
            out.extend((len as u32).to_le_bytes());
            self.file = Some(file.take(len));
        }
        Ok(out)
    }

    fn body(self) -> Body {
        Body::from_stream(unfold(Some(self), |sending| async {
            let mut sending = sending?;
            match tokio::task::spawn_blocking(move || (sending.piece(), sending)).await {
                Ok((Ok(piece), _)) if piece.is_empty() => None,
                Ok((Ok(piece), sending)) => Some((Ok(piece), Some(sending))),
                Ok((Err(e), _)) => Some((Err(e), None)),
                Err(e) => Some((Err(std::io::Error::other(e)), None)),
            }
        }))
    }
}

/// Reading files must not hold up the network of the machines.
async fn aside<T: Send + 'static>(r: Shared, work: impl FnOnce(&Releases) -> Result<T, Refused> + Send + 'static) -> Result<T, Refused> {
    tokio::task::spawn_blocking(move || work(&r)).await.map_err(|e| internal(e.to_string()))?
}

const BYTES: (header::HeaderName, &str) = (header::CONTENT_TYPE, "application/octet-stream");

fn nothing() -> Refused {
    (StatusCode::NOT_FOUND, "there is nothing here".into())
}

async fn names(State(r): State<Shared>) -> Result<Response, Refused> {
    let all = aside(r, |r| r.names().map_err(internal)).await?;
    Ok(Json(all.into_iter().map(|(name, (versions, dev))| json!({ "name": name, "versions": versions, "dev": dev })).collect::<Vec<_>>()).into_response())
}

async fn newest(State(r): State<Shared>, Segments((owner, own)): Segments<(String, String)>) -> Result<String, Refused> {
    aside(r, move |r| r.find(&format!("{owner}/{own}"), None)).await
}

async fn release(State(r): State<Shared>, Segments((owner, own, version)): Segments<(String, String, String)>) -> Result<String, Refused> {
    aside(r, move |r| r.find(&format!("{owner}/{own}"), Some(&version))).await
}

async fn blob(State(r): State<Shared>, Segments(digest): Segments<String>) -> Result<Response, Refused> {
    let d = parse_hex(&digest).ok_or_else(nothing)?;
    let (file, len) = aside(r.clone(), move |r| r.open_blob(&d).map_err(|_| nothing())).await?;
    let sending = Sending { releases: r, file: Some(file.take(len)), want: Vec::new().into_iter(), room: 0 };
    Ok(([BYTES], [(header::CONTENT_LENGTH, len)], sending.body()).into_response())
}

async fn blobs(State(r): State<Shared>, request: Request) -> Result<Response, Refused> {
    let body = crate::body(request).await?;
    let want = serde_json::from_slice::<Vec<String>>(&body).ok().and_then(|l| l.iter().map(|d| parse_hex(d)).collect::<Option<Vec<_>>>());
    let mut want = want.ok_or((StatusCode::BAD_REQUEST, "the body must be a JSON list of digests".into()))?;
    let mut once = HashSet::new();
    want.retain(|d| once.insert(*d));
    let sending = Sending { releases: r, file: None, want: want.into_iter(), room: MAX_REPLY };
    Ok(([BYTES], sending.body()).into_response())
}

async fn have(State(r): State<Shared>, body: String) -> Result<String, Refused> {
    let want: Option<Vec<Digest>> = body.lines().map(parse_hex).collect();
    let want = want.ok_or((StatusCode::BAD_REQUEST, "the body must be digests, one to a line".into()))?;
    aside(r, move |r| Ok(want.iter().filter(|d| !r.blob(d).is_file()).map(|d| hex(d) + "\n").collect())).await
}

async fn upload(State(r): State<Shared>, body: Bytes) -> Result<(), Refused> {
    aside(r, move |r| r.take(&body)).await
}

async fn accept(State(r): State<Shared>, Segments((owner, own, version)): Segments<(String, String, String)>, text: String) -> Result<&'static str, Refused> {
    aside(r, move |r| r.accept(&format!("{owner}/{own}"), &version, &text)).await
}

/// Pushing takes the token, and is not for web pages.
async fn only_with_token(State(r): State<Shared>, request: Request, next: Next) -> Response {
    // Browsers send it with every request that can change something.
    if request.headers().contains_key(header::ORIGIN) {
        return (StatusCode::FORBIDDEN, "a web page cannot push").into_response();
    }
    let given = request.headers().get(header::AUTHORIZATION).and_then(|v| v.as_bytes().strip_prefix(b"Bearer ")).map(|t| hex(&sha256(t)));
    // Read each time, so that a new token counts at once.
    match aside(r, |r| r.setting("push_token").map_err(internal)).await {
        Err(e) => e.into_response(),
        Ok(None) => (StatusCode::FORBIDDEN, "this server takes no pushes: `subimago-server token` makes a token for them").into_response(),
        Ok(token) if token == given => next.run(request).await,
        Ok(_) => (StatusCode::UNAUTHORIZED, "the push token is missing or not the right one").into_response(),
    }
}

pub fn router(releases: Releases) -> Router {
    let releases = Arc::new(releases);
    let push = Router::new()
        .route("/have", post(have).layer(DefaultBodyLimit::max(MAX_HAVE)))
        .route("/blobs", post(upload).layer(DefaultBodyLimit::max(MAX_UPLOAD)))
        .route("/releases/{owner}/{name}/{version}", put(accept).layer(DefaultBodyLimit::max(MAX_TEXT)))
        .layer(from_fn_with_state(releases.clone(), only_with_token));
    Router::new()
        .route("/releases", get(names))
        .route("/releases/{owner}/{name}", get(newest))
        .route("/releases/{owner}/{name}/{version}", get(release))
        .route("/blob/{digest}", get(blob))
        .route("/blobs/get", post(blobs).layer(DefaultBodyLimit::max(MAX_LIST)))
        .nest("/push", push)
        .with_state(releases)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::handler::Handler;

    #[test]
    fn a_reply_is_read_a_piece_at_a_time_without_what_has_gone_by_then() {
        let dir = std::env::temp_dir().join(format!("subimago-sending-{}", std::process::id()));
        init(&dir).unwrap();
        let releases = Arc::new(Releases::open(dir.clone()).unwrap());
        let (large, small) = (vec![1; 3 * PIECE as usize], vec![2; 5]);
        let want = vec![sha256(&large), sha256(&small)];
        want.iter().zip([&large, &small]).for_each(|(d, data)| fs::write(releases.blob(d), data).unwrap());
        let start = || Sending { releases: releases.clone(), file: None, want: want.clone().into_iter(), room: MAX_REPLY };
        let rest = |s: &mut Sending, mut all: Vec<u8>| -> std::io::Result<Vec<u8>> {
            loop {
                let piece = s.piece()?;
                assert!(piece.len() as u64 <= PIECE + 36);
                if piece.is_empty() {
                    return Ok(all);
                }
                all.extend(piece);
            }
        };

        // A file that is cut short under it ends the reply with an error.
        let mut sending = start();
        sending.piece().unwrap();
        File::options().write(true).open(releases.blob(&want[0])).unwrap().set_len(1).unwrap();
        assert!(rest(&mut sending, Vec::new()).is_err());
        fs::write(releases.blob(&want[0]), &large).unwrap();

        // One that is deleted is sent to its end if it was begun, and is left out if not.
        let mut sending = start();
        let first = sending.piece().unwrap();
        want.iter().for_each(|d| fs::remove_file(releases.blob(d)).unwrap());
        let got = rest(&mut sending, first).unwrap();
        assert_eq!(got, [&want[0][..], &(large.len() as u32).to_le_bytes(), &large].concat());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_list_that_does_not_end_is_refused() {
        let releases = Arc::new(Releases { dir: PathBuf::new(), files: AtomicU64::default() });
        let reply = blobs.call(Request::new(crate::tests::endless()), releases);
        let reply = tokio::time::timeout(Duration::from_secs(600), reply).await.expect("a reply");
        assert_eq!(reply.status(), StatusCode::REQUEST_TIMEOUT);
    }
}
