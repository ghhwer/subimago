//! `subimago build RECIPE`: boot a base layer, carry out the recipe in the guest and commit
//! what changed as one new layer. The recipe is a small subset of a Dockerfile:
//!
//! ```text
//! FROM alpine [LAYER]...          # a base ("alpine", "alpine:3.25.1") or a layer, by name or digest, plus layers on top
//! BUILD memory=1024 cores=4       # the machine that builds: memory, disk (MiB), cores, timeout (seconds)
//! COPY src /dest                  # from the recipe's directory; only before the first RUN
//! RUN apk add --no-cache python3  # sh, stops at the first failing command; `\` continues a line
//! TEMPLATE app.conf /etc/app.conf # a file with {{subimago:NAME}} in it; only at the end
//! ```
//!
//! Whoever boots the layer supplies the value of NAME. A template is added after the commands, which do not
//! see it, so building needs no value.
//!
//! What has not changed since the last build is not done again: see `cache.rs`.

use crate::SAY;
use subimago_term::progress::{self, Status};
use subimago_term::style::{fancy, Stream};
use super::cache::{self, Cache};
use super::net;
use subimago_store::Layers;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};
use subimago_agent as agent;
use subimago_machine::net::proto::{self, Frame};
use subimago_machine::net::NetConfig;
use subimago_machine::vfs::{self, parse_hex, template::MAX_TEMPLATE, Digest, Limits, Quota, TemplateFile, Vfs};
use subimago_machine::{Machine, MachineConfig, Stop};

/// Linux's limit for one argument, less what is put around a command.
const MAX_COMMAND: usize = 128 * 1024 - 100;
/// An initramfs with an agent has it running before its shell shows a prompt.
const AGENT_WAIT: Duration = Duration::from_secs(5);
/// Commands that took less than this together are sooner run again than saved.
const WORTH_SAVING: Duration = Duration::from_secs(3);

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
                // 10 MHz timebase. Wake early for the network.
                if let Ok(frames) = self.net.recv_timeout(Duration::from_nanos(ticks.saturating_mul(100))) {
                    self.m.net_deliver(&frames).expect("frames from our own sockets");
                }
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

    /// The guest caches writes (9p cache=loose): flush them before reading its changes.
    fn sync(&mut self, timeout: Duration) -> Result<(), String> {
        if self.command("sync", Instant::now() + timeout)? == 0 { Ok(()) } else { Err("sync failed".into()) }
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
                        agent::HELLO if data != [agent::VERSION] => return Err("the kernel and its initramfs do not go with this version of Subimago: `subimago sync --upgrade` gets those that do. If you built them, run `make linux layer`".into()),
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
                return Err("the initramfs has no agent to run commands for the host: run `make linux layer`".into());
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
    /// Where `make linux layer` put the kernel and its initramfs.
    pub kernels: PathBuf,
    pub store: PathBuf,
    /// Values for the templates of the layers the recipe starts from.
    pub params: vfs::Params,
    /// These win over the recipe's.
    pub settings: Settings,
    /// For what neither sets.
    pub fallback: Settings,
    pub network: bool,
    /// Do every step again.
    pub force: bool,
}

pub struct Built {
    /// `None` if the recipe changed nothing.
    pub digest: Option<Digest>,
    /// The same as last time, so nothing was done.
    pub unchanged: bool,
}

pub fn read_recipe(path: &Path) -> Result<Recipe, String> {
    let text = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse(&String::from_utf8_lossy(&text)).map_err(|e| format!("{}: {e}", path.display()))
}

/// What a recipe says it starts from.
pub fn base_names(r: &Recipe) -> impl Iterator<Item = String> + '_ {
    [&r.base].into_iter().chain(&r.layers).cloned()
}

/// Whether it takes a machine, and so a kernel, to build it.
pub fn boots(r: &Recipe) -> bool {
    r.steps.iter().any(|s| matches!(s, Step::Run(_)))
}

/// The values that what a recipe starts from needs.
pub fn needs(l: &Layers, r: &Recipe) -> Result<Vec<String>, String> {
    Ok(starts_from(l, r)?.iter().filter_map(|d| l.all.get(d)?.manifest.as_ref()).flat_map(|m| m.params.clone()).collect())
}

/// The stack a recipe starts from, base first.
fn starts_from(l: &Layers, r: &Recipe) -> Result<Vec<Digest>, String> {
    let first = l.find(&r.base)?;
    // Given by its digest, a layer made on nothing is itself the base.
    let mut stack = if parse_hex(&r.base).is_some() && first.chain.is_none() { vec![first.digest] } else { l.stack(first)? };
    for what in &r.layers {
        stack.push(l.find(what)?.digest);
    }
    Ok(stack)
}

pub fn build(o: &Options) -> Result<Built, String> {
    let read = |p: PathBuf| std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()));
    let recipe = read_recipe(&o.recipe)?;
    let context = o.recipe.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));

    let defaults = Settings { memory: Some(512), disk: Some(1024), cores: Some(1), timeout: Some(1800) };
    let settings = o.settings.or(recipe.settings).or(o.fallback).or(defaults);
    let [memory, disk, cores, timeout] = [settings.memory, settings.disk, settings.cores, settings.timeout].map(|v| v.expect("has a default"));
    let step_timeout = Duration::from_secs(timeout);

    let layers = Layers::open(o.store.clone())?;
    let stack = starts_from(&layers, &recipe).map_err(|e| format!("{}: FROM: {e}", o.recipe.display()))?;
    let (base, on_top) = stack.split_first().expect("has a base");

    let cache = Cache::open(&o.store, &o.recipe)?;
    // With values filled in, what was built may depend on them, and they are not for writing down, not even as a hash.
    let cached = o.params.names().next().is_none();
    let keys = step_keys(&stack, &recipe, context, o.network)?;
    let last = *keys.last().expect("has the start");
    if cached && !o.force {
        if let Some(digest) = cache.layer(&last) {
            return Ok(Built { digest, unchanged: true });
        }
    }
    // The last command that need not run again, and the changes up to there.
    let is_run = |i: &usize| matches!(recipe.steps[*i], Step::Run(_));
    let saved = (0..recipe.steps.len()).rev().filter(is_run).filter(|_| cached && !o.force).find_map(|i| Some((i, cache.step(&keys[i + 1])?)));

    let store: Rc<dyn vfs::Store> = Rc::new(cache.store());
    let quota = Quota::with_space(disk);
    let mut fs = match saved {
        Some((_, Some(draft))) => Vfs::mount_draft(store, base, on_top, &draft, o.params.clone(), quota, Limits::default()),
        _ => Vfs::mount_with(store, base, on_top, o.params.clone(), quota, Limits::default()),
    }
    .map_err(|e| format!("mount: {e}"))?;
    if saved.is_none() {
        for step in &recipe.steps {
            if let Step::Copy(src, dest) = step {
                SAY.step(&format!("COPY {src} {dest}"));
                copy(&mut fs, context, src, dest)?;
            }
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

    let first = saved.map_or(0, |(i, _)| i + 1);
    let done = (0..first).filter(is_run).count();
    if done > 0 {
        SAY.info(&format!("{done} command{} not changed: going on from there", if done == 1 { " has" } else { "s have" }));
    }
    let commands: Vec<usize> = (first..recipe.steps.len()).filter(is_run).collect();
    let (mut idle, mut guest) = (Some(fs), None);
    if !commands.is_empty() {
        let mut m = Box::new(Machine::new(MachineConfig {
            ram_mib: memory as usize,
            firmware: true,
            fast_forward: false,
            cores: cores as usize,
            processes: cores > 1 && cfg!(target_os = "linux"), // or they take turns
            ..Default::default()
        }));
        m.attach_fs("root", idle.take().expect("put there above"));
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
        let initrd = read(o.kernels.join("initramfs-9p.cpio.gz"))?;
        m.boot_linux(&read(o.kernels.join("Image"))?, Some(&initrd), &cmdline)?;

        m.start_cores(); // before there are threads: they are forks

        let (tx, rx) = channel();
        let sockets = net::Host::new(true, move |frames| {
            let _ = tx.send(frames);
        });
        let g = guest.insert(Guest { m, sockets, net: rx, console: Vec::new(), streams: 0, met: false });
        let booting = format!("booting ({memory} MiB of memory, {disk} MiB of disk, {cores} core{})", if cores == 1 { "" } else { "s" });
        // On a terminal the line that waits says it, and then that it is done.
        if !fancy(Stream::Err) {
            SAY.info(&booting);
        }
        let began = Instant::now();
        progress::wait(|| Status::of(&booting), || g.command("true", began + Duration::from_secs(300)))?;
        if fancy(Stream::Err) {
            SAY.ok(&format!("booted in {:.1}s: {memory} MiB of memory, {disk} MiB of disk, {cores} core{}", began.elapsed().as_secs_f64(), if cores == 1 { "" } else { "s" }));
        }

        let mut unsaved = Duration::ZERO;
        for i in commands {
            let Step::Run(cmd) = &recipe.steps[i] else { continue };
            SAY.step(&format!("RUN {cmd}"));
            let began = Instant::now();
            let status = g.command(&format!("set -e; exec 2>&1\n{cmd}\n"), began + step_timeout)?;
            if status != 0 {
                let hint = if done > 0 { ". It went on from saved steps, without what those left in /tmp or running: --force does them again" } else { "" };
                return Err(format!("RUN {cmd}: exit status {status}; nothing committed{hint}"));
            }
            SAY.ok(&format!("done in {:.1}s", began.elapsed().as_secs_f64()));
            unsaved += began.elapsed();
            if cached && unsaved >= WORTH_SAVING {
                g.sync(step_timeout)?;
                if let Ok(d) = g.m.fs_mut().expect("attached above").save_draft() {
                    cache.save_step(&keys[i + 1], d);
                    unsaved = Duration::ZERO;
                }
            }
        }
        g.sync(step_timeout)?;
    }
    let fs = match &mut guest {
        Some(g) => g.m.fs_mut().expect("attached above"),
        None => idle.as_mut().expect("no machine took it"),
    };
    for step in &recipe.steps {
        if let Step::Template(src, dest) = step {
            SAY.step(&format!("TEMPLATE {src} {dest}"));
        }
    }
    let digest = fs.commit_with(&templates)?;
    cache.publish(cached.then_some(&last), digest)?;
    cache.tidy(&keys);
    if !needs.is_empty() {
        SAY.info(&format!("the layer needs {}: run it with --param {}", needs.join(", "), needs.join(" --param ")));
    }
    Ok(Built { digest, unchanged: false })
}

/// The key of the start, then of every step: what the changes up to there depend on.
fn step_keys(stack: &[Digest], recipe: &Recipe, context: &Path, network: bool) -> Result<Vec<Digest>, String> {
    let mut keys = vec![cache::key(None, &[&stack.concat(), &[network as u8]])];
    for step in &recipe.steps {
        let before = keys.last();
        let from = |op: &str, src: &str| {
            let path = source(op, context, src)?;
            cache::hash_source(&path).map_err(|e| format!("{op} {}: {e}", path.display()))
        };
        keys.push(match step {
            Step::Copy(src, dest) => cache::key(before, &[b"COPY", src.as_bytes(), dest.as_bytes(), &from("COPY", src)?]),
            Step::Run(cmd) => cache::key(before, &[b"RUN", cmd.as_bytes()]),
            Step::Template(src, dest) => cache::key(before, &[b"TEMPLATE", src.as_bytes(), dest.as_bytes(), &from("TEMPLATE", src)?]),
        });
    }
    Ok(keys)
}

/// The layers to make for `wanted` (all, if empty), each after those it starts from.
pub fn order(all: &[(String, Recipe)], wanted: &[String]) -> Result<Vec<usize>, String> {
    fn visit(i: usize, all: &[(String, Recipe)], path: &mut Vec<usize>, out: &mut Vec<usize>) -> Result<(), String> {
        if out.contains(&i) {
            return Ok(());
        }
        if path.contains(&i) {
            let names: Vec<_> = path.iter().chain([&i]).map(|&k| all[k].0.as_str()).collect();
            return Err(format!("these start from each other: {}", names.join(", ")));
        }
        path.push(i);
        let r = &all[i].1;
        for from in r.layers.iter().chain([&r.base]) {
            if let Some(k) = all.iter().position(|(name, _)| name == from) {
                visit(k, all, path, out)?;
            }
        }
        path.pop();
        out.push(i);
        Ok(())
    }
    let mut out = Vec::new();
    for (i, (name, _)) in all.iter().enumerate() {
        if wanted.is_empty() || wanted.contains(name) {
            visit(i, all, &mut Vec::new(), &mut out)?;
        }
    }
    Ok(out)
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
    fn a_key_changes_with_the_step_and_all_before_it() {
        let keys = |text: &str, stack: &[Digest]| step_keys(stack, &parse(text).unwrap(), Path::new(env!("CARGO_MANIFEST_DIR")), true).unwrap();
        let (text, base) = ("FROM alpine\nCOPY Cargo.toml /a\nRUN one\nRUN two\nTEMPLATE Cargo.toml /b", [[1; 32]]);
        let k = keys(text, &base);
        assert_eq!(k.len(), 5);
        let same = |other: Vec<Digest>| k.iter().zip(&other).take_while(|(a, b)| a == b).count();
        assert_eq!(same(keys(&text.replace("FROM alpine", "# why\nFROM alpine\nBUILD cores=4"), &base)), 5, "the machine is not part of the result");
        assert_eq!(same(keys(&text.replace("two", "2"), &base)), 3);
        assert_eq!(same(keys(&text.replace("/b", "/c"), &base)), 4);
        assert_eq!(same(keys(&text.replace("COPY Cargo.toml", "COPY src/main.rs"), &base)), 1);
        assert_eq!(same(keys(text, &[[1; 32], [2; 32]])), 0);
    }

    #[test]
    fn layers_are_made_after_those_they_start_from() {
        let all = |froms: &[(&str, &str)]| froms.iter().map(|(n, from)| (n.to_string(), parse(&format!("FROM {from}")).unwrap())).collect::<Vec<_>>();
        let p = all(&[("app", "tools"), ("tools", "python"), ("node", "alpine"), ("python", "alpine")]);
        assert_eq!(order(&p, &[]).unwrap(), [3, 1, 0, 2]);
        assert_eq!(order(&p, &["tools".into()]).unwrap(), [3, 1]);
        assert_eq!(order(&all(&[("a", "alpine b"), ("b", "alpine")]), &[]).unwrap(), [1, 0]);
        assert!(order(&all(&[("a", "b"), ("b", "a")]), &[]).unwrap_err().contains("a, b, a"));
        assert!(order(&all(&[("a", "a")]), &[]).is_err());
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
