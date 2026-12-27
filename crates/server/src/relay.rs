//! Carries the machines' connections over plain HTTP, since a page can do nothing but `fetch()`. The protocol is in docs/RELAY.md:
//!
//! - `POST /v1/session` -> `{"id": ...}`
//! - `POST /v1/session/{id}/exchange?wait=ms`: the client's frames in, the server's out, with an `X-Seq` header. Waits up to `wait` ms
//! - `DELETE /v1/session/{id}`
//!
//! Frame: `kind:u8, stream:u32 BE, len:u32 BE, payload`.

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
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use subimago_net::policy::Policy;
use subimago_net::proto::{self, Frame};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
    sync::{mpsc, Notify, Semaphore},
    task::{AbortHandle, JoinSet},
};

/// Queued server->client DATA above this many bytes stalls the remote reader.
const MAX_INBOX_BYTES: usize = 1 << 20;
/// One exchange response carries at most about this much.
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_WAIT_MS: u64 = 30_000;
const MAX_LOOKUPS_PER_SESSION: usize = 64;
const MAX_PINGS_PER_SESSION: usize = 8;
const UDP_IDLE: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Config {
    pub policy: Policy,
    /// If set, every request must carry `Authorization: Bearer <token>`.
    pub token: Option<String>,
    pub max_sessions: usize,
    pub max_streams_per_session: usize,
    pub idle_timeout: Duration,
    /// Carry UDP flows, and `PING` frames (runs the system's `ping`).
    pub allow_udp: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            policy: Policy::default(),
            token: None,
            max_sessions: 1024,
            max_streams_per_session: 256,
            idle_timeout: Duration::from_secs(120),
            allow_udp: true,
        }
    }
}

struct StreamEntry {
    /// `None` once the client half-closed.
    tx: Option<mpsc::Sender<Vec<u8>>>,
    abort: AbortHandle,
    /// DATA bytes the client will still take; `WINDOW` frames add to it.
    window: Arc<Semaphore>,
    /// A UDP flow: each DATA frame is a datagram, dropped rather than waited for.
    datagrams: bool,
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
    /// Name lookups in progress.
    lookups: AtomicUsize,
    /// Pings in progress.
    pings: AtomicUsize,
}

impl Session {
    fn new() -> Self {
        Self {
            inbox: Mutex::default(),
            notify: Notify::new(),
            streams: Mutex::default(),
            last_seen: Mutex::new(Instant::now()),
            lookups: AtomicUsize::new(0),
            pings: AtomicUsize::new(0),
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

    /// Queue a datagram, unless the client is so far behind that it is better lost.
    fn push_datagram(&self, f: Frame) {
        let mut ib = self.inbox.lock().unwrap();
        if ib.bytes < MAX_INBOX_BYTES {
            ib.bytes += f.payload.len();
            ib.q.push_back(f);
            drop(ib);
            self.notify.notify_one();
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
                                let window = Arc::new(Semaphore::new(proto::INITIAL_WINDOW));
                                let h = tokio::spawn(stream_task(
                                    sess.clone(),
                                    f.stream,
                                    target,
                                    self.cfg.policy.clone(),
                                    rx,
                                    window.clone(),
                                ));
                                streams.insert(f.stream, StreamEntry { tx: Some(tx), abort: h.abort_handle(), window, datagrams: false });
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
                let tx = sess.streams.lock().unwrap().get(&f.stream).and_then(|e| e.tx.clone().map(|t| (t, e.datagrams)));
                match tx {
                    Some((tx, true)) => drop(tx.try_send(f.payload)),
                    Some((tx, false)) => drop(tx.send(f.payload).await),
                    None => {}
                }
            }
            proto::UDP => {
                let result = {
                    let mut streams = sess.streams.lock().unwrap();
                    if !self.cfg.allow_udp {
                        Err("UDP and ping are not allowed by this relay")
                    } else if streams.contains_key(&f.stream) {
                        Err("stream id in use")
                    } else if streams.len() >= self.cfg.max_streams_per_session {
                        Err("too many streams")
                    } else {
                        let (tx, rx) = mpsc::channel(64);
                        let target = String::from_utf8_lossy(&f.payload).into_owned();
                        let h = tokio::spawn(udp_task(sess.clone(), f.stream, target, self.cfg.policy.clone(), rx));
                        streams.insert(f.stream, StreamEntry { tx: Some(tx), abort: h.abort_handle(), window: Arc::new(Semaphore::new(0)), datagrams: true });
                        Ok(())
                    }
                };
                if let Err(e) = result {
                    sess.push(Frame::new(proto::ERROR, f.stream, e)).await;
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
            proto::WINDOW => {
                let Ok(n) = <[u8; 4]>::try_from(f.payload.as_slice()) else { return };
                if let Some(e) = sess.streams.lock().unwrap().get(&f.stream) {
                    let room = proto::INITIAL_WINDOW.saturating_sub(e.window.available_permits());
                    e.window.add_permits((u32::from_be_bytes(n) as usize).min(room));
                }
            }
            proto::RESOLVE => {
                if sess.lookups.fetch_add(1, Ordering::SeqCst) >= MAX_LOOKUPS_PER_SESSION {
                    sess.lookups.fetch_sub(1, Ordering::SeqCst);
                    return sess.push(Frame::new(proto::ERROR, f.stream, "too many lookups")).await;
                }
                let (sess, policy) = (sess.clone(), self.cfg.policy.clone());
                tokio::spawn(async move {
                    let reply = match resolve(&f.payload, &policy).await {
                        Ok(a) => Frame::new(proto::RESOLVE, f.stream, a),
                        Err(e) => Frame::new(proto::ERROR, f.stream, e),
                    };
                    sess.lookups.fetch_sub(1, Ordering::SeqCst);
                    sess.push(reply).await;
                });
            }
            proto::PING => {
                if !self.cfg.allow_udp {
                    return sess.push(Frame::new(proto::ERROR, f.stream, "UDP and ping are not allowed by this relay")).await;
                }
                if sess.pings.fetch_add(1, Ordering::SeqCst) >= MAX_PINGS_PER_SESSION {
                    sess.pings.fetch_sub(1, Ordering::SeqCst);
                    return sess.push(Frame::new(proto::ERROR, f.stream, "too many pings")).await;
                }
                let (sess, policy) = (sess.clone(), self.cfg.policy.clone());
                tokio::spawn(async move {
                    let reply = match ping(&f.payload, &policy).await {
                        Ok(()) => Frame::new(proto::PING, f.stream, Vec::new()),
                        Err(e) => Frame::new(proto::ERROR, f.stream, e),
                    };
                    sess.pings.fetch_sub(1, Ordering::SeqCst);
                    sess.push(reply).await;
                });
            }
            _ => {}
        }
    }
}

/// One echo request, through the system's `ping`: raw sockets need privileges that the
/// relay should not have. The only argument that comes from the client is a parsed address.
async fn ping(target: &[u8], policy: &Policy) -> Result<(), String> {
    let ip: std::net::Ipv4Addr = std::str::from_utf8(target).ok().and_then(|t| t.parse().ok()).ok_or("bad address")?;
    if !policy.ip_ok(ip.into()) {
        return Err("destination blocked by policy".into());
    }
    let mut cmd = tokio::process::Command::new("ping");
    cmd.args(["-n", "-c", "1", "-W", "3"]).arg(ip.to_string()).kill_on_drop(true);
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    match tokio::time::timeout(Duration::from_secs(5), cmd.status()).await {
        Ok(Ok(s)) if s.success() => Ok(()),
        Ok(Ok(_)) | Err(_) => Err("no reply".into()),
        Ok(Err(e)) => Err(format!("cannot run ping: {e}")),
    }
}

/// The addresses of a host name that the policy would let the client connect to, one per line.
async fn resolve(name: &[u8], policy: &Policy) -> Result<String, String> {
    let name = std::str::from_utf8(name).map_err(|_| "bad name")?;
    let addrs = tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host((name, 0)))
        .await
        .map_err(|_| "dns timeout")?
        .map_err(|e| format!("dns: {e}"))?;
    let allowed: Vec<String> = addrs.map(|a| a.ip()).filter(|ip| policy.ip_ok(*ip)).map(|ip| ip.to_string()).collect();
    if allowed.is_empty() {
        return Err("no address allowed by policy".into());
    }
    Ok(allowed.join("\n"))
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

async fn stream_task(sess: Arc<Session>, id: u32, target: String, policy: Policy, mut rx: mpsc::Receiver<Vec<u8>>, window: Arc<Semaphore>) {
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
                Ok(n) => {
                    // Wait until the client has room: a slow reader slows the remote, not everyone.
                    let Ok(permit) = window.acquire_many(n as u32).await else { break };
                    permit.forget();
                    s2.push(Frame::new(proto::DATA, id, &buf[..n])).await
                }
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

async fn udp_socket(target: &str, policy: &Policy) -> Result<UdpSocket, String> {
    let addr: SocketAddr = target.parse().map_err(|_| "expected ip:port")?;
    if !policy.port_ok(addr.port()) || !policy.ip_ok(addr.ip()) {
        return Err("destination blocked by policy".into());
    }
    let any: SocketAddr = if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }.parse().unwrap();
    let sock = UdpSocket::bind(any).await.map_err(|e| e.to_string())?;
    // Connected, so only the destination's datagrams come back.
    sock.connect(addr).await.map_err(|e| e.to_string())?;
    Ok(sock)
}

async fn udp_task(sess: Arc<Session>, id: u32, target: String, policy: Policy, mut rx: mpsc::Receiver<Vec<u8>>) {
    let sock = match udp_socket(&target, &policy).await {
        Ok(s) => s,
        Err(e) => {
            sess.streams.lock().unwrap().remove(&id);
            sess.push(Frame::new(proto::ERROR, id, e)).await;
            return;
        }
    };
    sess.push(Frame::new(proto::OPEN, id, Vec::new())).await;
    let mut buf = vec![0u8; proto::MAX_PAYLOAD];
    loop {
        tokio::select! {
            d = rx.recv() => match d {
                // Send errors (an ICMP unreachable, say) lose the datagram, not the flow.
                Some(d) => drop(sock.send(&d).await),
                None => break,
            },
            r = sock.recv(&mut buf) => match r {
                Ok(n) => sess.push_datagram(Frame::new(proto::DATA, id, &buf[..n])),
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            },
            _ = tokio::time::sleep(UDP_IDLE) => break,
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
    Router::new()
        .route("/v1/health", get(|| async { "ok" }))
        .route("/v1/session", post(create))
        .route("/v1/session/{id}", delete(close))
        .route("/v1/session/{id}/exchange", post(exchange))
        .layer(DefaultBodyLimit::max(4 << 20))
        .with_state(relay)
}
