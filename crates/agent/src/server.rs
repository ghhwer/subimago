//! Accepting streams, and what all requests need.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use subimago_agent::*;

/// The longest a command waits for the guest's network to be up.
const NETWORK_WAIT: Duration = Duration::from_secs(8);

pub fn check(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

fn vsock(cid: u32) -> io::Result<(OwnedFd, libc::sockaddr_vm)> {
    unsafe {
        let fd = OwnedFd::from_raw_fd(check(libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0))?);
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_cid = cid;
        addr.svm_port = PORT;
        Ok((fd, addr))
    }
}

/// Returns in the process that was started; one of its own serves from then on.
pub fn listen() -> io::Result<()> {
    unsafe { libc::umask(0o022) };
    // Out of memory, the kernel should pick a program and not what the host needs to look into it.
    let _ = std::fs::write("/proc/self/oom_score_adj", "-1000");
    let size = std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t;
    let (l, addr) = vsock(libc::VMADDR_CID_ANY)?;
    unsafe {
        check(libc::bind(l.as_raw_fd(), &addr as *const _ as *const _, size))?;
        check(libc::listen(l.as_raw_fd(), 64))?;
        // What started us goes on now; nothing else runs in this process yet.
        if check(libc::fork())? != 0 {
            return Ok(());
        }
        libc::setsid();
        // The knock: the host refuses it, and knows that it can open streams from now on.
        let (knock, addr) = vsock(libc::VMADDR_CID_HOST)?;
        libc::connect(knock.as_raw_fd(), &addr as *const _ as *const _, size);
    }
    started();
    loop {
        match check(unsafe { libc::accept4(l.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC) }) {
            Ok(fd) => {
                let conn = unsafe { File::from_raw_fd(fd) };
                // No memory for a thread: the stream is dropped, and the host told so by that.
                let _ = std::thread::Builder::new().spawn(move || serve(conn));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// One stream, from the greeting to its end.
pub fn serve(mut conn: File) {
    let mut hello = Vec::new();
    record(&mut hello, HELLO, &[VERSION]);
    let _ = conn.write_all(&hello).and_then(|()| request(&mut conn));
}

fn request(conn: &mut File) -> io::Result<()> {
    let mut input = Input::default();
    let Some((kind, payload)) = input.next(conn)? else { return Ok(()) };
    let result = match kind {
        START => {
            wait_for_network();
            match Start::parse(&payload) {
                Ok(s) => return run::run(conn, input.records, s),
                Err(e) => Err(invalid(e)),
            }
        }
        READ => files::read(conn, &payload),
        LIST => files::list(conn, &payload),
        REMOVE => files::remove(&payload),
        MKDIR => files::mkdir(&payload),
        WRITE => files::write(conn, &mut input, &payload),
        _ => Err(invalid("an unknown request")),
    };
    let mut out = Vec::new();
    match result {
        Ok(()) => record(&mut out, DONE, b""),
        Err(e) => fail(&mut out, &e),
    }
    conn.write_all(&out)
}

use crate::{files, run};

pub fn invalid(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, why)
}

/// Records, waited for.
#[derive(Default)]
pub struct Input {
    pub records: Records,
}

impl Input {
    /// `None`: the host has left.
    pub fn next(&mut self, conn: &mut File) -> io::Result<Option<(u8, Vec<u8>)>> {
        let mut buf = vec![0; CHUNK];
        loop {
            if let Some(r) = self.records.next().map_err(invalid)? {
                return Ok(Some(r));
            }
            match conn.read(&mut buf) {
                Ok(0) => return Ok(None),
                Ok(n) => self.records.feed(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

pub fn fail(out: &mut Vec<u8>, e: &io::Error) {
    let name = match e.raw_os_error() {
        Some(libc::ENOENT) => "ENOENT",
        Some(libc::EACCES) => "EACCES",
        Some(libc::EPERM) => "EPERM",
        Some(libc::EEXIST) => "EEXIST",
        Some(libc::ENOTDIR) => "ENOTDIR",
        Some(libc::EISDIR) => "EISDIR",
        Some(libc::ENOTEMPTY) => "ENOTEMPTY",
        Some(libc::ENOSPC) => "ENOSPC",
        Some(libc::EROFS) => "EROFS",
        Some(libc::EBUSY) => "EBUSY",
        Some(libc::ELOOP) => "ELOOP",
        Some(libc::ENOEXEC) => "ENOEXEC",
        Some(libc::ENOMEM) => "ENOMEM",
        Some(libc::E2BIG) => "E2BIG",
        Some(libc::ENAMETOOLONG) => "ENAMETOOLONG",
        Some(libc::EINVAL) | None => "EINVAL",
        Some(_) => "EIO",
    };
    // Rust's text ends in " (os error 2)", which says no more than the name.
    let text = e.to_string();
    let text = text.split(" (os error").next().unwrap_or_default();
    record(out, FAIL, format!("{name}\0{text}").as_bytes());
}

fn started() -> Instant {
    static AT: OnceLock<Instant> = OnceLock::new();
    *AT.get_or_init(Instant::now)
}

/// The root's init gets the lease. Commands run at once after boot should find the network there.
fn wait_for_network() {
    static UP: OnceLock<()> = OnceLock::new();
    UP.get_or_init(|| {
        let has = |p: &str| std::path::Path::new(p).exists();
        if !has("/sys/class/net/eth0") || !has("/sbin/subimago-net") {
            return;
        }
        while started().elapsed() < NETWORK_WAIT {
            if std::fs::read_to_string("/run/resolv.conf").is_ok_and(|s| s.contains("nameserver")) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
}
