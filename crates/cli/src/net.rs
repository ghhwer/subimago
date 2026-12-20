//! The gateway's host side with real sockets: what the relay does, in process.
//! The gateway has already applied the policy to the address it asks for.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::time::Duration;
use subimago_machine::net::proto::{self, Frame};

enum Outgoing {
    Data(Vec<u8>),
    Finish,
}

struct Conn {
    write: Sender<Outgoing>,
    window: Sender<usize>,
    socket: Receiver<TcpStream>,
}

/// Carries out gateway commands; results are sent as encoded frames to `events`.
pub struct Host<F: Fn(Vec<u8>) + Clone + Send + 'static> {
    conns: HashMap<u32, Conn>,
    events: F,
    allow_udp: bool,
}

fn emit(events: &impl Fn(Vec<u8>), kind: u8, stream: u32, payload: &[u8]) {
    let mut b = Vec::new();
    Frame::new(kind, stream, payload).encode(&mut b);
    events(b)
}

impl<F: Fn(Vec<u8>) + Clone + Send + 'static> Host<F> {
    pub fn new(allow_udp: bool, events: F) -> Self {
        Self { conns: HashMap::new(), events, allow_udp }
    }

    pub fn run(&mut self, commands: &[u8]) {
        for f in proto::decode_all(commands).expect("frames from the gateway") {
            match f.kind {
                proto::OPEN => {
                    let target = String::from_utf8_lossy(&f.payload).parse().ok();
                    self.conns.insert(f.stream, open(f.stream, target, self.events.clone()));
                }
                proto::DATA => {
                    if let Some(c) = self.conns.get(&f.stream) {
                        let _ = c.write.send(Outgoing::Data(f.payload));
                    }
                }
                proto::CLOSE => {
                    if let Some(c) = self.conns.get(&f.stream) {
                        let _ = c.write.send(Outgoing::Finish);
                    }
                }
                proto::RESET => {
                    if let Some(c) = self.conns.remove(&f.stream) {
                        if let Ok(s) = c.socket.try_recv() {
                            let _ = s.shutdown(Shutdown::Both);
                        }
                    }
                }
                proto::WINDOW => {
                    if let (Some(c), Ok(n)) = (self.conns.get(&f.stream), <[u8; 4]>::try_from(&f.payload[..])) {
                        let _ = c.window.send(u32::from_be_bytes(n) as usize);
                    }
                }
                proto::RESOLVE => {
                    let (events, name, id) = (self.events.clone(), String::from_utf8_lossy(&f.payload).into_owned(), f.stream);
                    std::thread::spawn(move || match (name.as_str(), 0).to_socket_addrs() {
                        Ok(a) => {
                            let v4: Vec<String> = a.filter_map(|a| match a.ip() { IpAddr::V4(v) => Some(v.to_string()), _ => None }).collect();
                            emit(&events, proto::RESOLVE, id, v4.join("\n").as_bytes())
                        }
                        Err(e) => emit(&events, proto::ERROR, id, e.to_string().as_bytes()),
                    });
                }
                proto::UDP => {
                    let target = String::from_utf8_lossy(&f.payload).parse().ok().filter(|_| self.allow_udp);
                    self.conns.insert(f.stream, datagrams(f.stream, target, self.events.clone()));
                }
                proto::PING => {
                    let (events, id, allowed) = (self.events.clone(), f.stream, self.allow_udp);
                    let target = String::from_utf8_lossy(&f.payload).parse::<std::net::Ipv4Addr>();
                    std::thread::spawn(move || {
                        let ok = allowed
                            && target.is_ok_and(|ip| {
                                let mut c = std::process::Command::new("ping");
                                c.args(["-n", "-c", "1", "-W", "3"]).arg(ip.to_string()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
                                c.status().is_ok_and(|s| s.success())
                            });
                        emit(&events, if ok { proto::PING } else { proto::ERROR }, id, &[]);
                    });
                }
                _ => {}
            }
        }
    }
}

/// A UDP flow. It ends when the gateway resets it (dropping `write`).
fn datagrams(id: u32, target: Option<SocketAddr>, events: impl Fn(Vec<u8>) + Clone + Send + 'static) -> Conn {
    let (write, writes) = channel::<Outgoing>();
    let (window, _) = channel();
    let (_, socket) = channel();
    std::thread::spawn(move || {
        let sock = target.and_then(|a| {
            let s = UdpSocket::bind("0.0.0.0:0").ok()?;
            s.connect(a).ok()?;
            s.set_read_timeout(Some(Duration::from_millis(50))).ok()?;
            Some(s)
        });
        let Some(sock) = sock else { return emit(&events, proto::ERROR, id, b"UDP not available") };
        let mut buf = vec![0u8; proto::MAX_PAYLOAD];
        loop {
            loop {
                match writes.try_recv() {
                    Ok(Outgoing::Data(d)) => drop(sock.send(&d)),
                    Ok(Outgoing::Finish) => {}
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            if let Ok(n) = sock.recv(&mut buf) {
                emit(&events, proto::DATA, id, &buf[..n]);
            }
        }
    });
    Conn { write, window, socket }
}

fn open(id: u32, target: Option<SocketAddr>, events: impl Fn(Vec<u8>) + Clone + Send + 'static) -> Conn {
    let (write, writes) = channel::<Outgoing>();
    let (window, windows) = channel::<usize>();
    let (sock_tx, socket) = channel();
    std::thread::spawn(move || {
        let connected = target.ok_or_else(|| "bad address".to_string()).and_then(|a| TcpStream::connect_timeout(&a, Duration::from_secs(10)).map_err(|e| e.to_string()));
        let (mut rd, mut wr) = match connected.and_then(|s| Ok((s.try_clone().map_err(|e| e.to_string())?, s))) {
            Ok(p) => p,
            Err(e) => return emit(&events, proto::ERROR, id, e.as_bytes()),
        };
        if let Ok(s) = wr.try_clone() {
            let _ = sock_tx.send(s);
        }
        emit(&events, proto::OPEN, id, &[]);
        let ev = events.clone();
        std::thread::spawn(move || {
            for w in writes {
                match w {
                    Outgoing::Data(d) => {
                        if wr.write_all(&d).is_err() {
                            break;
                        }
                        emit(&ev, proto::WINDOW, id, &(d.len() as u32).to_be_bytes());
                    }
                    Outgoing::Finish => {
                        let _ = wr.shutdown(Shutdown::Write);
                    }
                }
            }
        });
        let mut buf = vec![0u8; 16 * 1024];
        let mut credit = proto::INITIAL_WINDOW;
        loop {
            credit += windows.try_iter().sum::<usize>();
            while credit == 0 {
                let Ok(n) = windows.recv() else { return };
                credit += n;
            }
            let max = credit.min(buf.len());
            match rd.read(&mut buf[..max]) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    credit -= n;
                    emit(&events, proto::DATA, id, &buf[..n]);
                }
            }
        }
        emit(&events, proto::CLOSE, id, &[]);
    });
    Conn { write, window, socket }
}
