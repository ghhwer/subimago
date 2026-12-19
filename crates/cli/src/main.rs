//! `subimago run --kernel Image --initrd initramfs.cpio.gz` : boot Linux on the terminal.
//! `subimago run --bare prog.bin` : run a bare-metal M-mode program at 0x80000000.
//!
//! Ctrl-A x quits (like QEMU's -nographic).
//!
//! Scripting: `--until TEXT` exits (status 0) once the guest has printed TEXT; `--fast-forward`
//! skips idle time instead of waiting for it in real time; `--stats` prints instructions and wall time.

mod layer;

use std::io::{Read, Write};
use std::rc::Rc;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use subimago_machine::vfs::{self, parse_hex, DirStore, Limits, Quota, Vfs};
use subimago_machine::{Machine, MachineConfig, Stop, RAM_BASE};

const USAGE: &str = "usage: subimago run (--kernel IMAGE [--initrd FILE] [--append CMDLINE] | --bare BIN) [--mem MiB]
                     [--until TEXT] [--fast-forward] [--stats]
                     [--store DIR --base DIGEST [--layer DIGEST]... [--commit]]   (guest filesystem over virtio-9p, tag \"root\")
       subimago layer build DIR --store DIR [--exclude PATH]...                     (print the digest of a new layer)";

/// Puts the terminal in raw mode for the session and restores it on drop.
struct RawTerminal(Option<String>);

impl RawTerminal {
    fn enter() -> Self {
        let saved = Command::new("stty").arg("-g").stdin(Stdio::inherit()).output().ok().filter(|o| o.status.success());
        let Some(saved) = saved else { return Self(None) }; // not a tty
        let _ = Command::new("stty").args(["raw", "-echo"]).stdin(Stdio::inherit()).status();
        Self(Some(String::from_utf8_lossy(&saved.stdout).trim().to_string()))
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        if let Some(s) = &self.0 {
            let _ = Command::new("stty").arg(s).stdin(Stdio::inherit()).status();
        }
    }
}

fn die(msg: &str) -> ! {
    eprintln!("subimago: {msg}");
    std::process::exit(2)
}

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("run") => {}
        Some("layer") if args.next().as_deref() == Some("build") => return layer_build(args),
        _ => die(USAGE),
    }
    let (mut kernel, mut initrd, mut bare, mut mem) = (None, None, None, 256usize);
    let (mut until, mut fast_forward, mut stats) = (None::<String>, false, false);
    let (mut store, mut base, mut layers, mut commit) = (None::<String>, None::<String>, Vec::<String>::new(), false);
    let mut cmdline = "console=ttyS0 earlycon=sbi panic=-1 rdinit=/init".to_string();
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| die(&format!("{a} needs a value")));
        match a.as_str() {
            "--kernel" => kernel = Some(val()),
            "--initrd" => initrd = Some(val()),
            "--append" => cmdline = val(),
            "--bare" => bare = Some(val()),
            "--mem" => mem = val().parse().unwrap_or_else(|_| die("bad --mem")),
            "--until" => until = Some(val()),
            "--fast-forward" => fast_forward = true,
            "--stats" => stats = true,
            "--store" => store = Some(val()),
            "--base" => base = Some(val()),
            "--layer" => layers.push(val()),
            "--commit" => commit = true,
            _ => die(USAGE),
        }
    }
    let read = |p: &str| std::fs::read(p).unwrap_or_else(|e| die(&format!("{p}: {e}")));

    let mut m = Machine::new(MachineConfig { ram_mib: mem, sbi: bare.is_none(), fast_forward, ..Default::default() });
    if let Some(base) = &base {
        let store = Rc::new(DirStore(store.clone().unwrap_or_else(|| die("--base needs --store")).into()));
        let digest = |s: &str| parse_hex(s).unwrap_or_else(|| die(&format!("bad digest {s:?}")));
        let layers: Vec<_> = layers.iter().map(|l| digest(l)).collect();
        let fs = Vfs::mount(store, &digest(base), &layers, Quota::default(), Limits::default()).unwrap_or_else(|e| die(&format!("mount: {e}")));
        m.attach_fs("root", fs);
    } else if commit || store.is_some() || !layers.is_empty() {
        die("--store/--layer/--commit need --base");
    }
    match (&kernel, &bare) {
        (Some(k), None) => {
            let initrd = initrd.as_deref().map(read);
            m.boot_linux(&read(k), initrd.as_deref(), &cmdline).unwrap_or_else(|e| die(&e));
        }
        (None, Some(b)) => {
            m.load(RAM_BASE, &read(b));
            m.set_entry(RAM_BASE);
        }
        _ => die(USAGE),
    }

    // stdin on its own thread so the emulator never blocks on the terminal.
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 256];
        let mut stdin = std::io::stdin();
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let _raw = RawTerminal::enter();
    let mut out = std::io::stdout();
    let mut escape = false; // saw Ctrl-A
    let mut input_open = true;
    let started = Instant::now();
    let mut seen: Vec<u8> = Vec::new(); // console output so far, only kept for --until
    let finish = |m: &mut Machine| {
        if commit {
            match m.fs_mut().map(|f| f.commit()) {
                Some(Ok(Some(d))) => eprintln!("\r\nsubimago: committed layer {}", vfs::hex(&d)),
                Some(Ok(None)) => eprintln!("\r\nsubimago: no changes to commit"),
                Some(Err(e)) => eprintln!("\r\nsubimago: commit failed (errno {e})"),
                None => {}
            }
        }
    };
    let report = |m: &Machine| {
        if stats {
            let secs = started.elapsed().as_secs_f64();
            let n = m.cpu.csr.instret;
            eprintln!("\r\nsubimago: {:.1}M instructions in {:.2}s wall ({:.1} MIPS), guest time {:.2}s", n as f64 / 1e6, secs, n as f64 / secs / 1e6, m.now() as f64 / 10e6);
        }
    };
    let code = loop {
        let stop = m.run(2_000_000);
        let chunk = m.take_output();
        out.write_all(&chunk).and_then(|_| out.flush()).ok();
        if let Some(needle) = &until {
            seen.extend(&chunk);
            if seen.windows(needle.len().max(1)).any(|w| w == needle.as_bytes()) {
                drop(_raw);
                finish(&mut m);
                report(&m);
                std::process::exit(0);
            }
        }
        match stop {
            Stop::Exit(c) => break c,
            Stop::Reboot => {
                eprintln!("\r\nsubimago: guest requested reboot");
                break 0;
            }
            Stop::Fetch => die("guest filesystem needs chunks the store does not have"),
            Stop::Budget | Stop::Idle | Stop::Sleep(_) => {}
        }
        // Deliver input. When the guest is idle, wait for it (or its next timer) instead of spinning.
        let mut got = Vec::new();
        if let Stop::Sleep(ticks) = stop {
            // 10 MHz timebase: 1 tick = 100 ns. Wake early on input; tell the guest how long it really slept.
            let began = Instant::now();
            match rx.recv_timeout(Duration::from_nanos(ticks.saturating_mul(100))) {
                Ok(b) => got.push(b),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    input_open = false;
                    std::thread::sleep(Duration::from_nanos(ticks.saturating_mul(100)).saturating_sub(began.elapsed()));
                }
                Err(_) => {}
            }
            m.skip_time((began.elapsed().as_nanos() as u64 / 100).min(ticks));
        } else if stop == Stop::Idle && input_open {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(b) => got.push(b),
                Err(mpsc::RecvTimeoutError::Disconnected) => input_open = false,
                Err(_) => {}
            }
        }
        got.extend(rx.try_iter());
        for b in got.into_iter().flatten() {
            if escape {
                escape = false;
                if b == b'x' {
                    eprintln!("\r\nsubimago: quit");
                    return;
                }
            } else if b == 0x01 {
                escape = true;
                continue;
            }
            m.push_input(&[b]);
        }
        if stop == Stop::Idle && !input_open {
            break 0; // nothing can ever wake the guest
        }
    };
    drop(_raw);
    finish(&mut m);
    report(&m);
    std::process::exit(code);
}

fn layer_build(mut args: impl Iterator<Item = String>) {
    let dir = args.next().unwrap_or_else(|| die(USAGE));
    let (mut store, mut exclude) = (None, Vec::new());
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| die(&format!("{a} needs a value")));
        match a.as_str() {
            "--store" => store = Some(val()),
            "--exclude" => exclude.push(val()),
            _ => die(USAGE),
        }
    }
    let store = DirStore(store.unwrap_or_else(|| die("--store needed")).into());
    match layer::build(&store, std::path::Path::new(&dir), &exclude) {
        Ok(d) => println!("{d}"),
        Err(e) => die(&format!("{dir}: {e}")),
    }
}
