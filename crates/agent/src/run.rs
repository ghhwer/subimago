//! Commands and terminals.

use crate::server::{check, fail, invalid};
use std::collections::VecDeque;
use std::ffi::{CStr, OsStr};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use subimago_agent::*;

const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// How long programs have to end by themselves when the host leaves.
const GRACE: Duration = Duration::from_secs(2);
/// What may still be in a pipe or terminal when the command ends: more is from others who hold it.
const LAST_WORDS: usize = 256 * 1024;

struct User {
    name: String,
    uid: u32,
    gid: u32,
    groups: Vec<libc::gid_t>,
    home: String,
    shell: String,
}

fn user(name: Option<&[u8]>) -> io::Result<User> {
    let name = String::from_utf8_lossy(name.unwrap_or(b"root")).into_owned();
    let mut u = User { name: name.clone(), uid: 0, gid: 0, groups: vec![0], home: "/root".into(), shell: "/bin/sh".into() };
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let found = passwd.lines().map(|l| l.split(':').collect::<Vec<_>>()).find(|f| f.len() >= 7 && f[0] == name);
    match found {
        Some(f) => {
            let id = |s: &str| s.parse().map_err(|_| invalid("/etc/passwd is damaged"));
            (u.uid, u.gid) = (id(f[2])?, id(f[3])?);
            u.home = f[5].into();
            if !f[6].is_empty() {
                u.shell = f[6].into();
            }
            u.groups = vec![u.gid];
            for l in std::fs::read_to_string("/etc/group").unwrap_or_default().lines() {
                let f: Vec<_> = l.split(':').collect();
                if f.len() >= 4 && f[3].split(',').any(|m| m == name) {
                    u.groups.extend(f[2].parse::<libc::gid_t>().ok().filter(|g| *g != u.gid));
                }
            }
        }
        None if name == "root" => {}
        None => return Err(invalid(&format!("there is no user {name}"))),
    }
    Ok(u)
}

fn set_size(tty: RawFd, cols: u16, rows: u16) {
    let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    unsafe { libc::ioctl(tty, libc::TIOCSWINSZ as _, &ws) };
}

/// A new terminal: our side and the program's.
fn terminal(cols: u16, rows: u16) -> io::Result<(File, File)> {
    unsafe {
        let ours = File::from_raw_fd(check(libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC))?);
        let fd = ours.as_raw_fd();
        check(libc::grantpt(fd))?;
        check(libc::unlockpt(fd))?;
        let mut name = [0 as libc::c_char; 64];
        if libc::ptsname_r(fd, name.as_mut_ptr(), name.len()) != 0 {
            return Err(io::Error::last_os_error());
        }
        let theirs = File::from_raw_fd(check(libc::open(CStr::from_ptr(name.as_ptr()).as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC))?);
        set_size(fd, cols, rows);
        Ok((ours, theirs))
    }
}

/// A command, and the ends of what connects us to it.
struct Running {
    child: Child,
    stdin: Option<File>,
    outputs: [Option<File>; 2],
    /// Its terminal, which is `outputs[0]`, too.
    tty: Option<File>,
}

fn start(s: Start) -> io::Result<Running> {
    let u = user(s.user.as_deref())?;
    let args = if !s.args.is_empty() {
        s.args
    } else {
        vec![u.shell.clone().into_bytes(), b"-l".to_vec()]
    };
    let mut c = Command::new(OsStr::from_bytes(&args[0]));
    c.args(args[1..].iter().map(|a| OsStr::from_bytes(a)));
    c.env_clear();
    c.envs([("PATH", PATH), ("HOME", &u.home), ("USER", &u.name), ("LOGNAME", &u.name), ("SHELL", &u.shell)]);
    if s.terminal.is_some() {
        c.env("TERM", "xterm-256color");
    }
    c.envs(s.env.iter().map(|(k, v)| (OsStr::from_bytes(k), OsStr::from_bytes(v))));
    match &s.cwd {
        Some(d) => {
            let d = std::path::Path::new(OsStr::from_bytes(d));
            // Or a missing folder would look like a missing program.
            if !std::fs::metadata(d).map_err(|e| io::Error::new(e.kind(), format!("{}: no such folder", d.display())))?.is_dir() {
                return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
            }
            c.current_dir(d)
        }
        None => c.current_dir(if std::path::Path::new(&u.home).is_dir() { &u.home } else { "/" }),
    };
    let tty = match s.terminal {
        Some((cols, rows)) => {
            let (ours, theirs) = terminal(cols, rows)?;
            c.stdin(theirs.try_clone()?).stdout(theirs.try_clone()?).stderr(theirs);
            Some(ours)
        }
        None => {
            c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
            None
        }
    };
    let has_tty = tty.is_some();
    unsafe {
        c.pre_exec(move || {
            // A session of its own, so that all it starts can be found and ended.
            check(libc::setsid())?;
            if has_tty {
                check(libc::ioctl(0, libc::TIOCSCTTY as _, 0))?;
            }
            let fd = libc::open(c"/proc/self/oom_score_adj".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
            if fd >= 0 {
                libc::write(fd, c"0".as_ptr().cast(), 1);
                libc::close(fd);
            }
            if u.uid != 0 {
                if has_tty {
                    check(libc::fchown(0, u.uid, u.gid))?;
                }
                check(libc::setgroups(u.groups.len() as _, u.groups.as_ptr()))?;
                check(libc::setgid(u.gid))?;
                check(libc::setuid(u.uid))?;
            }
            Ok(())
        });
    }
    let mut child = c.spawn()?;
    let file = |fd: OwnedFd| Some(File::from(fd));
    let r = match tty {
        Some(t) => Running { stdin: Some(t.try_clone()?), outputs: [Some(t.try_clone()?), None], tty: Some(t), child },
        None => Running {
            stdin: child.stdin.take().and_then(|f| file(f.into())),
            outputs: [child.stdout.take().and_then(|f| file(f.into())), child.stderr.take().and_then(|f| file(f.into()))],
            tty: None,
            child,
        },
    };
    for f in r.outputs.iter().chain([&r.stdin]).flatten() {
        nonblocking(f)?;
    }
    Ok(r)
}

fn nonblocking(f: &File) -> io::Result<()> {
    unsafe {
        let flags = check(libc::fcntl(f.as_raw_fd(), libc::F_GETFL))?;
        check(libc::fcntl(f.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK))?;
    }
    Ok(())
}

fn blocked(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
}

/// Every process of the session `leader` began.
fn session(leader: u32) -> Vec<libc::pid_t> {
    let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .filter(|pid: &libc::pid_t| {
            let stat = std::fs::read(format!("/proc/{pid}/stat")).unwrap_or_default();
            // "pid (name) state parent group session ...", where the name can be anything.
            let after = stat.iter().rposition(|b| *b == b')').map_or(&[][..], |at| &stat[at + 1..]);
            String::from_utf8_lossy(after).split_ascii_whitespace().nth(3) == Some(leader.to_string().as_str())
        })
        .collect()
}

/// End everything a command started: first asking, then not.
fn end(mut child: Child, ask: libc::c_int) {
    let leader = child.id();
    for pid in session(leader) {
        unsafe {
            libc::kill(pid, ask);
            libc::kill(pid, libc::SIGCONT);
        }
    }
    let until = std::time::Instant::now() + GRACE;
    // Until it is waited for, the leader is a zombie and keeps the session's number from being used again.
    while std::time::Instant::now() < until && session(leader).len() > 1 || !exited(&child, until) {
        std::thread::sleep(Duration::from_millis(20));
    }
    for pid in session(leader) {
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    let _ = child.wait();
}

/// Whether `child` ended (without taking its status), or its time is up.
fn exited(child: &Child, until: std::time::Instant) -> bool {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::waitid(libc::P_PID, child.id(), &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
    r != 0 || unsafe { info.si_pid() } != 0 || std::time::Instant::now() >= until
}

/// Run a command until it ends or the host leaves.
pub fn run(conn: &mut File, mut records: Records, s: Start) -> io::Result<()> {
    let mut out = Vec::new();
    let mut r = match start(s) {
        Ok(r) => r,
        Err(e) => {
            fail(&mut out, &e);
            return conn.write_all(&out);
        }
    };
    let ask = if r.tty.is_some() { libc::SIGHUP } else { libc::SIGTERM };
    match talk(conn, &mut records, &mut r, &mut out) {
        Ok(true) => {
            let status = r.child.wait()?;
            let signal = status.signal().unwrap_or(0);
            let mut end = status.code().unwrap_or(128 + signal).to_be_bytes().to_vec();
            end.push(signal as u8);
            record(&mut out, EXIT, &end);
            // The host may take its time.
            unsafe {
                let flags = libc::fcntl(conn.as_raw_fd(), libc::F_GETFL);
                libc::fcntl(conn.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK);
            }
            conn.write_all(&out)
        }
        left => {
            drop((r.stdin, r.outputs, r.tty));
            end(r.child, ask);
            left.map(|_| ())
        }
    }
}

/// Carry data and signals. True: the command ended; false or an error: the host has left.
fn talk(conn: &mut File, records: &mut Records, r: &mut Running, out: &mut Vec<u8>) -> io::Result<bool> {
    nonblocking(conn)?;
    let pid = r.child.id();
    let ended = unsafe { OwnedFd::from_raw_fd(check(libc::syscall(libc::SYS_pidfd_open, pid as libc::c_long, 0 as libc::c_long) as libc::c_int)?) };
    let mut input: VecDeque<u8> = VecDeque::new();
    let mut input_ends = false;
    let mut buf = vec![0; CHUNK];
    loop {
        while let Some((kind, data)) = records.next().map_err(invalid)? {
            match kind {
                STDIN if r.stdin.is_none() => record(out, TAKEN, &(data.len() as u32).to_be_bytes()),
                STDIN if input.len() + data.len() <= INPUT_WINDOW => input.extend(data),
                END => input_ends = true,
                RESIZE if data.len() == 4 => {
                    if let Some(t) = &r.tty {
                        set_size(t.as_raw_fd(), u16::from_be_bytes([data[0], data[1]]), u16::from_be_bytes([data[2], data[3]]));
                    }
                }
                SIGNAL if data.len() == 1 => {
                    unsafe { libc::kill(-(pid as libc::pid_t), data[0] as libc::c_int) };
                }
                _ => return Err(invalid("unexpected record")),
            }
        }
        if input_ends && input.is_empty() && r.tty.is_none() {
            r.stdin = None;
        }
        let room = out.len() < CHUNK;
        let on = |f: &Option<File>, want: bool| if want { f.as_ref().map_or(-1, |f| f.as_raw_fd()) } else { -1 };
        let entry = |fd: RawFd, events: libc::c_short| libc::pollfd { fd, events, revents: 0 };
        let mut fds = [
            entry(conn.as_raw_fd(), libc::POLLIN | if out.is_empty() { 0 } else { libc::POLLOUT }),
            entry(ended.as_raw_fd(), libc::POLLIN),
            entry(on(&r.stdin, !input.is_empty()), libc::POLLOUT),
            entry(on(&r.outputs[0], room), libc::POLLIN),
            entry(on(&r.outputs[1], room), libc::POLLIN),
        ];
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) } < 0 {
            let e = io::Error::last_os_error();
            if blocked(&e) {
                continue;
            }
            return Err(e);
        }
        if fds[0].revents & !libc::POLLOUT != 0 {
            match conn.read(&mut buf) {
                Ok(0) => return Ok(false),
                Ok(n) => records.feed(&buf[..n]),
                Err(e) if blocked(&e) => {}
                Err(e) => return Err(e),
            }
        }
        if fds[2].revents != 0 {
            let (head, _) = input.as_slices();
            let taken = match r.stdin.as_mut().map(|f| f.write(head)) {
                Some(Ok(n)) => n,
                Some(Err(e)) if blocked(&e) => 0,
                // It does not want any more.
                _ => {
                    r.stdin = None;
                    input.len()
                }
            };
            input.drain(..taken);
            if taken > 0 {
                record(out, TAKEN, &(taken as u32).to_be_bytes());
            }
        }
        for i in 0..2 {
            if fds[3 + i].revents != 0 {
                read_output(&mut r.outputs[i], i, &mut buf, out);
            }
        }
        if fds[0].revents & libc::POLLOUT != 0 && !out.is_empty() {
            match conn.write(out) {
                Ok(n) => drop(out.drain(..n)),
                Err(e) if blocked(&e) => {}
                Err(e) => return Err(e),
            }
        }
        // Its own end counts, also when programs it left behind keep its output open.
        if fds[1].revents != 0 {
            for i in 0..2 {
                let mut left = LAST_WORDS;
                while left > 0 {
                    let n = read_output(&mut r.outputs[i], i, &mut buf, out);
                    if n == 0 {
                        break;
                    }
                    left = left.saturating_sub(n);
                }
            }
            return Ok(true);
        }
    }
}

/// Read once from an output into a record. 0: nothing there now, or never again.
fn read_output(f: &mut Option<File>, which: usize, buf: &mut [u8], out: &mut Vec<u8>) -> usize {
    match f.as_mut().map(|f| f.read(buf)) {
        Some(Ok(n)) if n > 0 => {
            record(out, [STDOUT, STDERR][which], &buf[..n]);
            n
        }
        Some(Err(e)) if blocked(&e) => 0,
        // The end; for a terminal that is an error (EIO), once no program has it open.
        _ => {
            *f = None;
            0
        }
    }
}
