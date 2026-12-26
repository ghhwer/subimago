//! `subimago build RECIPE`: boot a base layer, carry out the recipe in the guest and commit
//! what changed as one new layer. The recipe is a small subset of a Dockerfile:
//!
//! ```text
//! FROM alpine [LAYER-DIGEST]...   # a base ("alpine", "hello" or a digest), plus layers on top
//! BUILD memory=1024 cores=4       # the machine that builds: memory, disk (MiB), cores, timeout (seconds)
//! COPY src /dest                  # from the recipe's directory; only before the first RUN
//! RUN apk add --no-cache python3  # sh, stops at the first failing command; `\` continues a line
//! TEMPLATE app.conf /etc/app.conf # a file with {{subimago:NAME}} in it; only at the end
//! ```
//!
//! Whoever boots the layer supplies the value of NAME. A template is added after the commands, which do not
//! see it, so building needs no value.

use super::net;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};
use subimago_agent as agent;
use subimago_machine::net::proto::{self, Frame};
use subimago_machine::net::NetConfig;
use subimago_machine::vfs::{self, parse_hex, template::MAX_TEMPLATE, DirStore, Limits, Quota, TemplateFile, Vfs};
use subimago_machine::{Machine, MachineConfig, Stop};

/// Linux's limit for one argument, less what is put around a command.
const MAX_COMMAND: usize = 128 * 1024 - 100;
/// An image with an agent has it running before its shell shows a prompt.
const AGENT_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq)]
pub enum Step {
    Copy(String, String),
    Run(String),
    Template(String, String),
}

/// The machine a layer is built in. What is not set is up to the next in line: options, recipe, configuration, defaults.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Settings {
    /// MiB.
    pub memory: Option<u64>,
    /// MiB the guest can write.
    pub disk: Option<u64>,
    pub cores: Option<u64>,
    /// Seconds one step may take.
    pub timeout: Option<u64>,
}

impl Settings {
    pub fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
        let (field, range) = match name {
            "memory" => (&mut self.memory, 64..=65536),
            "disk" => (&mut self.disk, 1..=65536),
            "cores" => (&mut self.cores, 1..=16),
            "timeout" => (&mut self.timeout, 1..=604_800),
            _ => return Err(format!("unknown setting {name:?}: there are memory, disk, cores and timeout")),
        };
        let n = value.parse().ok().filter(|n| range.contains(n));
        *field = Some(n.ok_or_else(|| format!("{name} is a number from {} to {}, not {value:?}", range.start(), range.end()))?);
        Ok(())
    }

    fn or(self, other: Self) -> Self {
        Self { memory: self.memory.or(other.memory), disk: self.disk.or(other.disk), cores: self.cores.or(other.cores), timeout: self.timeout.or(other.timeout) }
    }
}

#[derive(Debug, PartialEq)]
pub struct Recipe {
    pub base: String,
    pub layers: Vec<String>,
    pub settings: Settings,
    pub steps: Vec<Step>,
}

pub fn parse(text: &str) -> Result<Recipe, String> {
    let mut lines = Vec::new();
    let mut pending = String::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.starts_with('#') || (line.is_empty() && pending.is_empty()) {
            continue;
        }
        match line.strip_suffix('\\') {
            Some(head) => pending.push_str(head),
            None => {
                pending.push_str(line);
                lines.push((i + 1, std::mem::take(&mut pending)));
            }
        }
    }
    if !pending.is_empty() {
        return Err("the last line ends in `\\`".into());
    }
    let mut lines = lines.into_iter();
    let from = lines.next().ok_or("empty recipe")?.1;
    let mut words = from.split_whitespace();
    if words.next() != Some("FROM") {
        return Err("a recipe starts with FROM".into());
    }
    let base = words.next().ok_or("FROM needs a base")?.to_string();
    let mut r = Recipe { base, layers: words.map(String::from).collect(), settings: Settings::default(), steps: Vec::new() };
    for (n, line) in lines {
        let (op, rest) = line.split_once(char::is_whitespace).unwrap_or((&line, ""));
        let rest = rest.trim();
        if op != "TEMPLATE" && r.steps.iter().any(|s| matches!(s, Step::Template(..))) {
            return Err(format!("line {n}: TEMPLATE lines come last, because the files are added after every command has run"));
        }
        match op {
            "BUILD" if !r.steps.is_empty() => return Err(format!("line {n}: BUILD comes right after FROM")),
            "BUILD" if rest.is_empty() => return Err(format!("line {n}: BUILD needs settings, such as memory=1024")),
            "BUILD" => {
                for word in rest.split_whitespace() {
                    let (name, value) = word.split_once('=').ok_or_else(|| format!("line {n}: BUILD takes name=value, not {word:?}"))?;
                    r.settings.set(name, value).map_err(|e| format!("line {n}: BUILD: {e}"))?;
                }
            }
            "RUN" if rest.is_empty() => return Err(format!("line {n}: RUN needs a command")),
            "RUN" if rest.len() > MAX_COMMAND => return Err(format!("line {n}: command is too long (COPY a script instead)")),
            "RUN" => r.steps.push(Step::Run(rest.to_string())),
            // The guest caches the filesystem and would not notice files added under it.
            "COPY" if r.steps.iter().any(|s| matches!(s, Step::Run(_))) => return Err(format!("line {n}: COPY must come before the first RUN")),
            "COPY" | "TEMPLATE" => match rest.split_whitespace().collect::<Vec<_>>()[..] {
                [src, dest] if op == "COPY" => r.steps.push(Step::Copy(src.into(), dest.into())),
                [src, dest] => r.steps.push(Step::Template(src.into(), dest.into())),
                _ => return Err(format!("line {n}: {op} takes a source and a destination")),
            },
            _ => return Err(format!("line {n}: unknown instruction {op:?}")),
        }
    }
    Ok(r)
}

/// The components of an absolute guest path that a layer can hold.
fn guest_path(dest: &str) -> Result<Vec<&[u8]>, String> {
    let rest = dest.strip_prefix('/').ok_or_else(|| format!("{dest}: the destination must be absolute"))?;
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    if parts.iter().any(|p| *p == "." || *p == "..") {
        return Err(format!("{dest}: `.` and `..` are not allowed"));
    }
    if matches!(parts.first(), Some(&("tmp" | "run" | "dev" | "proc" | "sys"))) {
        return Err(format!("{dest}: not part of the filesystem that gets committed"));
    }
    Ok(parts.into_iter().map(str::as_bytes).collect())
}

fn fs_err(what: &Path, errno: impl std::fmt::Display) -> String {
    format!("COPY {}: errno {errno}", what.display())
}

/// Copy the host file, directory or symlink `src` to `name` in the guest directory `dir`.
/// A directory is merged into an existing one.
fn copy_into(fs: &mut Vfs, src: &Path, dir: u64, name: &[u8]) -> Result<(), String> {
    use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
    let io = |e: std::io::Error| format!("COPY {}: {e}", src.display());
    let md = std::fs::symlink_metadata(src).map_err(io)?;
    let old = fs.lookup(dir, name).ok();
    let old_is_dir = old.is_some_and(|i| fs.readdir(i, 0, 1).is_ok());
    if md.is_dir() {
        let ino = match old {
            Some(i) if old_is_dir => i,
            Some(_) => return Err(format!("COPY {}: the destination is not a directory", src.display())),
            None => fs.mkdir(dir, name, md.permissions().mode(), 0, 0).map_err(|e| fs_err(src, e))?,
        };
        let mut names: Vec<_> = std::fs::read_dir(src).map_err(io)?.map(|e| e.map(|e| e.file_name())).collect::<Result<_, _>>().map_err(io)?;
        names.sort();
        for n in names {
            copy_into(fs, &src.join(&n), ino, n.as_bytes())?;
        }
        return Ok(());
    }
    if old.is_some() {
        fs.remove(dir, name, false).map_err(|e| fs_err(src, e))?;
    }
    if md.is_symlink() {
        let target = std::fs::read_link(src).map_err(io)?;
        fs.symlink(dir, name, target.as_os_str().as_bytes(), 0, 0).map_err(|e| fs_err(src, e))?;
    } else {
        let data = std::fs::read(src).map_err(io)?;
        let ino = fs.create(dir, name, md.permissions().mode(), 0, 0).map_err(|e| fs_err(src, e))?;
        fs.write(ino, 0, &data).map_err(|e| fs_err(src, e))?;
    }
    Ok(())
}

/// Where `src` is on the host.
fn source(op: &str, context: &Path, src: &str) -> Result<PathBuf, String> {
    if Path::new(src).components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir)) {
        return Err(format!("{op} {src}: the source must be inside the recipe's directory"));
    }
    Ok(context.join(src))
}

/// The guest path for a file: put in `dir/`, or onto an existing directory, it keeps its own name.
fn file_dest<'a>(fs: &Vfs, src: &'a Path, dest: &'a str) -> Result<Vec<&'a [u8]>, String> {
    let mut parts = guest_path(dest)?;
    let existing = parts.iter().try_fold(1, |d, p| fs.lookup(d, p));
    if dest.ends_with('/') || existing.is_ok_and(|i| fs.readdir(i, 0, 1).is_ok()) {
        parts.push(src.file_name().map(std::os::unix::ffi::OsStrExt::as_bytes).ok_or_else(|| format!("{}: the source has no name", src.display()))?);
    }
    Ok(parts)
}

fn template(fs: &Vfs, context: &Path, src: &str, dest: &str) -> Result<TemplateFile, String> {
    use std::os::unix::fs::PermissionsExt;
    let path = source("TEMPLATE", context, src)?;
    let bad = |why: &dyn std::fmt::Display| format!("TEMPLATE {src}: {why}");
    let md = std::fs::symlink_metadata(&path).map_err(|e| bad(&e))?;
    if !md.is_file() {
        return Err(bad(&"not a regular file"));
    }
    if md.len() > MAX_TEMPLATE {
        return Err(bad(&"too large"));
    }
    let text = std::fs::read(&path).map_err(|e| bad(&e))?;
    Ok(TemplateFile { path: file_dest(fs, &path, dest)?.join(&b'/'), mode: md.permissions().mode(), text })
}

fn copy(fs: &mut Vfs, context: &Path, src: &str, dest: &str) -> Result<(), String> {
    let src = source("COPY", context, src)?;
    let root = fs.lookup(1, b".").map_err(|e| fs_err(&src, e))?;
    let src_is_dir = std::fs::metadata(&src).map_err(|e| format!("COPY {}: {e}", src.display()))?.is_dir();
    let mut parts = if src_is_dir { guest_path(dest)? } else { file_dest(fs, &src, dest)? };
    let name = parts.pop().ok_or("COPY: cannot replace /")?;
    let mut dir = root;
    for p in parts {
        dir = match fs.lookup(dir, p) {
            Ok(i) => i,
            Err(_) => fs.mkdir(dir, p, 0o755, 0, 0).map_err(|e| fs_err(&src, e))?,
        };
    }
    copy_into(fs, &src, dir, name)
}

/// A machine that runs our commands.
struct Guest<F: Fn(Vec<u8>) + Clone + Send + 'static> {
    /// Boxed: it must not move once its cores have started.
    m: Box<Machine>,
    sockets: net::Host<F>,
    net: Receiver<Vec<u8>>,
    /// Its end of the console output: only to see its shell come up.
    console: Vec<u8>,
    streams: u32,
    /// Its agent has answered.
    met: bool,
}

impl<F: Fn(Vec<u8>) + Clone + Send + 'static> Guest<F> {
    /// Run a slice of the guest and do its networking.
    fn step(&mut self) -> Result<(), String> {
        let stop = self.m.run(2_000_000);
        self.console.extend(self.m.take_output());
        self.console.drain(..self.console.len().saturating_sub(4096));
        self.sockets.run(&self.m.net_commands());
        match stop {
            Stop::Exit(c) => return Err(format!("the guest powered off (status {c})")),
            Stop::Reboot => return Err("the guest rebooted".into()),
            Stop::Fetch => return Err("the store is missing chunks of the base".into()),
            Stop::Sleep(ticks) => {
                // 10 MHz timebase. Wake early for the network; tell the guest how long it slept.
                let began = Instant::now();
                if let Ok(frames) = self.net.recv_timeout(Duration::from_nanos(ticks.saturating_mul(100))) {
                    self.m.net_deliver(&frames).expect("frames from our own sockets");
                }
                self.m.skip_time((began.elapsed().as_nanos() as u64 / 100).min(ticks));
            }
            Stop::Idle => {
                if let Ok(frames) = self.net.recv_timeout(Duration::from_millis(10)) {
                    self.m.net_deliver(&frames).expect("frames from our own sockets");
                }
            }
            Stop::Budget => {}
        }
        for frames in self.net.try_iter() {
            self.m.net_deliver(&frames).expect("frames from our own sockets");
        }
        Ok(())
    }

    fn send(&mut self, kind: u8, payload: &[u8]) {
        let mut b = Vec::new();
        Frame::new(kind, self.streams, payload).encode(&mut b);
        self.m.vsock_deliver(&b).expect("frames of our own");
    }

    /// Run a shell command to its end and return its status, showing what it prints.
    fn command(&mut self, command: &str, deadline: Instant) -> Result<i32, String> {
        self.streams += 1;
        self.send(proto::OPEN, b"");
        let start = agent::Start { args: ["/bin/sh", "-c", command].map(|a| a.as_bytes().to_vec()).into(), cwd: Some(b"/".to_vec()), ..Default::default() };
        let mut request = Vec::new();
        agent::record(&mut request, agent::START, &start.encode());
        agent::record(&mut request, agent::END, b"");
        request.chunks(proto::MAX_PAYLOAD).for_each(|part| self.send(proto::DATA, part));

        let mut records = agent::Records::default();
        let mut shell_up = None;
        loop {
            for f in proto::decode_all(&self.m.vsock_frames())? {
                if f.stream != self.streams {
                    continue;
                }
                self.met = true;
                match f.kind {
                    proto::DATA => {
                        records.feed(&f.payload);
                        self.send(proto::WINDOW, &(f.payload.len() as u32).to_be_bytes());
                    }
                    proto::ERROR => return Err(String::from_utf8_lossy(&f.payload).into()),
                    proto::CLOSE => return Err("the connection to the guest ended early".into()),
                    _ => {}
                }
                while let Some((kind, data)) = records.next()? {
                    match kind {
                        agent::HELLO if data != [agent::VERSION] => return Err("the guest image does not go with this program: run `make linux layer`".into()),
                        agent::STDOUT | agent::STDERR => drop(std::io::stderr().write_all(&data)),
                        agent::EXIT if data.len() == 5 => {
                            self.send(proto::RESET, b"");
                            return Ok(i32::from_be_bytes(data[..4].try_into().unwrap()));
                        }
                        agent::FAIL => return Err(String::from_utf8_lossy(&data).replace('\0', ": ")),
                        _ => {}
                    }
                }
            }
            // The shell asks the terminal where the cursor is.
            if !self.met && self.console.windows(4).any(|w| w == b"\x1b[6n") && shell_up.get_or_insert_with(Instant::now).elapsed() > AGENT_WAIT {
                return Err("this guest image cannot run commands for the host: run `make linux layer`".into());
            }
            if Instant::now() > deadline {
                return Err("timed out".into());
            }
            self.step()?;
        }
    }
}

pub struct Options {
    pub recipe: PathBuf,
    /// Where `make linux layer` put the kernel, initramfs and base digests.
    pub images: PathBuf,
    pub store: PathBuf,
    /// Values for the templates of the layers the recipe starts from.
    pub params: vfs::Params,
    /// These win over the recipe's.
    pub settings: Settings,
    /// For what neither sets.
    pub fallback: Settings,
    pub network: bool,
}

/// Returns the new layer's digest, or `None` if the recipe changed nothing.
pub fn build(o: &Options) -> Result<Option<String>, String> {
    let read = |p: PathBuf| std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()));
    let text = read(o.recipe.clone())?;
    let recipe = parse(&String::from_utf8_lossy(&text)).map_err(|e| format!("{}: {e}", o.recipe.display()))?;
    let context = o.recipe.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));

    let defaults = Settings { memory: Some(512), disk: Some(1024), cores: Some(1), timeout: Some(1800) };
    let settings = o.settings.or(recipe.settings).or(o.fallback).or(defaults);
    let [memory, disk, cores, timeout] = [settings.memory, settings.disk, settings.cores, settings.timeout].map(|v| v.expect("has a default"));
    let step_timeout = Duration::from_secs(timeout);

    let digest = |s: &str| parse_hex(s).ok_or_else(|| format!("bad digest {s:?}"));
    let base = match recipe.base.as_str() {
        "alpine" | "hello" => {
            let file = if recipe.base == "alpine" { "base.digest" } else { "demo.digest" };
            digest(String::from_utf8_lossy(&read(o.images.join(file))?).trim())?
        }
        d => digest(d)?,
    };
    let layers = recipe.layers.iter().map(|l| digest(l)).collect::<Result<Vec<_>, _>>()?;
    let store = Rc::new(DirStore(o.store.clone()));
    let mut fs = Vfs::mount_with(store, &base, &layers, o.params.clone(), Quota::with_space(disk), Limits::default()).map_err(|e| format!("mount: {e}"))?;
    for step in &recipe.steps {
        if let Step::Copy(src, dest) = step {
            eprintln!("subimago: COPY {src} {dest}");
            copy(&mut fs, context, src, dest)?;
        }
    }
    // Looked at before the commands run, so that a mistake shows at once.
    let mut templates = Vec::new();
    for step in &recipe.steps {
        if let Step::Template(src, dest) = step {
            templates.push(template(&fs, context, src, dest)?);
        }
    }
    let needs = fs.check_templates(&templates)?;

    let mut m = Box::new(Machine::new(MachineConfig {
        ram_mib: memory as usize,
        firmware: true,
        fast_forward: false,
        cores: cores as usize,
        processes: cores > 1 && cfg!(target_os = "linux"), // or they take turns
        ..Default::default()
    }));
    m.attach_fs("root", fs);
    m.attach_vsock();
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let mut cmdline = "console=ttyS0 panic=-1 quiet rdinit=/init".to_string();
    if o.network {
        m.attach_net(NetConfig { seed: since.as_nanos() as u64, ..Default::default() });
        cmdline += &format!(" subimago.epoch={}", since.as_secs());
    }
    let mut seed = [0u8; 64];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut seed)).map_err(|e| format!("no entropy: {e}"))?;
    m.seed_rng(&seed);
    let initrd = read(o.images.join("initramfs-9p.cpio.gz"))?;
    m.boot_linux(&read(o.images.join("Image"))?, Some(&initrd), &cmdline)?;

    m.start_cores(); // before there are threads: they are forks

    let (tx, rx) = channel();
    let sockets = net::Host::new(true, move |frames| {
        let _ = tx.send(frames);
    });
    let mut g = Guest { m, sockets, net: rx, console: Vec::new(), streams: 0, met: false };
    eprintln!("subimago: booting ({memory} MiB of memory, {disk} MiB of disk, {cores} core{})", if cores == 1 { "" } else { "s" });
    g.command("true", Instant::now() + Duration::from_secs(300))?;

    for step in &recipe.steps {
        let Step::Run(cmd) = step else { continue };
        eprintln!("subimago: RUN {cmd}");
        let began = Instant::now();
        let status = g.command(&format!("set -e; exec 2>&1\n{cmd}\n"), began + step_timeout)?;
        if status != 0 {
            return Err(format!("RUN {cmd}: exit status {status}; nothing committed"));
        }
        eprintln!("subimago: done in {:.1}s", began.elapsed().as_secs_f64());
    }
    // The guest caches writes (9p cache=loose): flush before reading its changes.
    if g.command("sync", Instant::now() + step_timeout)? != 0 {
        return Err("sync failed".into());
    }
    let fs = g.m.fs_mut().expect("attached above");
    for step in &recipe.steps {
        if let Step::Template(src, dest) = step {
            eprintln!("subimago: TEMPLATE {src} {dest}");
        }
    }
    let layer = fs.commit_with(&templates)?;
    if !needs.is_empty() {
        eprintln!("subimago: the layer needs {}: run it with --param {}", needs.join(", "), needs.join(" --param "));
    }
    Ok(layer.map(|d| vfs::hex(&d)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipes_parse() {
        let r = parse("# python\nFROM alpine\n\nCOPY a.py /usr/bin/a\nRUN apk add \\\n  python3\n").unwrap();
        assert_eq!(r.base, "alpine");
        assert_eq!(r.steps, [Step::Copy("a.py".into(), "/usr/bin/a".into()), Step::Run("apk add python3".into())]);
        let r = parse("FROM alpine\nRUN ls\nTEMPLATE a.conf /etc/\nTEMPLATE b /b").unwrap();
        assert_eq!(r.steps[1..], [Step::Template("a.conf".into(), "/etc/".into()), Step::Template("b".into(), "/b".into())]);
        for bad in ["FROM alpine\nTEMPLATE a", "FROM alpine\nTEMPLATE a /a\nRUN ls", "FROM alpine\nTEMPLATE a /a\nCOPY b /b"] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        let r = parse("FROM alpine\nBUILD memory=2048 cores=4\nBUILD disk=3072\nRUN ls").unwrap();
        assert_eq!(r.settings, Settings { memory: Some(2048), disk: Some(3072), cores: Some(4), timeout: None });
        let given = Settings { memory: Some(1024), ..Default::default() };
        assert_eq!(given.or(r.settings), Settings { memory: Some(1024), ..r.settings }, "what is given as an option wins");
        for bad in ["BUILD", "BUILD memory", "BUILD memory=lots", "BUILD memory=1", "BUILD cores=0", "BUILD cores=17", "BUILD speed=9", "RUN ls\nBUILD cores=2"] {
            assert!(parse(&format!("FROM alpine\n{bad}")).is_err(), "{bad:?}");
        }
        for bad in ["", "RUN ls", "FROM alpine\nRUN", "FROM alpine\nENV A=1", "FROM alpine\nRUN ls\nCOPY a /a", "FROM alpine\nRUN ls \\"] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn copy_stays_inside_the_context_and_the_committed_tree() {
        let mut fs = Vfs::empty(Rc::new(vfs::MemStore::default()));
        let context = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert!(copy(&mut fs, context, "../vfs", "/x").is_err());
        assert!(copy(&mut fs, context, "/etc/passwd", "/x").is_err());
        assert!(copy(&mut fs, context, "Cargo.toml", "relative").is_err());
        assert!(copy(&mut fs, context, "Cargo.toml", "/tmp/x").is_err());
        assert!(copy(&mut fs, context, "Cargo.toml", "/a/../x").is_err());
        copy(&mut fs, context, "src", "/opt/src").unwrap();
        copy(&mut fs, context, "Cargo.toml", "/opt/").unwrap();
        let paths: Vec<_> = fs.changes().into_iter().map(|c| String::from_utf8(c.1).unwrap()).collect();
        for p in ["opt/Cargo.toml", "opt/src/main.rs"] {
            assert!(paths.iter().any(|q| q == p), "{p} in {paths:?}");
        }
    }

    #[test]
    fn templates_come_from_the_context_and_keep_their_name_in_a_directory() {
        let mut fs = Vfs::empty(Rc::new(vfs::MemStore::default()));
        let context = Path::new(env!("CARGO_MANIFEST_DIR"));
        for (src, dest) in [("../vfs/Cargo.toml", "/x"), ("/etc/passwd", "/x"), ("src", "/x"), ("missing", "/x"), ("Cargo.toml", "/tmp/x"), ("Cargo.toml", "x")] {
            assert!(template(&fs, context, src, dest).is_err(), "{src} {dest}");
        }
        fs.mkdir(1, b"etc", 0o755, 0, 0).unwrap();
        for (dest, path) in [("/etc", "etc/Cargo.toml"), ("/opt/", "opt/Cargo.toml"), ("/opt/a", "opt/a")] {
            assert_eq!(template(&fs, context, "Cargo.toml", dest).unwrap().path, path.as_bytes());
        }
    }
}
