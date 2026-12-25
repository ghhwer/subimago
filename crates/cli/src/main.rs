//! `subimago run --kernel Image --initrd initramfs.cpio.gz` : boot Linux on the terminal.
//! `subimago run --bare prog.bin` : run a bare-metal M-mode program at 0x80000000.
//!
//! Ctrl-A x quits (like QEMU's -nographic).
//!
//! Scripting: `--until TEXT` exits (status 0) once the guest has printed TEXT; `--fast-forward`
//! skips idle time instead of waiting for it in real time; `--stats` prints instructions and wall time.

mod build;
mod layer;
mod net;

use std::io::{Read, Write};
use std::rc::Rc;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use subimago_machine::net::{NetConfig, Policy};
use subimago_machine::vfs::{self, parse_hex, DirStore, Limits, Params, Quota, Vfs};
use subimago_machine::{Machine, MachineConfig, Stop, RAM_BASE};

const USAGE: &str = "usage: subimago run (--kernel IMAGE [--initrd FILE] [--append CMDLINE] | --bare BIN) [--mem MiB]
                     [--until TEXT] [--fast-forward] [--stats] [--no-jit] [--harts N] [--quantum INSTR] [--threads]
                     [--store DIR --base DIGEST [--layer DIGEST]... [--param NAME[=@FILE]]... [--disk MiB] [--commit]]   (guest filesystem over virtio-9p, tag \"root\")
                     [--net] [--net-allow-private] [--net-allow-ports LIST] [--net-allow-udp true|false]              (a network card; without it the guest has none)
       subimago build RECIPE [--images DIR] [--store DIR] [--param NAME[=@FILE]]... [--mem MiB] [--disk MiB] [--no-net] [--no-jit] [--timeout SECONDS]   (a layer from FROM/COPY/RUN/TEMPLATE)
       subimago layer build DIR --store DIR [--exclude PATH]... [--template PATH]...   (print the digest of a new layer)

       --disk is how much the guest can write (256 MiB; 1024 for a build)
       --param NAME takes a value a layer needs from the environment variable NAME, --param NAME=@FILE from a file";

/// `--no-jit`: run the block interpreter only (for comparing, or to rule the JIT out).
pub(crate) static NO_JIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

enum Event {
    Input(Vec<u8>),
    InputClosed,
    Net(Vec<u8>),
}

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

/// `--param NAME` (from the environment) or `NAME=@FILE`. A value cannot be written on the command
/// line itself: it would stay in the shell's history and show in the process list.
fn add_param(params: &mut Params, arg: &str) -> Result<(), String> {
    use std::os::unix::ffi::OsStringExt;
    let (name, value) = match arg.split_once('=') {
        None => (arg, std::env::var_os(arg).ok_or_else(|| format!("--param {arg}: no such environment variable"))?.into_vec()),
        Some((name, v)) => {
            let path = v.strip_prefix('@').ok_or_else(|| format!("--param {name}: give the value as {name}=@FILE, or in the environment"))?;
            let mut data = std::fs::read(path).map_err(|e| format!("--param {name}: {path}: {e}"))?;
            // Editors end a file with a newline that is not part of the value.
            if data.last() == Some(&b'\n') {
                data.pop();
                if data.last() == Some(&b'\r') {
                    data.pop();
                }
            }
            (name, data)
        }
    };
    params.insert(name, value).map_err(|e| format!("--param: {e}"))
}

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("run") => {}
        Some("build") => return recipe_build(args),
        Some("layer") if args.next().as_deref() == Some("build") => return layer_build(args),
        _ => die(USAGE),
    }
    let (mut kernel, mut initrd, mut bare, mut mem) = (None, None, None, 256usize);
    let (mut until, mut fast_forward, mut stats) = (None::<String>, false, false);
    let (mut store, mut base, mut layers, mut commit) = (None::<String>, None::<String>, Vec::<String>::new(), false);
    let mut params = Params::default();
    let (mut networked, mut policy, mut allow_udp) = (false, Policy::default(), true);
    let (mut harts, mut quantum, mut threads) = (None::<usize>, MachineConfig::default().quantum, false);
    let mut quota = Quota::default();
    let mut cmdline = "console=ttyS0 earlycon=sbi panic=-1 rdinit=/init".to_string();
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| die(&format!("{a} needs a value")));
        match a.as_str() {
            "--kernel" => kernel = Some(val()),
            "--initrd" => initrd = Some(val()),
            "--append" => cmdline = val(),
            "--bare" => bare = Some(val()),
            "--mem" => mem = val().parse().unwrap_or_else(|_| die("bad --mem")),
            "--disk" => quota = Quota::with_space(val().parse().unwrap_or_else(|_| die("bad --disk"))),
            "--harts" => harts = Some(val().parse().unwrap_or_else(|_| die("bad --harts"))),
            "--threads" => threads = true,
            "--quantum" => quantum = val().parse().unwrap_or_else(|_| die("bad --quantum")),
            "--until" => until = Some(val()),
            "--fast-forward" => fast_forward = true,
            "--stats" => stats = true,
            "--no-jit" => NO_JIT.store(true, std::sync::atomic::Ordering::Relaxed),
            "--store" => store = Some(val()),
            "--base" => base = Some(val()),
            "--layer" => layers.push(val()),
            "--param" => add_param(&mut params, &val()).unwrap_or_else(|e| die(&e)),
            "--commit" => commit = true,
            "--net" => networked = true,
            "--net-allow-private" => (networked, policy.allow_private) = (true, true),
            "--net-allow-udp" => (networked, allow_udp) = (true, val().parse().unwrap_or_else(|_| die("--net-allow-udp takes true or false"))),
            "--net-allow-ports" => {
                let ports: Result<Vec<u16>, _> = val().split(',').map(|p| p.trim().parse()).collect();
                (networked, policy.allowed_ports) = (true, Some(ports.unwrap_or_else(|_| die("bad --net-allow-ports"))));
            }
            _ => die(USAGE),
        }
    }
    let read = |p: &str| std::fs::read(p).unwrap_or_else(|e| die(&format!("{p}: {e}")));

    let mut m = Machine::new(MachineConfig { ram_mib: mem, sbi: bare.is_none(), fast_forward: fast_forward && !threads, harts: harts.unwrap_or(if threads { std::thread::available_parallelism().map_or(2, |n| n.get().min(4)) } else { 1 }), quantum, threads, ..Default::default() });
    if !NO_JIT.load(std::sync::atomic::Ordering::Relaxed) {
        m.cpu.jit_enable(0); // only does anything where a native JIT exists (x86-64 Linux)
    }
    if let Some(base) = &base {
        let store = Rc::new(DirStore(store.clone().unwrap_or_else(|| die("--base needs --store")).into()));
        let digest = |s: &str| parse_hex(s).unwrap_or_else(|| die(&format!("bad digest {s:?}")));
        let layers: Vec<_> = layers.iter().map(|l| digest(l)).collect();
        let fs = Vfs::mount_with(store, &digest(base), &layers, params, quota, Limits::default()).unwrap_or_else(|e| die(&format!("mount: {e}")));
        m.attach_fs("root", fs);
    } else if commit || store.is_some() || !layers.is_empty() || params.names().next().is_some() {
        die("--store/--layer/--param/--commit need --base");
    }
    if networked {
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        m.attach_net(NetConfig { policy, seed: since.as_nanos() as u64, ..Default::default() });
        // The guest has no clock of its own; certificates need a plausible date.
        cmdline += &format!(" subimago.epoch={}", since.as_secs());
    }
    // --fast-forward runs are meant to be reproducible, so they get no entropy (unless networked).
    if !fast_forward || networked {
        let mut seed = [0u8; 64];
        match std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut seed)) {
            Ok(()) => m.seed_rng(&seed),
            Err(e) => eprintln!("subimago: no entropy for the guest: {e}"),
        }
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

    // stdin and sockets on their own threads so the emulator never blocks on them.
    let (tx, rx) = mpsc::channel::<Event>();
    let net_tx = tx.clone();
    let mut sockets = net::Host::new(allow_udp, move |frames| {
        let _ = net_tx.send(Event::Net(frames));
    });
    std::thread::spawn(move || {
        let mut buf = [0u8; 256];
        let mut stdin = std::io::stdin();
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 || tx.send(Event::Input(buf[..n].to_vec())).is_err() {
                break;
            }
        }
        let _ = tx.send(Event::InputClosed);
    });

    let _raw = RawTerminal::enter();
    let mut out = std::io::stdout();
    let mut escape = false; // saw Ctrl-A
    let mut input_open = true;
    let started = Instant::now();
    let mut seen: Vec<u8> = Vec::new(); // console output so far, only kept for --until
    // False if a commit was asked for and failed.
    let finish = |m: &mut Machine| {
        if commit {
            let done = m.fs_mut().map(|f| f.commit().map_err(|e| f.commit_error(e)));
            match done {
                Some(Ok(Some(d))) => eprintln!("\r\nsubimago: committed layer {}", vfs::hex(&d)),
                Some(Ok(None)) => eprintln!("\r\nsubimago: no changes to commit"),
                Some(Err(e)) => {
                    eprintln!("\r\nsubimago: {e}");
                    return false;
                }
                None => {}
            }
        }
        true
    };
    let report = |m: &Machine| {
        if stats {
            let secs = started.elapsed().as_secs_f64();
            let n = m.retired();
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
                let ok = finish(&mut m);
                report(&m);
                std::process::exit(if ok { 0 } else { 1 });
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
        sockets.run(&m.net_commands());
        // Deliver input. When the guest is idle, wait for it (or the network, or its next timer) instead of spinning.
        let mut events = Vec::new();
        if let Stop::Sleep(ticks) = stop {
            // 10 MHz timebase: 1 tick = 100 ns. Wake early on an event; tell the guest how long it really slept.
            let began = Instant::now();
            events.extend(rx.recv_timeout(Duration::from_nanos(ticks.saturating_mul(100))).ok());
            m.skip_time((began.elapsed().as_nanos() as u64 / 100).min(ticks));
        } else if stop == Stop::Idle && (input_open || m.net_waiting()) {
            events.extend(rx.recv_timeout(Duration::from_millis(250)).ok());
        }
        events.extend(rx.try_iter());
        let mut got = Vec::new();
        for e in events {
            match e {
                Event::Input(b) => got.push(b),
                Event::InputClosed => input_open = false,
                Event::Net(frames) => m.net_deliver(&frames).expect("frames from our own sockets"),
            }
        }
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
        if stop == Stop::Idle && !input_open && !m.net_waiting() {
            break 0; // nothing can ever wake the guest
        }
    };
    drop(_raw);
    let ok = finish(&mut m);
    report(&m);
    std::process::exit(if ok || code != 0 { code } else { 1 });
}

fn layer_build(mut args: impl Iterator<Item = String>) {
    let dir = args.next().unwrap_or_else(|| die(USAGE));
    let (mut store, mut exclude, mut templates) = (None, Vec::new(), Vec::new());
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| die(&format!("{a} needs a value")));
        match a.as_str() {
            "--store" => store = Some(val()),
            "--exclude" => exclude.push(val()),
            "--template" => templates.push(val()),
            _ => die(USAGE),
        }
    }
    let store = DirStore(store.unwrap_or_else(|| die("--store needed")).into());
    match layer::build(&store, std::path::Path::new(&dir), &exclude, &templates) {
        Ok(d) => println!("{d}"),
        Err(e) => die(&format!("{dir}: {e}")),
    }
}

fn recipe_build(mut args: impl Iterator<Item = String>) {
    let mut o = build::Options {
        recipe: args.next().unwrap_or_else(|| die(USAGE)).into(),
        images: "image/cache/linux".into(),
        store: Default::default(),
        params: Params::default(),
        mem: 512,
        disk: 1024,
        network: true,
        step_timeout: Duration::from_secs(1800),
    };
    let mut store = None;
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| die(&format!("{a} needs a value")));
        match a.as_str() {
            "--images" => o.images = val().into(),
            "--store" => store = Some(val().into()),
            "--mem" => o.mem = val().parse().unwrap_or_else(|_| die("bad --mem")),
            "--disk" => o.disk = val().parse().unwrap_or_else(|_| die("bad --disk")),
            "--param" => add_param(&mut o.params, &val()).unwrap_or_else(|e| die(&e)),
            "--no-net" => o.network = false,
            "--no-jit" => NO_JIT.store(true, std::sync::atomic::Ordering::Relaxed),
            "--timeout" => o.step_timeout = Duration::from_secs(val().parse().unwrap_or_else(|_| die("bad --timeout"))),
            _ => die(USAGE),
        }
    }
    o.store = store.unwrap_or_else(|| o.images.join("store"));
    match build::build(&o) {
        Ok(Some(d)) => println!("{d}"),
        Ok(None) => eprintln!("subimago: the recipe changed nothing"),
        Err(e) => die(&e),
    }
}
