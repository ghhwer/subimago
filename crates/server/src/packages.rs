//! What machines are started from: the kernels with their initramfs, and the layers. Only reading.
//!
//! - `GET /bootable`: the kernels, the bases, and the initramfs that mounts layers
//! - `GET /guest/NAME`: one of those files
//! - `GET /layers`: the layers, damaged ones too. `chain` is the stack a layer was made on, base first, when it is known
//! - `GET /blob/DIGEST`: a file of the store: a layer's manifest, or a piece of its data
//! - `POST /blobs/get`: a JSON list of digests; those files, each as its digest (32 bytes), its length (u32, little endian) and its
//!   bytes, without what is not here or would make the reply larger than 16 MiB
//! - `POST /have`: a JSON list of digests; those that are not here

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};
use subimago_store::{check_name, Layer, Layers, Seen, BASES, INITRAMFS};
use subimago_vfs::{hex, parse_hex, Digest};

const MAX_REPLY: usize = 16 << 20;
/// A list of digests: about 250000 of them.
const MAX_BODY: usize = 16 << 20;

pub struct Packages {
    pub kernels: PathBuf,
    pub store: PathBuf,
    seen: Mutex<Seen>,
}

type Shared = Arc<Packages>;

fn error(status: StatusCode, why: &str) -> Response {
    (status, Json(json!({ "error": why }))).into_response()
}

fn nothing() -> Response {
    error(StatusCode::NOT_FOUND, "there is nothing here")
}

fn bytes(data: Vec<u8>) -> Response {
    ([(header::CONTENT_TYPE, "application/octet-stream")], data).into_response()
}

/// `Image` or `Image-something`.
fn is_kernel(name: &str) -> bool {
    name.strip_prefix("Image").is_some_and(|rest| rest.is_empty() || rest.len() > 1 && rest.starts_with('-') && rest.chars().all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c)))
}

fn digests(body: &[u8]) -> Result<Vec<Digest>, Response> {
    let list: Option<Vec<Digest>> = serde_json::from_slice::<Vec<String>>(body).ok().and_then(|l| l.iter().map(|d| parse_hex(d)).collect());
    list.ok_or_else(|| error(StatusCode::BAD_REQUEST, "the body must be a JSON list of digests"))
}

/// Reading files must not hold up the network of the machines.
async fn aside<T: Send + 'static>(p: Shared, work: impl FnOnce(&Packages) -> T + Send + 'static) -> Result<T, Response> {
    tokio::task::spawn_blocking(move || work(&p)).await.map_err(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "the request failed"))
}

impl Packages {
    pub fn new(kernels: PathBuf, store: PathBuf) -> Self {
        Self { kernels, store, seen: Mutex::default() }
    }

    /// What is missing for a machine to start, for whoever runs the server.
    pub fn lacking(&self) -> Vec<PathBuf> {
        let mut need = vec![self.kernels.join("Image"), self.kernels.join(INITRAMFS)];
        if !BASES.iter().any(|b| self.base(b).is_some()) {
            need.push(self.store.join(format!("names/{}.digest", BASES[0])));
        }
        need.retain(|f| !f.is_file());
        need
    }

    fn base(&self, id: &str) -> Option<Digest> {
        parse_hex(std::fs::read_to_string(self.store.join(format!("names/{id}.digest"))).ok()?.trim())
    }

    fn bootable(&self) -> Value {
        let entry = |name: &str| {
            let md = self.kernels.join(name).metadata().ok().filter(|m| m.is_file())?;
            Some(json!({ "id": name, "name": name, "url": format!("guest/{name}"), "bytes": md.len() }))
        };
        let mut names: Vec<_> = std::fs::read_dir(&self.kernels).into_iter().flatten().flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| is_kernel(n)).collect();
        names.sort();
        let title = |id| if id == "alpine" { "Alpine: full userland" } else { "Hello: busybox only" };
        json!({
            "kernels": names.iter().filter_map(|n| entry(n)).collect::<Vec<_>>(),
            "initramfs": entry(INITRAMFS),
            "bases": BASES.iter().filter_map(|id| Some(json!({ "id": id, "name": title(*id), "digest": hex(&self.base(id)?) }))).collect::<Vec<_>>(),
        })
    }

    fn layers(&self) -> Result<Value, String> {
        let layers = Layers::open_seen(self.store.clone(), &mut self.seen.lock().unwrap_or_else(|e| e.into_inner()))?;
        let row = |l: &Layer| {
            let m = l.manifest.as_ref();
            json!({
                "digest": hex(&l.digest),
                "bytes": l.size,
                "mtime": l.saved.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs(),
                "builtOn": m.and_then(|m| m.built_on).map(|d| hex(&d)),
                "entries": m.map_or(0, |m| m.entries.len()),
                "params": m.map_or(&[][..], |m| &m.params),
                "corrupt": m.is_none(),
                "base": layers.is_base(&l.digest),
                "names": layers.names_of(&l.digest).into_iter().filter(|n| check_name(n).is_ok()).collect::<Vec<_>>(),
                "chain": l.chain.as_ref().map(|c| c.iter().map(hex).collect::<Vec<_>>()),
            })
        };
        Ok(layers.all.values().map(row).collect())
    }

    fn many(&self, want: Vec<Digest>) -> Vec<u8> {
        let (mut out, mut sent) = (Vec::new(), HashSet::new());
        for d in want.into_iter().filter(|d| sent.insert(*d)) {
            let path = self.store.join(hex(&d));
            // Looked at first: a large file is not read only to be left out.
            let Ok(md) = path.metadata() else { continue };
            if !out.is_empty() && out.len() as u64 + 36 + md.len() > MAX_REPLY as u64 {
                break;
            }
            let Ok(data) = std::fs::read(path) else { continue };
            let Ok(len) = u32::try_from(data.len()) else { continue };
            out.extend(d);
            out.extend(len.to_le_bytes());
            out.extend(data);
        }
        out
    }
}

async fn bootable(State(p): State<Shared>) -> Result<Response, Response> {
    Ok(Json(aside(p, |p| p.bootable()).await?).into_response())
}

async fn layers(State(p): State<Shared>) -> Result<Response, Response> {
    match aside(p, |p| p.layers()).await? {
        Ok(list) => Ok(Json(list).into_response()),
        Err(e) => {
            // It names a folder of this computer, which is nobody else's business.
            eprintln!("subimago-server: {e}");
            Err(error(StatusCode::INTERNAL_SERVER_ERROR, "the store cannot be read"))
        }
    }
}

async fn guest(State(p): State<Shared>, Path(name): Path<String>) -> Result<Response, Response> {
    if !is_kernel(&name) && name != INITRAMFS {
        return Err(nothing());
    }
    tokio::fs::read(p.kernels.join(name)).await.map(bytes).map_err(|_| nothing())
}

async fn blob(State(p): State<Shared>, Path(digest): Path<String>) -> Result<Response, Response> {
    let d = parse_hex(&digest).ok_or_else(nothing)?;
    tokio::fs::read(p.store.join(hex(&d))).await.map(bytes).map_err(|_| nothing())
}

async fn blobs(State(p): State<Shared>, body: Bytes) -> Result<Response, Response> {
    let want = digests(&body)?;
    Ok(bytes(aside(p, move |p| p.many(want)).await?))
}

async fn have(State(p): State<Shared>, body: Bytes) -> Result<Response, Response> {
    let want = digests(&body)?;
    let missing = aside(p, move |p| want.iter().map(hex).filter(|d| !p.store.join(d).is_file()).collect::<Vec<_>>()).await?;
    Ok(Json(missing).into_response())
}

pub fn router(packages: Packages) -> Router {
    Router::new()
        .route("/bootable", get(bootable))
        .route("/guest/{name}", get(guest))
        .route("/layers", get(layers))
        .route("/blob/{digest}", get(blob))
        .route("/blobs/get", post(blobs))
        .route("/have", post(have))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(Arc::new(packages))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_kernels_are_files_to_ask_for() {
        assert!(is_kernel("Image") && is_kernel("Image-6.12"));
        for bad in ["Image-", "Images", "Image-a b", "Image-../x", "store", ""] {
            assert!(!is_kernel(bad), "{bad:?}");
        }
    }
}
