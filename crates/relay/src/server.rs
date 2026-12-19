use crate::policy::Policy;
use crate::proto::{self, Frame};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{header, HeaderMap, HeaderName, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Router,
};
use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, Notify},
    task::{AbortHandle, JoinSet},
};
use tower_http::cors::{Any, CorsLayer};

/// Queued server->client DATA above this many bytes stalls the remote reader.
const MAX_INBOX_BYTES: usize = 1 << 20;
/// One exchange response carries at most about this much.
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_WAIT_MS: u64 = 30_000;

#[derive(Clone)]
pub struct Config {
    pub policy: Policy,
    /// If set, every request must carry `Authorization: Bearer <token>`.
    pub token: Option<String>,
    pub max_sessions: usize,
    pub max_streams_per_session: usize,
    pub idle_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            policy: Policy::default(),
            token: None,
            max_sessions: 1024,
            max_streams_per_session: 256,
            idle_timeout: Duration::from_secs(120),
        }
    }
}

struct StreamEntry {
    /// `None` once the client half-closed.
    tx: Option<mpsc::Sender<Vec<u8>>>,
    abort: AbortHandle,
}

#[derive(Default)]
struct Inbox {
    q: VecDeque<Frame>,
    bytes: usize,
    /// Sequence number stamped on the next response. Concurrent exchanges can
    /// complete out of order; the client reorders by this.
    seq: u64,
}

struct Session {
    inbox: Mutex<Inbox>,
    notify: Notify,
    streams: Mutex<HashMap<u32, StreamEntry>>,
    last_seen: Mutex<Instant>,
}

impl Session {
    fn new() -> Self {
        Self {
            inbox: Mutex::default(),
            notify: Notify::new(),
            streams: Mutex::default(),
            last_seen: Mutex::new(Instant::now()),
        }
    }

    fn touch(&self) {
        *self.last_seen.lock().unwrap() = Instant::now();
    }

    fn idle_for(&self) -> Duration {
        self.last_seen.lock().unwrap().elapsed()
    }

    fn shutdown(&self) {
        for (_, e) in self.streams.lock().unwrap().drain() {
            e.abort.abort();
        }
    }

    /// Queue a frame for the client. DATA waits while the inbox is full so a
    /// slow page applies backpressure to the remote socket; control frames
    /// never wait.
    async fn push(&self, f: Frame) {
        loop {
            {
                let mut ib = self.inbox.lock().unwrap();
                if ib.bytes < MAX_INBOX_BYTES || f.kind != proto::DATA {
                    ib.bytes += f.payload.len();
                    ib.q.push_back(f);
                    drop(ib);
                    self.notify.notify_one();
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Take whatever is queued (possibly nothing), stamping a sequence number.
    fn take(&self) -> (u64, Vec<u8>) {
        let mut ib = self.inbox.lock().unwrap();
        let mut out = Vec::new();
        while out.len() < MAX_RESPONSE_BYTES {
            let Some(f) = ib.q.pop_front() else { break };
            ib.bytes -= f.payload.len();
            f.encode(&mut out);
        }
        let seq = ib.seq;
        ib.seq += 1;
        (seq, out)
    }

    async fn wait_and_take(&self, wait: Duration) -> (u64, Vec<u8>) {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            // Created before the check so a wake-up between check and await is kept.
            let notified = self.notify.notified();
            if !self.inbox.lock().unwrap().q.is_empty() || tokio::time::Instant::now() >= deadline {
                return self.take();
            }
            tokio::select! {
                _ = notified => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
    }
}

pub struct Relay {
    cfg: Config,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
}

impl Relay {
    pub fn new(cfg: Config) -> Arc<Self> {
        Arc::new(Self { cfg, sessions: Mutex::default() })
    }

    /// Drop sessions nobody has talked to for `idle_timeout`.
    pub fn spawn_reaper(self: &Arc<Self>) {
        let r = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                let dead: Vec<Arc<Session>> = {
                    let mut m = r.sessions.lock().unwrap();
                    let ids: Vec<String> = m
                        .iter()
                        .filter(|(_, s)| s.idle_for() > r.cfg.idle_timeout)
                        .map(|(k, _)| k.clone())
                        .collect();
                    ids.iter().filter_map(|k| m.remove(k)).collect()
                };
                dead.iter().for_each(|s| s.shutdown());
            }
        });
    }

    fn authorized(&self, h: &HeaderMap) -> bool {
        let Some(want) = &self.cfg.token else { return true };
        let got = h
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("");
        // Constant-time compare; length leak is acceptable.
        got.len() == want.len() && got.bytes().zip(want.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
    }

    fn session(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().unwrap().get(id).cloned()
    }

    async fn handle(&self, sess: &Arc<Session>, f: Frame) {
        match f.kind {
            proto::OPEN => {
                let result: Result<(), &'static str> = {
                    let mut streams = sess.streams.lock().unwrap();
                    if streams.contains_key(&f.stream) {
                        Err("stream id in use")
                    } else if streams.len() >= self.cfg.max_streams_per_session {
                        Err("too many streams")
                    } else {
                        match String::from_utf8(f.payload.clone()) {
                            Err(_) => Err("bad target"),
                            Ok(target) => {
                                let (tx, rx) = mpsc::channel(64);
                                let h = tokio::spawn(stream_task(
                                    sess.clone(),
                                    f.stream,
                                    target,
                                    self.cfg.policy.clone(),
                                    rx,
                                ));
                                streams.insert(f.stream, StreamEntry { tx: Some(tx), abort: h.abort_handle() });
                                Ok(())
                            }
                        }
                    }
                };
                if let Err(e) = result {
                    sess.push(Frame::new(proto::ERROR, f.stream, e)).await;
                }
            }
            proto::DATA => {
                let tx = sess.streams.lock().unwrap().get(&f.stream).and_then(|e| e.tx.clone());
                if let Some(tx) = tx {
                    let _ = tx.send(f.payload).await;
                }
            }
            proto::CLOSE => {
                if let Some(e) = sess.streams.lock().unwrap().get_mut(&f.stream) {
                    e.tx = None;
                }
            }
            proto::RESET => {
                if let Some(e) = sess.streams.lock().unwrap().remove(&f.stream) {
                    e.abort.abort();
                }
            }
            _ => {}
        }
    }
}

async fn connect(target: &str, policy: &Policy) -> Result<TcpStream, String> {
    let (host, port) = target.rsplit_once(':').ok_or("expected host:port")?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port: u16 = port.parse().map_err(|_| "bad port")?;
    if !policy.port_ok(port) {
        return Err("port not allowed".into());
    }
    let addrs: Vec<SocketAddr> = tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| "dns timeout")?
        .map_err(|e| format!("dns: {e}"))?
        .collect();
    // Policy applies to the resolved address we then connect to, so a hostname
    // cannot be rebound to an internal IP between check and use.
    let allowed: Vec<SocketAddr> = addrs.into_iter().filter(|a| policy.ip_ok(a.ip())).collect();
    if allowed.is_empty() {
        return Err("destination blocked by policy".into());
    }
    let mut last = String::from("no address");
    for a in allowed {
        match tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(a)).await {
            Ok(Ok(s)) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Ok(Err(e)) => last = e.to_string(),
            Err(_) => last = "connect timeout".into(),
        }
    }
    Err(last)
}

async fn stream_task(sess: Arc<Session>, id: u32, target: String, policy: Policy, mut rx: mpsc::Receiver<Vec<u8>>) {
    let sock = match connect(&target, &policy).await {
        Ok(s) => s,
        Err(e) => {
            sess.streams.lock().unwrap().remove(&id);
            sess.push(Frame::new(proto::ERROR, id, e)).await;
            return;
        }
    };
    sess.push(Frame::new(proto::OPEN, id, Vec::new())).await;
    let (mut rd, mut wr) = sock.into_split();

    // Reader lives in a JoinSet so aborting this task also stops it.
    let mut set = JoinSet::new();
    let s2 = sess.clone();
    set.spawn(async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => s2.push(Frame::new(proto::DATA, id, &buf[..n])).await,
            }
        }
    });

    let mut writing = true;
    loop {
        tokio::select! {
            msg = rx.recv(), if writing => match msg {
                Some(d) => if wr.write_all(&d).await.is_err() { break },
                None => { let _ = wr.shutdown().await; writing = false; }
            },
            _ = set.join_next() => break,
        }
    }
    sess.streams.lock().unwrap().remove(&id);
    sess.push(Frame::new(proto::CLOSE, id, Vec::new())).await;
}

type Shared = Arc<Relay>;

fn unauthorized() -> Response {
    (StatusCode::UNAUTHORIZED, "missing or wrong bearer token").into_response()
}

async fn create(State(r): State<Shared>, headers: HeaderMap) -> Response {
    if !r.authorized(&headers) {
        return unauthorized();
    }
    let mut m = r.sessions.lock().unwrap();
    if m.len() >= r.cfg.max_sessions {
        return (StatusCode::SERVICE_UNAVAILABLE, "too many sessions").into_response();
    }
    let id = format!("{:032x}", rand::random::<u128>());
    m.insert(id.clone(), Arc::new(Session::new()));
    let body = format!(
        r#"{{"id":"{id}","max_payload":{},"max_wait_ms":{MAX_WAIT_MS},"idle_timeout_s":{}}}"#,
        proto::MAX_PAYLOAD,
        r.cfg.idle_timeout.as_secs()
    );
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

async fn close(State(r): State<Shared>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if !r.authorized(&headers) {
        return unauthorized();
    }
    if let Some(s) = r.sessions.lock().unwrap().remove(&id) {
        s.shutdown();
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn exchange(
    State(r): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if !r.authorized(&headers) {
        return unauthorized();
    }
    let Some(sess) = r.session(&id) else {
        return (StatusCode::NOT_FOUND, "no such session").into_response();
    };
    sess.touch();
    let frames = match proto::decode_all(&body) {
        Ok(f) => f,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };
    for f in frames {
        r.handle(&sess, f).await;
    }
    let wait = q.get("wait").and_then(|w| w.parse::<u64>().ok()).unwrap_or(0).min(MAX_WAIT_MS);
    let (seq, out) = sess.wait_and_take(Duration::from_millis(wait)).await;
    sess.touch();
    (
        [
            (HeaderName::from_static("x-seq"), seq.to_string()),
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        out,
    )
        .into_response()
}

pub fn router(relay: Arc<Relay>) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any)
        .expose_headers([HeaderName::from_static("x-seq")]);
    Router::new()
        .route("/v1/health", get(|| async { "ok" }))
        .route("/v1/session", post(create))
        .route("/v1/session/{id}", delete(close))
        .route("/v1/session/{id}/exchange", post(exchange))
        .layer(DefaultBodyLimit::max(4 << 20))
        .layer(cors)
        .with_state(relay)
}
