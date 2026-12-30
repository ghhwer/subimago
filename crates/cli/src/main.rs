//! `subimago run LAYER` : boot Linux on the terminal, with a layer from the store as its filesystem.
//! `subimago run --kernel Image --initrd initramfs.cpio.gz` : the same, from files.
//! `subimago run --bare prog.bin` : run a bare-metal program at 0x40000000.
//!
//! Ctrl-A x quits (like QEMU's -nographic).
//!
//! Scripting: `--until TEXT` exits (status 0) once the guest has printed TEXT; `--fast-forward`
//! skips idle time instead of waiting for it in real time; `--stats` prints instructions and wall time.

mod build;
mod cache;
mod config;
mod images;
mod init;
mod layer;
mod lock;
mod net;
mod push;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};
use subimago_store::{self as store, Layers};
use subimago_machine::net::{NetConfig, Policy};
use subimago_machine::vfs::{self, parse_hex, DirStore, Limits, Params, Quota, Vfs};
use subimago_machine::{Machine, MachineConfig, Stop, RAM_BASE};

const USAGE: &str = "Subimago works on this computer: it builds, keeps and runs layers in a project's folder. No server has to run. Only this
reaches out: getting a kernel or a base when a project first uses it; push, which sends a release to a server; and a guest with a network,
during a build (unless --no-net) or with run --net.

usage:
  subimago init [DIR] [options]             start a project here or in DIR: the first thing to do, as the other commands work
                                            in a project
  subimago sync [options]                   get the kernel and the bases that the project uses, as after a clone. The other
                                            commands get what they need too, and subimago.lock says which that was
  subimago run LAYER [options]              boot a layer by its name or digest (Ctrl-A x quits)
  subimago build RECIPE [options]           make a layer from a recipe, and print its digest
  subimago build [NAME...] [options]        make the project's layers, or some and what they start from
  subimago layer COMMAND                    list, show, name and remove the project's layers: `subimago layer help`
  subimago push [NAME...] [--dev]           make the project's releases, or some, and send them to the remote: a layer, what it
                                            was made on and the kernel, under the names and versions in subimago.toml.
                                            Apps run releases, never layers
  subimago remote set ADDRESS [--user]      the server that push sends to, a subimago-server: of the project, or of all
  subimago config show                      the settings, and where each is set
  subimago config set KEY VALUE [--user]    in the project's subimago.toml, or for all projects
  subimago --version

A LAYER is a name, a digest, or the first four or more characters of one. alpine and hello are bases, which are downloaded; alpine:3.25.1
is the one of that version.

run, build, layer and push:
  --state DIR                               the folder with the kernel and the layers; default .subimago in the project,
                                            which git ignores and which can be deleted: it has your layers until you build again

init:
  --name NAME                               the project's name, such as acme/python; default: the directory's
  --state DIR                               where the kernel and the layers go, if not in .subimago
sync:
  --upgrade                                 go to the kernel and the bases that this version of Subimago was released with, unless
                                            the project names a version
  --from DIR|ADDRESS                        where downloads are, if not at GitHub. The environment variable SUBIMAGO_DOWNLOADS
                                            says it for all commands
  --force                                   replace a kernel and bases that you built, or repair them

run:
  --mem MiB, --disk MiB                     memory, and how much the guest can write (256 each)
  --cores N [--processes] [--quantum INSTR] cores that take turns, or run at the same time as processes (Linux)
  --net                                     a network card; without it the guest has none
  --net-allow-private, --net-allow-ports LIST, --net-allow-udp true|false
  --param NAME[=@FILE]                      a value the layer needs, from the environment variable NAME or a file
  --commit                                  save what changed as a new layer
  --until TEXT, --fast-forward, --stats     for scripts
  --kernel FILE [--initrd FILE] [--append CMDLINE] [--base DIGEST [--layer DIGEST]...]
                                            choose every part, instead of LAYER
  --bare BIN                                run a program without an operating system

build:
  --name NAME                               name the new layer
  --force                                   do everything again; otherwise only what has changed, and what follows it
  --mem MiB, --disk MiB, --cores N, --timeout SECONDS
                                            the machine that builds; they win over the recipe's BUILD line
  --param NAME[=@FILE], --no-net

push:
  --dev                                     as NAME@dev, which the next push --dev replaces: to try unfinished work in an app
  --remote ADDRESS                          another server, this time
  The token that the server gave is taken from the environment variable SUBIMAGO_PUSH_TOKEN.

A project is described in subimago.toml:
  [project]
  name = \"acme/python\"
  version = \"0.1.0\"
  [layers]
  python = \"recipes/python.recipe\"
  tools = \"recipes/tools.recipe\"            which may say FROM python
  [release]
  layer = \"tools\"                         what push releases, with all it was made on
  data = [\"/home\"]                        what belongs to who uses it, now and in later versions
  [releases.\"acme/python\"]                another release, with a name of its own; any number of them
  layer = \"python\"
  version = \"1.2.0\"                       if it is not the project's";

const LAYER_USAGE: &str = "The project's layers, on this computer. These commands read and change a folder here and nothing else: no server is asked or told.
Layers stay in the project. What others get is a release, which `subimago push` makes of one.

usage:
  subimago layer list                       what is here
  subimago layer show LAYER [--verify]      one layer; --verify reads all its data
  subimago layer name LAYER NAME            give it a name to call it by
  subimago layer unname NAME                forget a name; the layer stays
  subimago layer remove LAYER...            delete layers from this computer, with the data nothing else uses
  subimago layer prune [--dry-run]          delete what unfinished builds left (not while one is under way)
  subimago layer prune --builds             delete the steps that builds saved to go on from
  subimago layer build DIR [--exclude PATH]... [--template PATH]...
                                            make a layer from a directory

A LAYER is a name, a digest, or the first four or more characters of one. alpine and hello are bases, which are downloaded; alpine:3.25.1
is the one of that version.
They are in the folder `store` of the project's state (`subimago config show`), or of --state DIR. Names are kept there too.";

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
        Some("layer") => return layer_command(args),
        Some("push") => return push_command(args),
        Some("remote") => return remote_command(args),
        Some("config") => return config_command(args),
        Some("init") => return init_command(args),
        Some("sync") => return sync_command(args),
        Some("version" | "--version" | "-V") => return println!("subimago {}", env!("CARGO_PKG_VERSION")),
        Some("help" | "--help" | "-h") => return println!("{USAGE}"),
        _ => die(USAGE),
    }
    let (mut kernel, mut initrd, mut bare, mut mem) = (None, None, None, 256usize);
    let (mut until, mut fast_forward, mut stats) = (None::<String>, false, false);
    let (mut what, mut state) = (None::<String>, State::default());
    let (mut base, mut layers, mut commit) = (None::<String>, Vec::<String>::new(), false);
    let mut params = Params::default();
    let (mut networked, mut policy, mut allow_udp) = (false, Policy::default(), true);
    let (mut cores, mut quantum, mut processes) = (None::<usize>, MachineConfig::default().quantum, false);
    let mut quota = Quota::default();
    let mut cmdline = "console=ttyS0 panic=-1 rdinit=/init".to_string();
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| die(&format!("{a} needs a value")));
        match a.as_str() {
            "--kernel" => kernel = Some(val()),
            "--initrd" => initrd = Some(val()),
            "--append" => cmdline = val(),
            "--bare" => bare = Some(val()),
            "--mem" => mem = val().parse().unwrap_or_else(|_| die("bad --mem")),
            "--disk" => quota = Quota::with_space(val().parse().unwrap_or_else(|_| die("bad --disk"))),
            "--cores" => cores = Some(val().parse().unwrap_or_else(|_| die("bad --cores"))),
            "--processes" if cfg!(target_os = "linux") => processes = true,
            "--processes" => die("--processes needs Linux"),
            "--quantum" => quantum = val().parse().unwrap_or_else(|_| die("bad --quantum")),
            "--until" => until = Some(val()),
            "--fast-forward" => fast_forward = true,
            "--stats" => stats = true,
            "--state" => state.0 = Some(val().into()),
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
            _ if !a.starts_with('-') && what.is_none() => what = Some(a),
            _ => unknown(&a),
        }
    }
    let digest = |s: &str| parse_hex(s).unwrap_or_else(|| die(&format!("bad digest {s:?}")));
    let mut stack: Vec<_> = base.iter().chain(&layers).map(|d| digest(d)).collect();
    if let Some(what) = &what {
        if base.is_some() || !layers.is_empty() || bare.is_some() {
            die("give a LAYER, or choose the parts with --base, --layer and --bare");
        }
        state.images(|images| images.base(what).map(|_| ()));
        let l = state.layers();
        stack = l.find(what).and_then(|layer| l.stack(layer)).unwrap_or_else(|e| die(&e));
        let file = |name| state.dir().join(name).display().to_string();
        if kernel.is_none() {
            state.images(|images| images.kernel().map(|_| ()));
        }
        initrd = initrd.or_else(|| kernel.is_none().then(|| file("initramfs-9p.cpio.gz")));
        kernel = kernel.or_else(|| Some(file("Image")));
    } else if base.is_none() && (commit || !layers.is_empty() || state.0.is_some() || params.names().next().is_some()) {
        die("--state, --layer, --param and --commit need a LAYER or --base");
    }
    let read = |p: &str| std::fs::read(p).unwrap_or_else(|e| die(&format!("{p}: {e}")));

    let mut m = Machine::new(MachineConfig { ram_mib: mem, firmware: bare.is_none(), fast_forward: fast_forward && !processes, cores: cores.unwrap_or(if processes { std::thread::available_parallelism().map_or(2, |n| n.get().min(4)) } else { 1 }), quantum, processes, ..Default::default() });
    if let [base, layers @ ..] = &stack[..] {
        let store = Rc::new(DirStore(state.store()));
        let fs = Vfs::mount_with(store, base, layers, params, quota, Limits::default()).unwrap_or_else(|e| die(&format!("mount: {e}")));
        m.attach_fs("root", fs);
    }
    // The guest has no calendar of its own; certificates need a plausible date.
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    if networked {
        m.attach_net(NetConfig { policy, seed: since.as_nanos() as u64, ..Default::default() });
    }
    if networked || !fast_forward {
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

    m.start_cores(); // before there are threads: they are forks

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
            // 10 MHz timebase: 1 tick = 100 ns. Wake early on an event; tell the guest how long it slept, if its time is counted.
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

/// `--state`, if given: the folder with the kernel, and with the layers and their names in `store`.
#[derive(Default)]
struct State(Option<PathBuf>);

impl State {
    fn dir(&self) -> PathBuf {
        let config = if self.0.is_none() { Some(load_config()) } else { None };
        let dir = self.0.clone().or_else(|| config.as_ref()?.state()).unwrap_or_else(|| die(config::NO_PROJECT));
        if dir.to_string_lossy().contains("://") {
            die(&format!("{}: the kernel and the layers are in a folder on this computer, not an address", dir.display()));
        }
        dir
    }
    /// Pull what is needed, if it is not there. In a folder given with --state there is what somebody put there: nothing is added.
    fn images(&self, get: impl FnOnce(&images::Images) -> Result<(), String>) {
        if self.0.is_none() {
            get(&images::Images::new(&self.dir(), &load_config(), None)).unwrap_or_else(|e| die(&e));
        }
    }
    fn store(&self) -> PathBuf {
        self.dir().join("store")
    }
    fn layers(&self) -> Layers {
        if self.0.is_none() {
            images::prepare(&self.dir()).unwrap_or_else(|e| die(&e)); // a clone has none yet
        }
        Layers::open(self.store()).unwrap_or_else(|e| die(&e))
    }
}

fn load_config() -> config::Config {
    config::Config::load().unwrap_or_else(|e| die(&e))
}

fn unknown(arg: &str) -> ! {
    die(&format!("unexpected {arg:?}: see `subimago help`"))
}

fn size(bytes: u64) -> String {
    match bytes {
        0..=999 => format!("{bytes} B"),
        1_000..=999_999 => format!("{:.0} kB", bytes as f64 / 1e3),
        1_000_000..=999_999_999 => format!("{:.0} MB", bytes as f64 / 1e6),
        _ => format!("{:.1} GB", bytes as f64 / 1e9),
    }
}

fn ago(t: SystemTime) -> String {
    let minutes = SystemTime::now().duration_since(t).unwrap_or_default().as_secs() / 60;
    let (n, unit) = match minutes {
        0 => return "just now".into(),
        1..=59 => (minutes, "minute"),
        60..=1439 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

fn layer_command(mut args: impl Iterator<Item = String>) {
    let command = args.next().unwrap_or("help".into());
    match command.as_str() {
        "help" | "-h" | "--help" => return println!("{LAYER_USAGE}"),
        "push" | "pull" | "publish" => die("layers stay in the project: `subimago push` releases one, with all it was made on"),
        _ => {}
    }
    let (mut state, mut given, mut flags) = (State::default(), Vec::new(), Vec::new());
    let (mut exclude, mut templates) = (Vec::new(), Vec::new());
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| die(&format!("{a} needs a value")));
        match (command.as_str(), a.as_str()) {
            (_, "--state") => state.0 = Some(val().into()),
            ("build", "--exclude") => exclude.push(val()),
            ("build", "--template") => templates.push(val()),
            ("show", "--verify") | ("prune", "--dry-run" | "--builds") => flags.push(a),
            _ if a.starts_with('-') => unknown(&a),
            _ => given.push(a),
        }
    }
    match (command.as_str(), &given[..]) {
        ("build", [dir]) => {
            let store = DirStore(state.store());
            match layer::build(&store, Path::new(dir), &exclude, &templates) {
                Ok(d) => println!("{d}"),
                Err(e) => die(&format!("{dir}: {e}")),
            }
        }
        ("list", []) => {
            let l = state.layers();
            let dir = state.store();
            eprintln!("On this computer, in {}:", dir.canonicalize().unwrap_or(dir).display()); // not part of the table
            list(&l);
        }
        ("show", [what]) => show(&state.layers(), what, !flags.is_empty()),
        ("name", [what, name]) => {
            let mut l = state.layers();
            let d = l.find(what).unwrap_or_else(|e| die(&e)).digest;
            l.set_name(name, &d).unwrap_or_else(|e| die(&e));
        }
        ("unname", [name]) => state.layers().remove_name(name).unwrap_or_else(|e| die(&e)),
        ("remove", [_, ..]) => {
            let mut l = state.layers();
            // All are looked up first: a mistake in one leaves everything as it is.
            let found: Vec<_> = given.iter().map(|what| (what, l.find(what).unwrap_or_else(|e| die(&e)).digest)).collect();
            for (what, d) in found {
                match l.remove(&d) {
                    Ok(Some(f)) => println!("removed {what} from this computer: {} freed", size(f.bytes)),
                    Ok(None) => println!("removed {what} from this computer; its data was kept, because the store has a damaged layer or lacks a base"),
                    Err(e) => die(&e),
                }
            }
        }
        ("prune", []) if flags.iter().any(|f| f == "--builds") => {
            if flags.len() > 1 {
                die("--builds and --dry-run do not go together");
            }
            println!("removed the saved steps, {}", size(cache::clear(&state.store()).unwrap_or_else(|e| die(&e))));
        }
        ("prune", []) => {
            let dry = !flags.is_empty();
            let f = state.layers().prune(!dry).unwrap_or_else(|e| die(&e));
            let kept = if f.recent > 0 { format!("; {} kept, being less than ten minutes old", f.recent) } else { String::new() };
            println!("{}{} unused files, {}{kept}", if dry { "" } else { "removed " }, f.blobs, size(f.bytes));
        }
        _ => die(LAYER_USAGE),
    }
}

fn list(l: &Layers) {
    let mut all: Vec<_> = l.all.values().collect();
    all.sort_by_key(|x| (!l.is_base(&x.digest), std::cmp::Reverse(x.saved)));
    let mut rows = vec![["DIGEST", "NAME", "SIZE", "SAVED", "MADE ON", "NEEDS"].map(String::from)];
    for x in all {
        let on = match (&x.manifest, &x.chain) {
            (None, _) => "damaged".into(),
            (_, Some(chain)) => l.call(chain.last().expect("has a base")),
            (Some(m), None) if m.built_on.is_some() => "missing layers".into(),
            _ => "-".into(),
        };
        let needs = x.manifest.as_ref().map_or(String::new(), |m| m.params.join(", "));
        rows.push([vfs::hex(&x.digest)[..12].into(), l.names_of(&x.digest).join(", "), size(x.bytes()), ago(x.saved), on, needs]);
    }
    let widths: Vec<usize> = (0..6).map(|i| rows.iter().map(|r| r[i].len()).max().unwrap_or(0)).collect();
    for r in &rows {
        let line: String = r.iter().zip(&widths).map(|(cell, w)| format!("{cell:<w$}  ")).collect();
        println!("{}", line.trim_end());
    }
}

fn show(l: &Layers, what: &str, verify: bool) {
    let x = l.find(what).unwrap_or_else(|e| die(&e));
    println!("digest    {}", vfs::hex(&x.digest));
    if !l.names_of(&x.digest).is_empty() {
        println!("name      {}", l.names_of(&x.digest).join(", "));
    }
    println!("saved     {}", ago(x.saved));
    let Some(m) = &x.manifest else { die("the layer is damaged") };
    match &x.chain {
        Some(chain) => println!("made on   {}", chain.iter().map(|d| l.call(d)).collect::<Vec<_>>().join(", ")),
        None if m.built_on.is_some() => println!("made on   layers that are not in the store"),
        None => {}
    }
    println!("size      {}, {} of it in no other layer", size(x.bytes()), size(l.own_bytes(x)));
    println!("entries   {}", m.entries.len());
    if !m.params.is_empty() {
        println!("needs     {}", m.params.join(", "));
    }
    let (missing, damaged) = l.check(x, verify);
    if missing + damaged > 0 {
        die(&format!("of its data, {missing} pieces are missing and {damaged} damaged"));
    }
    println!("data      {}", if verify { "complete and verified" } else { "complete" });
}

fn init_command(mut args: impl Iterator<Item = String>) {
    let mut o = init::Options::default();
    let mut dir = None;
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| die(&format!("{a} needs a value")));
        match a.as_str() {
            "--state" => o.state = Some(val()),
            "--name" => o.name = Some(val()),
            _ if !a.starts_with('-') && dir.is_none() => dir = Some(a),
            _ => unknown(&a),
        }
    }
    println!("{}", init::init(Path::new(dir.as_deref().unwrap_or(".")), &o).unwrap_or_else(|e| die(&e)));
}

fn sync_command(mut args: impl Iterator<Item = String>) {
    let (mut from, mut force, mut upgrade) = (None, false, false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--from" => from = Some(args.next().unwrap_or_else(|| die("--from needs a value"))),
            "--force" => force = true,
            "--upgrade" => upgrade = true,
            _ => unknown(&a),
        }
    }
    println!("{}", init::sync(from.as_deref(), force, upgrade).unwrap_or_else(|e| die(&e)));
}

fn push_command(mut args: impl Iterator<Item = String>) {
    let (mut state, mut dev, mut remote, mut wanted) = (State::default(), false, None, Vec::new());
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| die(&format!("{a} needs a value")));
        match a.as_str() {
            "--state" => state.0 = Some(val().into()),
            "--remote" => remote = Some(val()),
            "--dev" => dev = true,
            _ if !a.starts_with('-') => wanted.push(a),
            _ => unknown(&a),
        }
    }
    let config = load_config();
    if config.project().is_none() {
        die(config::NO_PROJECT);
    }
    state.images(|images| {
        config.releases().into_iter().filter_map(|r| r.layer).try_for_each(|l| images.base(&l).map(|_| ()))?;
        images.kernel().map(|_| ())
    });
    push::push(&config, &state.layers(), &state.dir(), &wanted, dev, remote.as_deref()).unwrap_or_else(|e| die(&e));
}

fn remote_command(args: impl Iterator<Item = String>) {
    let args: Vec<_> = args.collect();
    if args.first().is_none_or(|a| a != "set") {
        die(USAGE);
    }
    // Only that server is told anything, and only by push.
    config_command(["set".to_string(), "remote".into()].into_iter().chain(args.into_iter().skip(1)));
}

fn config_command(args: impl Iterator<Item = String>) {
    let mut args: Vec<_> = args.collect();
    let user = args.iter().position(|a| a == "--user").map(|i| args.remove(i)).is_some();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["show"] if !user => print!("{}", load_config().show()),
        ["set", key, value] => match config::set(key, value, user) {
            Ok(file) => println!("{key} set in {}", file.display()),
            Err(e) => die(&e),
        },
        _ => die(USAGE),
    }
}

/// What it takes to build a recipe: the bases it names, and a kernel if it has commands to run.
fn get_images(state: &State, recipe: &build::Recipe) {
    state.images(|images| {
        build::base_names(recipe).try_for_each(|b| images.base(&b).map(|_| ()))?;
        if build::boots(recipe) { images.kernel().map(|_| ()) } else { Ok(()) }
    });
}

fn recipe_build(mut args: impl Iterator<Item = String>) {
    let (mut wanted, mut state, mut name) = (Vec::<String>::new(), State::default(), None);
    let (mut params, mut settings, mut network, mut force) = (Params::default(), build::Settings::default(), true, false);
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| die(&format!("{a} needs a value")));
        match a.as_str() {
            "--state" => state.0 = Some(val().into()),
            "--name" => name = Some(val()),
            "--mem" | "--disk" | "--cores" | "--timeout" => {
                let name = if a == "--mem" { "memory" } else { &a[2..] };
                settings.set(name, &val()).unwrap_or_else(|e| die(&format!("{a}: {e}")));
            }
            "--param" => add_param(&mut params, &val()).unwrap_or_else(|e| die(&e)),
            "--no-net" => network = false,
            "--force" => force = true,
            _ if !a.starts_with('-') => wanted.push(a),
            _ => unknown(&a),
        }
    }
    if let Some(name) = &name {
        store::check_name(name).unwrap_or_else(|e| die(&e));
    }
    let config = load_config();
    let mut o = build::Options { recipe: PathBuf::new(), kernels: state.dir(), store: state.store(), params, settings, fallback: config.build(), network, force };
    let project = config.layers();
    let named = wanted.iter().filter(|w| project.iter().any(|(n, _)| n == *w)).count();

    // One recipe, by its file.
    if named == 0 && !wanted.is_empty() {
        let [recipe] = &wanted[..] else { die("give one recipe, or names from [layers] in the configuration") };
        o.recipe = recipe.into();
        if !o.recipe.exists() && !recipe.contains(['/', '.']) {
            die(&format!("{recipe} is neither a file nor in [layers] of the configuration"));
        }
        get_images(&state, &build::read_recipe(&o.recipe).unwrap_or_else(|e| die(&e)));
        let built = build::build(&o).unwrap_or_else(|e| die(&e));
        match built.digest {
            Some(d) => {
                if built.unchanged {
                    eprintln!("subimago: nothing has changed since it was built (--force builds it again)");
                }
                println!("{}", vfs::hex(&d));
                if let Some(name) = name {
                    state.layers().set_name(&name, &d).unwrap_or_else(|e| die(&e));
                }
            }
            None => eprintln!("subimago: the recipe changed nothing"),
        }
        return;
    }

    // The project's layers.
    if name.is_some() {
        die("--name goes with a recipe; the project's layers have their names in the configuration");
    }
    if named < wanted.len() {
        die("give one recipe, or names from [layers] in the configuration, not both");
    }
    if project.is_empty() {
        die("give a recipe, or list the project's under [layers] in subimago.toml: see `subimago help`");
    }
    let all: Vec<_> = project.iter().map(|(n, path)| (n.clone(), build::read_recipe(path).unwrap_or_else(|e| die(&e)))).collect();
    let order = build::order(&all, &wanted).unwrap_or_else(|e| die(&e));
    let given = std::mem::take(&mut o.params);
    let mut used = std::collections::HashSet::new();
    for i in order {
        let (name, recipe) = &all[i];
        o.recipe = project[i].1.clone();
        o.force = force && (wanted.is_empty() || wanted.contains(name));
        get_images(&state, recipe);
        // Each gets the values that what it starts from needs.
        let needs = build::needs(&state.layers(), recipe).unwrap_or_else(|e| die(&format!("{name}: FROM: {e}")));
        o.params = given.only(&needs);
        used.extend(needs);
        eprintln!("subimago: {name}");
        let built = build::build(&o).unwrap_or_else(|e| die(&format!("{name}: {e}")));
        let Some(d) = built.digest else { die(&format!("{name}: the recipe changes nothing, so there is no layer to name")) };
        state.layers().set_name(name, &d).unwrap_or_else(|e| die(&e));
        println!("{}  {name}{}", vfs::hex(&d), if built.unchanged { "  (unchanged)" } else { "" });
    }
    for p in given.names().filter(|p| !used.contains(*p)) {
        eprintln!("subimago: --param {p} was not needed");
    }
}
