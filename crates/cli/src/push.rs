//! `subimago push` makes the project's releases, each of a layer with all it was made on and the kernel, and sends them to the project's remote,
//! a `subimago-server`: what that lacks, and then the release (`subimago_store::release`; the requests are described in
//! `crates/server/src/releases.rs`). It is the only way for something to leave a project.
//!
//! `curl` does the sending. It gets the token on its standard input: arguments can be seen by others on this computer.

use crate::config::{Config, Declared, PROJECT_FILE};
use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use subimago_machine::vfs::sha256::sha256;
use subimago_machine::vfs::{hex, parse_hex, Digest};
use subimago_store::release::{check_release_name, Release, DEV};
use subimago_store::{Layers, INITRAMFS};

pub const TOKEN: &str = "SUBIMAGO_PUSH_TOKEN";
/// Of one request, in bytes. A larger file goes alone.
const BATCH: usize = 32 << 20;
/// Requests under way at a time.
const AT_ONCE: usize = 4;
/// What the server says when files of the release are not there yet.
const LACKING: u16 = 424;

struct Remote {
    url: String,
    token: String,
    /// Of our own, for what is sent.
    temp: PathBuf,
}

impl Drop for Remote {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.temp);
    }
}

/// Whether the address is one of this computer, so that nobody can listen in.
fn is_here(url: &str) -> bool {
    let host = url.split("://").nth(1).unwrap_or_default().split('/').next().unwrap_or_default();
    let name = host.rsplit_once(':').filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit())).map_or(host, |(name, _)| name);
    matches!(name, "localhost" | "127.0.0.1" | "[::1]")
}

impl Remote {
    fn new(url: &str) -> Result<Self, String> {
        let token = std::env::var(TOKEN).ok().filter(|t| !t.is_empty()).ok_or(format!("pushing needs the token of {url} in the environment variable {TOKEN}: `subimago-server init` printed it there"))?;
        if !token.bytes().all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\') {
            return Err(format!("{TOKEN} is not a token: it has characters that a token cannot have"));
        }
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let temp = std::env::temp_dir().join(format!("subimago-push-{}-{since}", std::process::id()));
        std::fs::create_dir(&temp).map_err(|e| format!("{}: {e}", temp.display()))?;
        Ok(Self { url: url.trim_end_matches('/').into(), token, temp })
    }

    /// The status and the body of the reply.
    fn send(&self, method: &str, path: &str, body: &[u8]) -> Result<(u16, String), String> {
        // A file for each thread: several send at once.
        let (url, file) = (format!("{}/push/{path}", self.url), self.temp.join(format!("body-{:?}", std::thread::current().id())));
        std::fs::write(&file, body).map_err(|e| format!("{}: {e}", file.display()))?;
        let mut curl = Command::new("curl")
            .args(["-sS", "--retry", "3", "--config", "-", "-X", method, "-w", "\n%{http_code}", "--data-binary"])
            .arg(format!("@{}", file.display()))
            .args(["-H", "Content-Type: application/octet-stream", "--", &url])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { "curl is needed for this, and it is not installed".into() } else { format!("curl: {e}") })?;
        let told = writeln!(curl.stdin.take().expect("it is a pipe"), "header = \"Authorization: Bearer {}\"", self.token);
        let out = curl.wait_with_output().map_err(|e| format!("curl: {e}"))?;
        if !out.status.success() || told.is_err() {
            return Err(format!("cannot reach {}", self.url));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let (body, status) = text.rsplit_once('\n').unwrap_or_default();
        Ok((status.parse().unwrap_or(0), body.into()))
    }

    /// The reply, if it is a good one.
    fn ask(&self, method: &str, path: &str, body: &[u8]) -> Result<String, String> {
        match self.send(method, path, body)? {
            (200, reply) => Ok(reply),
            (status, reply) => Err(self.refused(status, &reply)),
        }
    }

    fn refused(&self, status: u16, reply: &str) -> String {
        // It is another computer's text, and ends up on a terminal.
        let why: String = reply.trim().chars().filter(|c| !c.is_control()).take(500).collect();
        match status {
            401 => format!("{} refused the token in {TOKEN}: {why}", self.url),
            403 | 409 | 422 | 500 => format!("{}: {why}", self.url),
            _ => format!("{} answered {status}: is it the address of a subimago-server?", self.url),
        }
    }
}

/// Where the content of a release is on this computer.
struct Contents {
    store: PathBuf,
    /// The kernel and the initramfs, which are not in the store.
    files: HashMap<Digest, PathBuf>,
}

impl Contents {
    fn read(&self, d: &Digest) -> Result<Vec<u8>, String> {
        let path = self.files.get(d).cloned().unwrap_or_else(|| self.store.join(hex(d)));
        let data = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if sha256(&data) == *d { Ok(data) } else { Err(format!("{} is damaged. Nothing was released", path.display())) }
    }
}

/// A release that the project describes, of what is built now.
fn release(declared: Declared, layers: &Layers, state: &Path, dev: bool) -> Result<(Release, HashMap<Digest, PathBuf>), String> {
    let lacks = |what: &str, example: &str| format!("a release needs {what} in {PROJECT_FILE}, such as {example}");
    let name = declared.name.ok_or_else(|| lacks("`name` in [project]", "name = \"acme/python\""))?;
    check_release_name(&name).map_err(|e| format!("{PROJECT_FILE}: {e}"))?;
    let version = if dev { DEV.into() } else { declared.version.ok_or_else(|| lacks("`version` in [project]", "version = \"0.1.0\""))? };
    let what = declared.layer.ok_or_else(|| lacks(&format!("`layer` in {}", declared.section), "layer = \"python\""))?;
    let layer = layers.find(&what).map_err(|e| format!("{e}. `subimago build` makes it"))?;
    let mut data = declared.data;
    data.sort();
    let mut files = HashMap::new();
    let mut file = |name: &str| {
        let path = state.join(name);
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let d = sha256(&bytes);
        files.insert(d, path);
        Ok::<_, String>((d, bytes.len() as u64))
    };
    let mut r = Release { name, version, kernel: file("Image")?, initramfs: file(INITRAMFS)?, layers: layers.stack(layer)?, data, secrets: vec![] };
    r.secrets = r.layers.iter().filter_map(|d| layers.all.get(d)?.manifest.as_ref()).flat_map(|m| m.params.clone()).collect();
    r.secrets.sort();
    r.secrets.dedup();
    Ok((r, files))
}

/// Send what the remote lacks. Returns how many bytes that were.
fn send(remote: &Remote, all: &HashMap<Digest, u64>, contents: &Contents) -> Result<u64, String> {
    let list: String = all.keys().map(|d| hex(d) + "\n").collect();
    let lacking = remote.ask("POST", "have", list.as_bytes())?;
    let lacking = lacking.lines().map(|l| parse_hex(l).filter(|d| all.contains_key(d))).collect::<Option<Vec<_>>>().ok_or(format!("{} did not answer as a subimago-server does", remote.url))?;
    let total: u64 = lacking.iter().map(|d| all[d]).sum();
    eprintln!("subimago: sending {} of {} files, {}", lacking.len(), all.len(), super::size(total));
    let groups = batches(&lacking, all);
    let (next, sent, failed) = (AtomicUsize::new(0), AtomicU64::new(0), AtomicBool::new(false));
    let worker = || -> Result<(), String> {
        while !failed.load(Ordering::Relaxed) {
            let Some(group) = groups.get(next.fetch_add(1, Ordering::Relaxed)) else { break };
            let mut body = Vec::new();
            for d in *group {
                let data = contents.read(d)?;
                body.extend(d);
                body.extend(u32::try_from(data.len()).map_err(|_| "a file is too large to send")?.to_le_bytes());
                body.extend(&data);
            }
            remote.ask("POST", "blobs", &body)?;
            sent.fetch_add(group.iter().map(|d| all[d]).sum(), Ordering::Relaxed);
        }
        Ok(())
    };
    let progress = || {
        let done = sent.load(Ordering::Relaxed);
        format!("{} of {} sent, {}%", super::size(done), super::size(total), done * 100 / total.max(1))
    };
    showing(progress, || {
        std::thread::scope(|scope| {
            let worker = &worker;
            let failed = &failed;
            let workers: Vec<_> = (0..AT_ONCE.min(groups.len())).map(|_| scope.spawn(move || worker().inspect_err(|_| failed.store(true, Ordering::Relaxed)))).collect();
            workers.into_iter().try_for_each(|w| w.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
        })
    })?;
    Ok(total)
}

/// Split into what goes in one request each.
fn batches<'a>(files: &'a [Digest], sizes: &HashMap<Digest, u64>) -> Vec<&'a [Digest]> {
    let (mut out, mut from, mut sum) = (Vec::new(), 0, 0);
    for (i, d) in files.iter().enumerate() {
        let size = sizes[d] as usize + 36; // its digest and length go with it
        if i > from && sum + size > BATCH {
            out.push(&files[from..i]);
            (from, sum) = (i, 0);
        }
        sum += size;
    }
    if from < files.len() {
        out.push(&files[from..]);
    }
    out
}

/// Do `work`, and on a terminal keep a line that says how it goes and for how long, so that a wait does not look like a hang.
fn showing<T>(status: impl Fn() -> String + Sync, work: impl FnOnce() -> T) -> T {
    if !std::io::stderr().is_terminal() {
        return work();
    }
    let (done, began) = (mpsc::channel::<()>(), Instant::now());
    std::thread::scope(|scope| {
        let (stop, stopped, status) = (done.0, done.1, &status);
        scope.spawn(move || {
            let draw = || eprint!("\r\x1b[Ksubimago: {} ({} s)", status(), began.elapsed().as_secs());
            // Nothing for what is over at once.
            let mut drawn = false;
            while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(Duration::from_millis(500)) {
                draw();
                drawn = true;
            }
            if drawn {
                draw();
                eprintln!();
            }
        });
        let out = work();
        drop(stop);
        out
    })
}

/// Push the releases called `wanted`, or all of them. Says on standard output what was done.
pub fn push(config: &Config, layers: &Layers, state: &Path, wanted: &[String], dev: bool, address: Option<&str>) -> Result<(), String> {
    let address = match address {
        Some(a) => super::config::check_address(a).map(|_| a.to_string())?,
        None => config.text("remote").ok_or("there is no remote to push to: `subimago remote set ADDRESS` sets that of the project, the address of a subimago-server")?,
    };
    let mut declared = config.releases();
    if declared.is_empty() {
        return Err(format!("a release needs `layer` in [release] in {PROJECT_FILE}, such as layer = \"python\", or in a section of its own, such as [releases.\"acme/python\"]"));
    }
    let names: Vec<_> = declared.iter().filter_map(|d| d.name.clone()).collect();
    if let Some(w) = wanted.iter().find(|w| !names.contains(w)) {
        return Err(format!("{PROJECT_FILE} has no release {w:?}: there {} {}", if names.len() == 1 { "is" } else { "are" }, names.join(", ")));
    }
    declared.retain(|d| wanted.is_empty() || d.name.as_ref().is_some_and(|n| wanted.contains(n)));
    // All are looked at before the first is sent.
    let releases = declared.into_iter().map(|d| release(d, layers, state, dev)).collect::<Result<Vec<_>, _>>()?;
    let remote = Remote::new(&address)?;
    if address.starts_with("http://") && !is_here(&address) {
        eprintln!("subimago: {address} has no HTTPS: whoever can listen in on the way there gets the token");
    }
    let (count, mut failed) = (releases.len(), Vec::new());
    for (release, files) in releases {
        let name = release.name.clone();
        match push_one(&remote, layers, release, files, dev) {
            Ok(done) => println!("{done}"),
            Err(e) if count == 1 => return Err(e),
            // They do not depend on each other.
            Err(e) => {
                eprintln!("subimago: {name}: {e}");
                failed.push(name);
            }
        }
    }
    if failed.is_empty() { Ok(()) } else { Err(format!("{} of {count} releases not pushed: {}", failed.len(), failed.join(", "))) }
}

/// Returns what to tell the user.
fn push_one(remote: &Remote, layers: &Layers, release: Release, files: HashMap<Digest, PathBuf>, dev: bool) -> Result<String, String> {
    let (called, address) = (format!("{}@{}", release.name, release.version), &remote.url);
    let all = release.blobs(&layers.store)?;
    let text = release.encode()?;
    eprintln!("subimago: {called} to {address}");
    let (path, contents) = (format!("releases/{}/{}", release.name, release.version), Contents { store: layers.store.0.clone(), files });
    let mut sent = 0;
    // The release goes first too: if the remote does not want it, nothing need be sent. Then again for what it found damaged.
    for _ in 0..3 {
        let answer = showing(|| "server is checking".into(), || remote.send("PUT", &path, text.as_bytes()))?;
        match answer {
            (200, reply) if reply.starts_with("it was there") && sent == 0 => return Ok(format!("{called} is at {address} already, just as it is here")),
            (200, _) => return Ok(format!("pushed {called} to {address}, {} sent{}", super::size(sent), if dev { ". An app gets it only if it asks for @dev" } else { "" })),
            (LACKING, _) => sent += send(remote, &all, &contents)?,
            (status, reply) => return Err(remote.refused(status, &reply)),
        }
    }
    Err(format!("{address} says that files are missing which it was sent. Nothing was released"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_hold_all_files_in_order() {
        let files: Vec<Digest> = (0..5u8).map(|i| [i; 32]).collect();
        let sizes = files.iter().copied().zip([BATCH as u64 - 36, 1, BATCH as u64 + 1, 2, 3]).collect();
        let lengths: Vec<_> = batches(&files, &sizes).iter().map(|b| b.len()).collect();
        assert_eq!(lengths, [1, 1, 1, 2]);
        assert_eq!(batches(&files, &sizes).concat(), files);
        assert!(batches(&[], &sizes).is_empty());
    }

    #[test]
    fn only_this_computer_needs_no_https() {
        for here in ["http://127.0.0.1:8787", "http://localhost", "http://localhost/x", "http://[::1]:80/"] {
            assert!(is_here(here), "{here}");
        }
        for not in ["http://localhost.example", "http://127.0.0.1.example:80", "http://example/localhost", "http://192.168.0.1"] {
            assert!(!is_here(not), "{not}");
        }
    }
}
