//! `subimago serve [DIR]`: a web server on this computer for trying a page that runs machines. It serves the page, and what the
//! SDK loads: the kernel, and the layers in the store.
//!
//! - `/` : the files of DIR. `--mount /sdk/=DIR` puts another folder under a path
//! - `/guest/*` : the kernel and its initramfs
//! - `/bootable` GET: what can be booted: kernels, bases, and the initramfs that mounts them
//! - `/blob/DIGEST` GET, HEAD, PUT: a file of the store. PUT checks the digest; what is in it is not looked at
//! - `/blobs` POST: many at once, each as its digest (32 bytes), its length (u32, little endian) and its bytes. All of them
//!   match their digests, or none is stored
//! - `/blobs/get` POST: a JSON list of digests; those files in the same form, without what is not here or would make the reply
//!   larger than 64 MiB
//! - `/have` POST: a JSON list of digests; those that are not here
//! - `/layers` GET: the layers, damaged ones too. `chain` is the stack a layer was made on, base first, when it is known
//! - `/layers/DIGEST` DELETE: remove a layer and the data only it used. Not a base, nor one that others were made on
//! - `/names/NAME` PUT (`{"digest": ...}`), DELETE: name a layer, or forget the name
//! - `/unused` GET, DELETE: count, or remove, what no layer refers to. What was uploaded or asked about (`/have`) lately is
//!   kept: the layer it belongs to may be on its way
//! - `/relay/*` : the relay of `--relay`, so that the page needs one address only. `SUBIMAGO_RELAY_TOKEN` is added here and
//!   never reaches the browser
//!
//! It listens on 127.0.0.1 only. Writes from other sites are refused, and deleting, naming and the relay need a local name
//! (`Host`), so that a name of somebody else's that leads to 127.0.0.1 is of no use.

use super::store::{Freed, Layers, Seen};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};
use subimago_machine::vfs::sha256::sha256;
use subimago_machine::vfs::{hex, parse_hex, Digest};

const MAX_BODY: usize = 64 << 20;
const MAX_HEAD: u64 = 64 << 10;
/// How long a digest that `/have` was asked about is kept.
const ASKED: Duration = Duration::from_secs(600);

pub struct Options {
    pub dir: PathBuf,
    pub kernels: PathBuf,
    pub store: PathBuf,
    pub port: u16,
    /// Path, starting and ending with a slash, and folder.
    pub mounts: Vec<(String, PathBuf)>,
    /// `HOST:PORT` of a relay, and its token.
    pub relay: Option<(String, Option<String>)>,
}

#[derive(Default)]
struct State {
    seen: Seen,
    asked: HashMap<Digest, Instant>,
}

struct Server {
    o: Options,
    port: u16,
    /// Held while the store is changed or listed, so that a removal does not come between.
    state: Mutex<State>,
}

struct Request {
    method: String,
    /// Without the query.
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        find(&self.headers, name)
    }
}

fn find<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|h| h.0.eq_ignore_ascii_case(name)).map(|h| h.1.as_str())
}

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn new(status: u16, kind: &str, body: impl Into<Vec<u8>>) -> Self {
        Self { status, headers: vec![("Content-Type", kind.into())], body: body.into() }
    }
    fn json(status: u16, body: String) -> Self {
        Self::new(status, "application/json", body)
    }
    fn error(status: u16, why: &str) -> Self {
        Self::json(status, format!("{{\"error\": {}}}", quote(why)))
    }
}

/// A JSON string.
fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c.is_control() => write!(out, "\\u{:04x}", c as u32).expect("to a string"),
            c => out.push(c),
        }
    }
    out + "\""
}

fn quote_all<S: AsRef<str>>(all: impl IntoIterator<Item = S>) -> String {
    format!("[{}]", all.into_iter().map(|s| quote(s.as_ref())).collect::<Vec<_>>().join(", "))
}

/// A JSON list of digests. Nothing else can be in it, so there is no need for a JSON parser.
fn digests(body: &[u8]) -> Option<Vec<Digest>> {
    let list = std::str::from_utf8(body).ok()?.trim().strip_prefix('[')?.strip_suffix(']')?;
    if list.trim().is_empty() {
        return Some(Vec::new());
    }
    list.split(',').map(|d| parse_hex(d.trim().strip_prefix('"')?.strip_suffix('"')?)).collect()
}

/// `{"digest": "..."}`
fn one_digest(body: &[u8]) -> Option<Digest> {
    let inner = std::str::from_utf8(body).ok()?.trim().strip_prefix('{')?.strip_suffix('}')?;
    let value = inner.trim().strip_prefix("\"digest\"")?.trim_start().strip_prefix(':')?.trim();
    parse_hex(value.strip_prefix('"')?.strip_suffix('"')?)
}

/// The files of a `POST /blobs`, or `None` if it is cut short or a digest is wrong.
fn unpack(mut body: &[u8]) -> Option<Vec<(Digest, &[u8])>> {
    let mut out = Vec::new();
    while !body.is_empty() {
        let (head, rest) = body.split_at_checked(36)?;
        let digest: Digest = head[..32].try_into().ok()?;
        let (data, rest) = rest.split_at_checked(u32::from_le_bytes(head[32..].try_into().ok()?) as usize)?;
        if sha256(data) != digest {
            return None;
        }
        out.push((digest, data));
        body = rest;
    }
    Some(out)
}

/// `%41` and the like.
fn decode(path: &str) -> Option<String> {
    let (mut out, bytes) = (Vec::new(), path.as_bytes());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let code = bytes.get(i + 1..i + 3).filter(|c| c.iter().all(u8::is_ascii_hexdigit))?;
            out.push(u8::from_str_radix(std::str::from_utf8(code).ok()?, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Where in `dir` a path of an address leads, if to anything in there. Hidden files are not served: a project's folder can
/// have secrets in them.
fn inside(dir: &Path, path: &str) -> Option<PathBuf> {
    let mut out = dir.to_path_buf();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        if part.starts_with('.') || part.contains(['\\', '\0']) {
            return None;
        }
        out.push(part);
    }
    Some(out)
}

fn kind_of(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "txt" | "md" => "text/plain; charset=utf-8",
        "json" | "map" => "application/json",
        "wasm" => "application/wasm",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

/// `Image` or `Image-something`.
fn is_kernel(name: &str) -> bool {
    name.strip_prefix("Image").is_some_and(|rest| rest.is_empty() || rest.len() > 1 && rest.starts_with('-') && rest.chars().all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c)))
}

impl Server {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn layers(&self, state: &mut State) -> Result<Layers, Reply> {
        // Before the first layer there may be no store.
        std::fs::create_dir_all(&self.o.store).map_err(|e| e.to_string()).and_then(|_| Layers::open_seen(self.o.store.clone(), &mut state.seen)).map_err(|e| Reply::error(500, &e))
    }

    fn local_name(&self, r: &Request) -> bool {
        r.header("Host").is_some_and(|h| [format!("127.0.0.1:{}", self.port), format!("localhost:{}", self.port)].iter().any(|own| own == h))
    }

    fn answer(&self, r: &Request) -> Result<Reply, Reply> {
        let nothing = || Reply::error(404, "there is nothing here");
        let read = matches!(r.method.as_str(), "GET" | "HEAD");
        let relay = r.path.strip_prefix("/relay/");
        // Another site must not be able to fill the store, or use the relay, through the browser.
        if !read || relay.is_some() {
            if let Some(origin) = r.header("Origin").filter(|o| Some(*o) != r.header("Host").map(|h| format!("http://{h}")).as_deref()) {
                return Err(Reply::error(403, &format!("refused: {origin} is another site")));
            }
        }
        if let Some(path) = relay {
            let Some((address, token)) = self.o.relay.as_ref().filter(|_| self.local_name(r)) else { return Err(nothing()) };
            return forward(address, token.as_deref(), r, path).map_err(|_| Reply::error(502, "the relay is not answering"));
        }
        if let Some(d) = r.path.strip_prefix("/blob/") {
            return match (read, parse_hex(d)) {
                (true, Some(d)) => {
                    let data = std::fs::read(self.o.store.join(hex(&d))).map_err(|_| nothing())?;
                    let mut reply = Reply::new(200, "application/octet-stream", data);
                    reply.headers.push(("ETag", format!("\"{}\"", hex(&d))));
                    Ok(reply)
                }
                (true, None) => Err(nothing()),
                (_, Some(d)) if r.method == "PUT" => {
                    if sha256(&r.body) != d {
                        return Err(Reply::error(400, "the digest does not match"));
                    }
                    let new = self.keep(&[(d, &r.body)])?;
                    Ok(Reply::json(if new > 0 { 201 } else { 200 }, format!("{{\"digest\": \"{}\", \"bytes\": {}}}", hex(&d), r.body.len())))
                }
                _ => Err(Reply::error(400, "PUT /blob/ and a SHA-256 in hexadecimal")),
            };
        }
        let list = || digests(&r.body).ok_or_else(|| Reply::error(400, "the body must be a JSON list of digests"));
        match (r.method.as_str(), r.path.as_str()) {
            ("GET" | "HEAD", "/bootable") => Ok(Reply::json(200, self.bootable())),
            ("GET" | "HEAD", "/layers") => {
                let mut state = self.state();
                Ok(Reply::json(200, layers_json(&self.layers(&mut state)?)))
            }
            ("GET" | "DELETE", "/unused") => {
                let delete = r.method == "DELETE";
                if delete && !self.local_name(r) {
                    return Err(nothing());
                }
                let mut state = self.state();
                state.asked.retain(|_, t| t.elapsed() < ASKED);
                let asked: HashSet<_> = state.asked.keys().copied().collect();
                let Freed { blobs, bytes, recent } = self.layers(&mut state)?.prune_except(delete, &asked).map_err(|e| Reply::error(409, &e))?;
                Ok(Reply::json(200, format!("{{\"blobs\": {blobs}, \"bytes\": {bytes}, \"recent\": {recent}}}")))
            }
            ("POST", "/blobs") => {
                let blobs = unpack(&r.body).ok_or_else(|| Reply::error(400, "cut short, or a digest does not match"))?;
                let new = self.keep(&blobs)?;
                Ok(Reply::json(200, format!("{{\"blobs\": {}, \"new\": {new}}}", blobs.len())))
            }
            ("POST", "/blobs/get") => {
                let (mut out, mut sent) = (Vec::new(), HashSet::new());
                for d in list()?.into_iter().filter(|d| sent.insert(*d)) {
                    let Ok(data) = std::fs::read(self.o.store.join(hex(&d))) else { continue };
                    if out.len() + 36 + data.len() > MAX_BODY {
                        break;
                    }
                    out.extend(d);
                    out.extend((data.len() as u32).to_le_bytes());
                    out.extend(data);
                }
                Ok(Reply::new(200, "application/octet-stream", out))
            }
            ("POST", "/have") => {
                let want = list()?;
                let mut state = self.state();
                let (here, missing): (Vec<_>, Vec<_>) = want.into_iter().partition(|d| self.o.store.join(hex(d)).is_file());
                state.asked.extend(here.into_iter().map(|d| (d, Instant::now())));
                Ok(Reply::json(200, quote_all(missing.iter().map(hex))))
            }
            ("DELETE", path) if path.starts_with("/layers/") => match parse_hex(&path["/layers/".len()..]).filter(|_| self.local_name(r)) {
                Some(d) => self.remove(&d),
                None => Err(nothing()),
            },
            ("PUT" | "DELETE", path) if path.starts_with("/names/") => {
                if !self.local_name(r) {
                    return Err(nothing());
                }
                let name = &path["/names/".len()..];
                super::store::check_name(name).map_err(|e| Reply::error(400, &e))?;
                let digest = if r.method == "PUT" { Some(one_digest(&r.body).ok_or_else(|| Reply::error(400, "the body must be {\"digest\": \"...\"}"))?) } else { None };
                let mut state = self.state();
                let mut layers = self.layers(&mut state)?;
                let Some(d) = digest else {
                    return layers.remove_name(name).map(|_| Reply::json(200, format!("{{\"name\": {}}}", quote(name)))).map_err(|e| Reply::error(404, &e));
                };
                if layers.all.get(&d).is_none_or(|l| l.manifest.is_none()) {
                    return Err(Reply::error(404, "no such layer"));
                }
                layers.set_name(name, &d).map_err(|e| Reply::error(500, &e))?;
                Ok(Reply::json(200, format!("{{\"name\": {}, \"digest\": \"{}\"}}", quote(name), hex(&d))))
            }
            ("GET" | "HEAD", path) => self.file(path),
            _ => Err(nothing()),
        }
    }

    fn keep(&self, blobs: &[(Digest, &[u8])]) -> Result<usize, Reply> {
        let mut state = self.state();
        std::fs::create_dir_all(&self.o.store).map_err(|e| Reply::error(500, &e.to_string()))?;
        let mut new = 0;
        for (d, data) in blobs {
            let path = self.o.store.join(hex(d));
            if path.exists() {
                state.asked.insert(*d, Instant::now());
                continue;
            }
            // Whoever reads it sees all of it or nothing.
            let part = self.o.store.join(format!(".tmp-{}-{}", hex(d), std::process::id()));
            std::fs::write(&part, data).and_then(|_| std::fs::rename(&part, &path)).map_err(|e| Reply::error(500, &e.to_string()))?;
            new += 1;
        }
        Ok(new)
    }

    fn remove(&self, d: &Digest) -> Result<Reply, Reply> {
        let mut state = self.state();
        let mut layers = self.layers(&mut state)?;
        if !layers.all.contains_key(d) {
            return Err(Reply::error(404, "no such layer"));
        }
        let status = if layers.is_base(d) { 403 } else { 409 };
        let freed = layers.remove(d).map_err(|e| Reply::error(status, &e))?;
        let (swept, Freed { blobs, bytes, .. }) = (freed.is_some(), freed.unwrap_or_default());
        Ok(Reply::json(200, format!("{{\"digest\": \"{}\", \"chunks\": {blobs}, \"bytes\": {bytes}, \"swept\": {swept}}}", hex(d))))
    }

    fn bootable(&self) -> String {
        let entry = |name: &str| {
            let bytes = self.o.kernels.join(name).metadata().ok().filter(|m| m.is_file())?.len();
            Some(format!("{{\"id\": {0}, \"name\": {0}, \"url\": {1}, \"bytes\": {bytes}}}", quote(name), quote(&format!("guest/{name}"))))
        };
        let mut names: Vec<_> = std::fs::read_dir(&self.o.kernels).into_iter().flatten().flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| is_kernel(n)).collect();
        names.sort();
        let kernels: Vec<_> = names.iter().filter_map(|n| entry(n)).collect();
        let bases = [("alpine", "Alpine: full userland"), ("hello", "Hello: busybox only")].iter().filter_map(|(id, title)| {
            let d = parse_hex(std::fs::read_to_string(self.o.store.join(format!("names/{id}.digest"))).ok()?.trim())?;
            Some(format!("{{\"id\": \"{id}\", \"name\": \"{title}\", \"digest\": \"{}\"}}", hex(&d)))
        });
        format!("{{\"kernels\": [{}], \"initramfs\": {}, \"bases\": [{}]}}", kernels.join(", "), entry(super::setup::INITRAMFS).unwrap_or("null".into()), bases.collect::<Vec<_>>().join(", "))
    }

    fn file(&self, path: &str) -> Result<Reply, Reply> {
        let nothing = || Reply::error(404, "there is no such file");
        let mounts = self.o.mounts.iter().map(|(p, d)| (p.as_str(), d)).chain([("/guest/", &self.o.kernels), ("/", &self.o.dir)]);
        let (rest, dir) = mounts.filter_map(|(p, d)| Some((path.strip_prefix(p)?, d))).next().ok_or_else(nothing)?;
        let mut file = inside(dir, rest).ok_or_else(nothing)?;
        if file.is_dir() {
            if !path.ends_with('/') {
                let mut reply = Reply::new(301, "text/plain", "");
                // Not a second slash at the start: that would be another server.
                reply.headers.push(("Location", format!("/{}/", path.trim_start_matches('/'))));
                return Ok(reply);
            }
            file.push("index.html");
        }
        let data = std::fs::read(&file).map_err(|_| if path == "/" { Reply::new(404, "text/plain; charset=utf-8", no_page(&self.o.dir)) } else { nothing() })?;
        Ok(Reply::new(200, kind_of(&file), data))
    }

    fn connection(&self, stream: TcpStream) -> std::io::Result<()> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(120)))?;
        let mut out = stream.try_clone()?;
        let mut input = BufReader::new(stream);
        loop {
            let r = match read_request(&mut input, &mut out)? {
                Ok(Some(r)) => r,
                Ok(None) => return Ok(()),
                // What follows on this connection cannot be told apart from the rest of the request.
                Err(reply) => {
                    write_reply(&mut out, &reply, false, true)?;
                    return Ok(());
                }
            };
            let reply = self.answer(&r).unwrap_or_else(|e| e);
            // A guest with a network makes several requests a second, and a page keeps asking whether the server is there.
            if !(r.path.starts_with("/relay/") || r.path == "/bootable" || r.method == "HEAD") {
                eprintln!("{} {} {}", r.method, r.path.escape_debug(), reply.status);
            }
            let close = r.header("Connection").is_some_and(|c| c.eq_ignore_ascii_case("close"));
            write_reply(&mut out, &reply, r.method == "HEAD", close)?;
            if close {
                return Ok(());
            }
        }
    }
}

fn no_page(dir: &Path) -> String {
    let dir = dir.canonicalize().unwrap_or(dir.into());
    format!("There is no index.html in {}, the folder that `subimago serve` serves. Put your page there, or give its folder: subimago serve DIR\n", dir.display())
}

fn layers_json(l: &Layers) -> String {
    let row = |x: &super::store::Layer| {
        let m = x.manifest.as_ref();
        let saved = x.saved.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs();
        let names = l.names_of(&x.digest);
        format!(
            "{{\"digest\": \"{}\", \"bytes\": {}, \"mtime\": {saved}, \"builtOn\": {}, \"entries\": {}, \"params\": {}, \"corrupt\": {}, \"base\": {}, \"names\": {}, \"chain\": {}}}",
            hex(&x.digest),
            x.size,
            m.and_then(|m| m.built_on).map_or("null".into(), |d| quote(&hex(&d))),
            m.map_or(0, |m| m.entries.len()),
            quote_all(m.map_or(&[][..], |m| &m.params)),
            m.is_none(),
            l.is_base(&x.digest),
            quote_all(names.into_iter().filter(|n| super::store::check_name(n).is_ok())),
            x.chain.as_ref().map_or("null".into(), |c| quote_all(c.iter().map(hex))),
        )
    };
    format!("[{}]", l.all.values().map(row).collect::<Vec<_>>().join(", "))
}

/// The first line and the headers, or `None` at the end of the connection.
fn read_head(input: &mut impl BufRead) -> std::io::Result<Option<(String, Vec<(String, String)>)>> {
    let bad = |why| std::io::Error::new(std::io::ErrorKind::InvalidData, why);
    let mut input = input.take(MAX_HEAD);
    let mut line = || -> std::io::Result<String> {
        let mut text = Vec::new();
        input.read_until(b'\n', &mut text)?;
        if text.last().is_some_and(|b| *b != b'\n') {
            return Err(bad("headers cut short or too long"));
        }
        Ok(String::from_utf8(text).map_err(|_| bad("not text"))?.trim_end_matches(['\r', '\n']).to_string())
    };
    let first = line()?;
    if first.is_empty() {
        return Ok(None);
    }
    let mut headers = Vec::new();
    loop {
        let text = line()?;
        if text.is_empty() {
            return Ok(Some((first, headers)));
        }
        let (name, value) = text.split_once(':').ok_or_else(|| bad("not a header"))?;
        headers.push((name.to_string(), value.trim().to_string()));
    }
}

/// `Ok(Err(reply))`: refuse it and end the connection.
fn read_request(input: &mut impl BufRead, out: &mut impl Write) -> std::io::Result<Result<Option<Request>, Reply>> {
    let Some((first, headers)) = read_head(input)? else { return Ok(Ok(None)) };
    let mut parts = first.split(' ');
    let (Some(method), Some(target), Some("HTTP/1.1" | "HTTP/1.0"), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Ok(Err(Reply::error(400, "not a request")));
    };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let Some(path) = decode(path).filter(|p| p.starts_with('/')) else { return Ok(Err(Reply::error(400, "not a path"))) };
    if find(&headers, "Transfer-Encoding").is_some() {
        return Ok(Err(Reply::error(411, "send a Content-Length")));
    }
    let length = match find(&headers, "Content-Length").map(str::parse::<usize>) {
        None if method == "PUT" => return Ok(Err(Reply::error(411, "send a Content-Length"))),
        None => 0,
        Some(Ok(n)) if n <= MAX_BODY => n,
        Some(Ok(_)) => return Ok(Err(Reply::error(413, "larger than 64 MiB"))),
        Some(Err(_)) => return Ok(Err(Reply::error(400, "bad Content-Length"))),
    };
    if find(&headers, "Expect").is_some_and(|e| e.eq_ignore_ascii_case("100-continue")) {
        out.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    let mut body = Vec::new();
    if input.take(length as u64).read_to_end(&mut body)? < length {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(Ok(Some(Request { method: method.into(), path, query: query.into(), headers, body })))
}

fn write_reply(out: &mut impl Write, r: &Reply, head: bool, close: bool) -> std::io::Result<()> {
    let word = match r.status {
        200 => "OK",
        201 => "Created",
        301 => "Moved Permanently",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Content Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "-",
    };
    let mut text = format!("HTTP/1.1 {} {word}\r\nContent-Length: {}\r\n", r.status, r.body.len());
    for (name, value) in &r.headers {
        // Not a line of its own making.
        text += &format!("{name}: {}\r\n", value.replace(['\r', '\n'], ""));
    }
    // Isolation from other sites, without which a page gets no shared memory and so no cores that run at once.
    text += "Cache-Control: no-store\r\nCross-Origin-Opener-Policy: same-origin\r\nCross-Origin-Embedder-Policy: require-corp\r\n";
    text += if close { "Connection: close\r\n\r\n" } else { "\r\n" };
    let mut bytes = text.into_bytes();
    if !head {
        bytes.extend(&r.body); // in one piece: the browser would wait for the second
    }
    out.write_all(&bytes)
}

/// Hand a request to the relay and return its reply. In HTTP/1.0, so that the reply is not in chunks.
fn forward(address: &str, token: Option<&str>, r: &Request, path: &str) -> std::io::Result<Reply> {
    let mut stream = TcpStream::connect(address)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(45)))?; // it holds a request for up to 30 s
    let query = if r.query.is_empty() { String::new() } else { format!("?{}", r.query) };
    let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    // As it was, but for what cannot be in a request's first line.
    let path: String = path.bytes().map(|b| if b.is_ascii_graphic() && b != b'%' && b != b'?' && b != b'#' { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    let mut bytes = format!("{} /{path}{query} HTTP/1.0\r\nHost: {address}\r\n{auth}Content-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n", r.method, r.body.len()).into_bytes();
    bytes.extend(&r.body);
    stream.write_all(&bytes)?;
    let mut input = BufReader::new(stream);
    let bad = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let (first, headers) = read_head(&mut input)?.ok_or_else(bad)?;
    let status = first.split(' ').nth(1).and_then(|s| s.parse().ok()).ok_or_else(bad)?;
    let mut body = Vec::new();
    match find(&headers, "Content-Length").map(str::parse::<u64>) {
        Some(n) => {
            let n = n.map_err(|_| bad())?;
            if input.take(n).read_to_end(&mut body)? as u64 != n {
                return Err(bad());
            }
        }
        None if find(&headers, "Transfer-Encoding").is_some() => return Err(bad()),
        None => {
            input.read_to_end(&mut body)?;
        }
    }
    let headers = ["Content-Type", "X-Seq"].into_iter().filter_map(|n| Some((n, find(&headers, n)?.to_string()))).collect();
    Ok(Reply { status, headers, body })
}

/// Serve until the program is stopped.
pub fn serve(o: Options) -> Result<(), String> {
    let listener = TcpListener::bind(("127.0.0.1", o.port)).map_err(|e| format!("port {}: {e}", o.port))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    println!("serving {} on http://127.0.0.1:{port}/ (Ctrl-C stops it)", o.dir.display());
    if !o.dir.join("index.html").is_file() {
        eprint!("subimago: {}", no_page(&o.dir));
    }
    let server = Arc::new(Server { o, port, state: Mutex::default() });
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            std::thread::sleep(Duration::from_millis(50)); // out of files, perhaps
            continue;
        };
        let server = server.clone();
        // Ends when the browser is done, or goes away in the middle, which is no news.
        let _ = std::thread::Builder::new().spawn(move || server.connection(stream));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_stay_inside_the_folder() {
        let at = |p: &str| inside(Path::new("/srv"), p).map(|p| p.display().to_string());
        assert_eq!(at("a/b.js").as_deref(), Some("/srv/a/b.js"));
        assert_eq!(at("//etc/passwd").as_deref(), Some("/srv/etc/passwd"));
        for bad in ["../x", "a/../../x", ".env", "a/.git/config", "a\\..\\x", "a\0"] {
            assert_eq!(at(bad), None, "{bad:?}");
        }
        assert_eq!(decode("/a%20b%2e%2E/").as_deref(), Some("/a b../"));
        assert!(decode("/%").is_none() && decode("/%zz").is_none() && decode("/%+1").is_none() && decode("/%ff").is_none());
    }

    #[test]
    fn only_lists_of_digests_are_read() {
        let d = hex(&sha256(b"x"));
        assert_eq!(digests(b" [ ] "), Some(vec![]));
        assert_eq!(digests(format!("[\"{d}\", \"{d}\"]\n").as_bytes()), Some(vec![sha256(b"x"); 2]));
        assert_eq!(one_digest(format!("{{ \"digest\" : \"{d}\" }}").as_bytes()), Some(sha256(b"x")));
        for bad in ["", "{}", "[1]", "[\"\"]", &format!("[\"{d}\",]"), &format!("[{d}]"), &format!("\"{d}\"")] {
            assert!(digests(bad.as_bytes()).is_none() && one_digest(bad.as_bytes()).is_none(), "{bad}");
        }
        assert_eq!(quote("a\"b\\\n"), "\"a\\\"b\\\\\\u000a\"");
        assert!(is_kernel("Image") && is_kernel("Image-6.12") && !is_kernel("Image-") && !is_kernel("Images") && !is_kernel("Image-a b"));
    }
}
