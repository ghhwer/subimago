//! Requests over a socket pair, on the machine that builds this.

use crate::server::serve;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use subimago_agent::*;

struct Host {
    s: UnixStream,
    r: Records,
}

impl Host {
    fn new() -> Self {
        let (s, theirs) = UnixStream::pair().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        std::thread::spawn(move || serve(File::from(OwnedFd::from(theirs))));
        let mut h = Self { s, r: Records::default() };
        assert_eq!(h.next(), (HELLO, vec![VERSION]));
        h
    }
    fn send(&mut self, kind: u8, payload: &[u8]) {
        let mut b = Vec::new();
        record(&mut b, kind, payload);
        self.s.write_all(&b).unwrap();
    }
    fn next(&mut self) -> (u8, Vec<u8>) {
        let mut buf = [0; 4096];
        loop {
            if let Some(r) = self.r.next().unwrap() {
                return r;
            }
            let n = self.s.read(&mut buf).unwrap();
            assert!(n > 0, "the agent left");
            self.r.feed(&buf[..n]);
        }
    }
    /// Until the last record: that, and what came as output.
    fn rest(&mut self) -> ((u8, Vec<u8>), Vec<u8>, Vec<u8>) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        loop {
            match self.next() {
                (STDOUT, d) => out.extend(d),
                (STDERR, d) => err.extend(d),
                (TAKEN, _) => {}
                last => return (last, out, err),
            }
        }
    }
    fn start(args: &[&str], more: impl FnOnce(&mut Start)) -> Self {
        let mut h = Self::new();
        let mut s = Start { args: args.iter().map(|a| a.as_bytes().to_vec()).collect(), cwd: Some(b"/".to_vec()), ..Default::default() };
        // The test does not run as root.
        s.env.push((b"PATH".to_vec(), b"/usr/bin:/bin".to_vec()));
        more(&mut s);
        h.send(START, &s.encode());
        h
    }
}

fn exit(code: i32, signal: u8) -> (u8, Vec<u8>) {
    let mut p = code.to_be_bytes().to_vec();
    p.push(signal);
    (EXIT, p)
}

fn eventually(what: &str, f: impl Fn() -> bool) {
    let began = Instant::now();
    while !f() {
        assert!(began.elapsed() < Duration::from_secs(10), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn alive(pid: &str) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| !s.contains(") Z"))
}

#[test]
fn a_command_has_input_output_environment_and_a_status() {
    let mut h = Host::start(&["sh", "-c", "cat; echo $A >&2; pwd; exit 3"], |s| {
        s.env.push((b"A".to_vec(), b"b c".to_vec()));
        s.cwd = Some(b"/tmp".to_vec());
    });
    h.send(STDIN, b"in\n");
    h.send(END, b"");
    assert_eq!(h.rest(), (exit(3, 0), b"in\n/tmp\n".to_vec(), b"b c\n".to_vec()));
}

#[test]
fn much_goes_through_both_ways() {
    let mut h = Host::start(&["cat"], |_| {});
    let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    h.send(STDIN, &data);
    h.send(END, b"");
    let (last, out, _) = h.rest();
    assert_eq!((last, out == data), (exit(0, 0), true));
}

#[test]
fn what_cannot_start_is_an_error_with_a_name() {
    let mut h = Host::start(&["no-such-program"], |_| {});
    assert!(matches!(h.next(), (FAIL, m) if m.starts_with(b"ENOENT\0")));
    let mut h = Host::start(&["true"], |s| s.user = Some(b"no-such-user".to_vec()));
    assert!(matches!(h.next(), (FAIL, m) if m == b"EINVAL\0there is no user no-such-user"));
    let mut h = Host::start(&["true"], |s| s.cwd = Some(b"/no/such".to_vec()));
    assert!(matches!(h.next(), (FAIL, m) if m == *b"EINVAL\0/no/such: no such folder"));
}

#[test]
fn a_command_that_does_not_read_still_gets_signals() {
    let mut h = Host::start(&["sleep", "60"], |_| {});
    h.send(STDIN, &vec![0; INPUT_WINDOW]);
    std::thread::sleep(Duration::from_millis(200));
    h.send(SIGNAL, &[15]);
    assert_eq!(h.rest().0, exit(143, 15));
}

#[test]
fn it_is_over_when_the_command_ends_not_when_its_children_do() {
    let began = Instant::now();
    let mut h = Host::start(&["sh", "-c", "sleep 15 & echo $!"], |_| {});
    let (last, out, _) = h.rest();
    assert_eq!(last, exit(0, 0));
    assert!(began.elapsed() < Duration::from_secs(8));
    let pid = String::from_utf8(out).unwrap();
    assert!(alive(pid.trim()), "left alone");
}

#[test]
fn when_the_host_leaves_everything_it_started_ends() {
    // The second child ignores being asked.
    let mut h = Host::start(&["sh", "-c", "sleep 60 & echo $!; (trap '' TERM; sleep 60; sleep 60) & echo $!; wait"], |_| {});
    let mut pids = String::new();
    while pids.lines().count() < 2 {
        pids += &String::from_utf8(h.next().1).unwrap();
    }
    drop(h);
    pids.lines().for_each(|p| eventually("ended", || !alive(p)));
}

#[test]
fn a_terminal_is_one_and_changes_size() {
    let mut h = Host::start(&["sh", "-c", "test -t 0 && test -t 2 && stty size; echo $TERM; read x; stty size; echo got $x"], |s| s.terminal = Some((100, 30)));
    let mut seen = String::new();
    while !seen.contains("xterm-256color") {
        seen += &String::from_utf8(h.next().1).unwrap();
    }
    assert!(seen.starts_with("30 100"), "{seen}");
    h.send(RESIZE, &[0, 120, 0, 40]);
    h.send(STDIN, b"hello\n");
    let (last, out, _) = h.rest();
    let out = String::from_utf8(out).unwrap();
    assert_eq!(last, exit(0, 0));
    assert!(out.contains("40 120") && out.contains("got hello"), "{out}");
}

#[test]
fn files_are_written_whole_or_not_at_all() {
    let dir = std::env::temp_dir().join(format!("subimago-agent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let p = |name: &str| dir.join(name).to_str().unwrap().as_bytes().to_vec();
    let ask = |kind: u8, payload: &[u8]| {
        let mut h = Host::new();
        h.send(kind, payload);
        h
    };
    assert_eq!(ask(MKDIR, &p("a/b")).rest().0, (DONE, vec![]));
    let write = |name: &str, mode: u32| ask(WRITE, &[mode.to_be_bytes().to_vec(), p(name)].concat());
    let mut h = write("a/f", 0o600);
    h.send(STDIN, b"one");
    h.send(STDIN, b"two");
    h.send(END, b"");
    assert_eq!(h.rest().0, (DONE, vec![]));
    assert_eq!(ask(READ, &p("a/f")).rest(), ((DONE, vec![]), b"onetwo".to_vec(), vec![]));

    let mut h = write("a/f", 0);
    h.send(STDIN, b"half");
    h.next();
    drop(h);
    eventually("the unfinished file is gone", || std::fs::read_dir(dir.join("a")).unwrap().count() == 2);
    assert_eq!(std::fs::read(dir.join("a/f")).unwrap(), b"onetwo");

    std::os::unix::fs::symlink("f", dir.join("a/l")).unwrap();
    let mut h = write("a/l", 0);
    h.send(END, b"");
    assert_eq!(h.rest().0, (DONE, vec![]));
    let m = std::fs::metadata(dir.join("a/f")).unwrap();
    assert_eq!((m.len(), std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777), (0, 0o600));

    let mut h = ask(LIST, &p("a"));
    let mut names = Vec::new();
    while let (ENTRY, e) = h.next() {
        names.push((e[0], String::from_utf8(e[21..].to_vec()).unwrap()));
    }
    names.sort();
    assert_eq!(names, [(b'd', "b\0".into()), (b'f', "f\0".into()), (b'l', "l\0f".into())]);
    for (kind, name, error) in [(READ, "a", "EISDIR"), (READ, "x", "ENOENT"), (LIST, "a/f", "ENOTDIR"), (REMOVE, "x", "ENOENT")] {
        let (last, ..) = ask(kind, &p(name)).rest();
        assert!(last.0 == FAIL && last.1.starts_with(error.as_bytes()), "{name}: {last:?}");
    }
    assert_eq!(ask(READ, b"etc/passwd").rest().0.0, FAIL);
    assert_eq!(ask(REMOVE, &p("a")).rest().0, (DONE, vec![]));
    assert!(!dir.join("a").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nonsense_ends_the_stream_only() {
    let mut h = Host::new();
    h.send(99, b"");
    assert_eq!(h.next().0, FAIL);
    let mut h = Host::new();
    h.send(START, b"garbage");
    assert_eq!(h.next().0, FAIL);
}
