//! Cores that run at the same time: real parallelism. On Linux each is a process, forked from the one
//! that owns the machine once it is booted. Wasm builds with shared memory (`+atomics`) run each core in a
//! Worker that calls the `sm_mt_*` exports (crates/web). Time is the host's clock. Whoever calls [`Machine::run`] serves the virtio devices and the network meanwhile
//! and returns to its caller whenever there is something for the embedder to do.
//!
//! What is shared: guest RAM (read and written in place; the guest's atomics are the host's), and
//! the devices with the interrupt controller, behind one lock. Everything else belongs to a core:
//! registers, TLB, decoded blocks and compiled code. So a broadcast invalidation is a request in
//! the other cores' queues, and the DSB after it waits until they have served it, except for cores
//! that cannot notice: those asleep, and those running another address space than the one
//! concerned. They serve their queue before they wake or switch to it.
//!
//! Processes have RAM, [`Shared`] and the interrupt controller in memory they have in common. The other
//! devices are the parent's alone: a core leaves what it wants from them in its `Call`, and
//! [`Machine::run`] does it.
//!
//! Not deterministic: this mode is for speed, the interleaved mode (the default) is for tests.

// Builds that can do neither carry this code unused.
#![cfg_attr(not(any(target_os = "linux", target_feature = "atomics")), allow(dead_code))]

use crate::machine::{Machine, Pace, Stop, TICKS_PER_US};
use crate::psci::{self, PsciEnv};
use crate::share::{Lock, Parker, Seg};
#[cfg(not(target_os = "linux"))]
use crate::soc::{VIRTIO_BASE, VIRTIO_SIZE, VSOCK_BASE};
use crate::soc::{Soc, MAX_CORES, RAM_BASE};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::Arc;
use std::time::Duration;
#[cfg(not(target_family = "wasm"))]
use std::time::Instant;
use subimago_core::{everything_changed, Bus, BusError, Cpu, Gic, Core, Stats};

/// Instructions a core runs between looking at interrupts and other cores' requests.
const SLICE: u32 = 8192;

/// Ticks (100 ns) a core's process watches for the answer to a device access before it sleeps, and the parent for
/// the next access. Sleeping and waking costs some 25 us, so windows shorter than that make the two put each other to
/// sleep every time.
#[cfg(target_os = "linux")]
const WATCH: [u64; 2] = [300, 1000];

/// Slices between looks at how full a core's block cache is: a few times a second at full speed.
const SCAN: u32 = 2048;

/// Guest time from the host. Reading the OS clock can cost microseconds (some hosts have only a
/// slow clock source), and a core looks at it every slice, so on x86-64 the time-stamp counter
/// is calibrated once against the OS clock and read from there.
#[cfg(not(target_family = "wasm"))]
struct Clock {
    t0: Instant,
    #[cfg(target_arch = "x86_64")]
    tsc0: u64,
    /// TSC counts per 100 ns, in 32.32 fixed point; 0: use `t0`.
    #[cfg(target_arch = "x86_64")]
    per_tick: u64,
}

/// In wasm the embedder gives the module a function that reads it. Each Worker has a clock of its own, and they can differ a little.
#[cfg(target_family = "wasm")]
struct Clock {
    t0: f64,
}

#[cfg(target_family = "wasm")]
impl Clock {
    fn new() -> Self {
        Self { t0: host_ms() }
    }

    fn ticks(&self) -> u64 {
        ((host_ms() - self.t0) * 1000.0 * TICKS_PER_US as f64) as u64
    }
}

#[cfg(all(target_family = "wasm", target_feature = "atomics"))]
fn host_ms() -> f64 {
    #[link(wasm_import_module = "env")]
    extern "C" {
        /// Milliseconds since some moment that is the same for all Workers.
        fn clock_ms() -> f64;
    }
    unsafe { clock_ms() }
}

/// The ordinary module imports nothing, and has no cores that run at once.
#[cfg(all(target_family = "wasm", not(target_feature = "atomics")))]
fn host_ms() -> f64 {
    0.0
}

#[cfg(not(target_family = "wasm"))]
impl Clock {
    fn new() -> Self {
        let t0 = Instant::now();
        #[cfg(target_arch = "x86_64")]
        {
            let tsc0 = unsafe { core::arch::x86_64::_rdtsc() };
            // Calibrate over a few milliseconds.
            while t0.elapsed() < Duration::from_millis(4) {
                std::hint::spin_loop();
            }
            let (tsc1, ns) = (unsafe { core::arch::x86_64::_rdtsc() }, t0.elapsed().as_nanos() as u64);
            let per_tick = if ns > 0 && tsc1 > tsc0 { (((tsc1 - tsc0) as u128 * 100 << 32) / ns as u128) as u64 } else { 0 };
            Self { t0, tsc0, per_tick }
        }
        #[cfg(not(target_arch = "x86_64"))]
        Self { t0 }
    }

    /// Ticks (100 ns) since the clock started.
    #[inline]
    fn ticks(&self) -> u64 {
        #[cfg(target_arch = "x86_64")]
        if self.per_tick != 0 {
            let d = unsafe { core::arch::x86_64::_rdtsc() }.wrapping_sub(self.tsc0);
            return ((d as u128) << 32).checked_div(self.per_tick as u128).unwrap_or(0) as u64;
        }
        (self.t0.elapsed().as_nanos() / 100) as u64
    }
}

/// Invalidations on their way to a core.
struct Queue {
    n: usize,
    ops: [[u64; 2]; 128],
}

impl Queue {
    fn push(&mut self, op: [u64; 2]) {
        if self.n == self.ops.len() {
            // Too many to list (a core can sleep through a lot): then it is everything.
            self.n = 0;
            everything_changed().into_iter().for_each(|op| self.push(op));
            return;
        }
        self.ops[self.n] = op;
        self.n += 1;
    }
}

/// What a core's process wants from a device: a load or store the parent does for it.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct Call {
    /// 0 nothing, 1 asked, 2 answered
    state: AtomicU32,
    addr: AtomicU64,
    /// Bytes; bit 8: a store.
    size: AtomicU32,
    value: AtomicU64,
    failed: AtomicBool,
    answer: Parker,
}

/// Apart from its neighbours: each is mostly one core's business.
#[repr(align(128))]
pub(crate) struct CoreCtl {
    /// Started (PSCI CPU_ON), not stopped.
    running: AtomicBool,
    /// Waiting in `wfi` for an interrupt.
    parked: AtomicBool,
    /// When a parked core will wake by itself (guest time), or MAX.
    wake_at: AtomicU64,
    /// The interrupt controller's output to this core, copied under the lock.
    irq: AtomicBool,
    /// The address space it runs.
    asid: AtomicU32,
    start: Lock<Option<(u64, u64)>>,
    /// Invalidations other cores want from this one; `asked` counts them as they come, `done` as they are served.
    queue: Lock<Queue>,
    asked: AtomicU32,
    done: AtomicU32,
    #[cfg(target_os = "linux")]
    call: Call,
    parker: Parker,
    retired: AtomicU64,
    /// The core's own totals (`Stats`, then `block_cache_usage`), published for telemetry.
    totals: [AtomicU64; 10],
}

pub struct Shared {
    soc: *mut Soc,
    /// Taken for every touch of the devices.
    lock: Lock<()>,
    /// The first `cores` are in use.
    all: [CoreCtl; MAX_CORES],
    cores: usize,
    /// When the last `Call` was answered.
    #[cfg(target_os = "linux")]
    last_call: AtomicU64,
    clock: Clock,
    base_ticks: u64,
    /// Idle time that was skipped (`fast_forward`, wasm only).
    skipped: AtomicU64,
    /// The latest time anyone was told (wasm): it must not go back between two cores.
    latest: AtomicU64,
    ipt: u64,
    psci: bool,
    slice: u32,
    stop: Lock<Option<Stop>>,
    quit: AtomicBool,
    dev: Parker,
    /// Core states waiting for the cores to pick them up.
    boot: Lock<Vec<Option<Core>>>,
}

/// What the cores hold on to.
pub type SharedSeg = Seg<Shared>;

unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    #[inline(always)]
    fn ctl(&self) -> &[CoreCtl] {
        &self.all[..self.cores]
    }

    /// Guest time in ticks: the host's clock.
    pub(crate) fn now(&self) -> u64 {
        self.told(self.host())
    }

    fn host(&self) -> u64 {
        self.base_ticks + self.clock.ticks() + if cfg!(target_family = "wasm") { self.skipped.load(SeqCst) } else { 0 }
    }

    /// Natively all cores read one clock. In wasm they are given `now`, or what someone else has seen that is later.
    fn told(&self, now: u64) -> u64 {
        if cfg!(target_family = "wasm") { self.latest.fetch_max(now, SeqCst).max(now) } else { now }
    }

    fn wake(&self, h: usize) {
        self.ctl()[h].parker.unpark();
    }

    fn kick_device(&self) {
        self.dev.unpark();
    }

    fn set_stop(&self, s: Stop) {
        self.stop.lock().get_or_insert(s);
        (0..self.ctl().len()).for_each(|h| self.wake(h));
        self.kick_device();
    }

    fn stopped(&self) -> Option<Stop> {
        *self.stop.lock()
    }

    /// Bring the interrupt lines in `ctl` up to date with the devices (the lock is held) and wake
    /// the cores that have something new.
    fn sync_lines(&self, soc: &mut Soc) {
        soc.update_lines();
        self.signal(soc);
    }

    /// The same when only the interrupt controller changed.
    fn signal(&self, soc: &Soc) {
        for (h, c) in self.ctl().iter().enumerate() {
            let irq = soc.gic.signalled(h);
            if !c.irq.swap(irq, SeqCst) && irq {
                self.wake(h);
            }
        }
    }

    fn devices<R>(&self, f: impl FnOnce(&mut Soc) -> R) -> R {
        let _g = self.lock.lock();
        let soc = unsafe { &mut *self.soc };
        let r = f(soc);
        self.sync_lines(soc);
        r
    }

    /// Use the interrupt controller, which cores' processes can do themselves.
    fn gic<R>(&self, f: impl FnOnce(&mut Soc) -> R) -> R {
        let _g = self.lock.lock();
        let soc = unsafe { &mut *self.soc };
        let r = f(soc);
        self.signal(soc);
        r
    }

    /// Wait for a kick or `d`. Device accesses come in bursts: watch for the next one a while before going to sleep.
    #[cfg(target_os = "linux")]
    fn wait(&self, d: Duration) {
        let until = self.last_call.load(Relaxed) + WATCH[1];
        while self.clock.ticks() < until {
            if self.ctl().iter().any(|c| c.call.state.load(Relaxed) == 1) {
                return;
            }
            std::hint::spin_loop();
        }
        self.dev.park_timeout(d);
    }
    #[cfg(not(target_os = "linux"))]
    fn wait(&self, d: Duration) {
        self.dev.park_timeout(d);
    }

    /// Do what cores' processes ask of the devices. Returns whether there was anything.
    #[cfg(target_os = "linux")]
    fn answer_calls(&self) -> bool {
        let mut any = false;
        for c in self.ctl().iter().map(|c| &c.call) {
            if c.state.load(Acquire) != 1 {
                continue;
            }
            any = true;
            let (addr, size, v) = (c.addr.load(Relaxed), c.size.load(Relaxed), c.value.load(Relaxed));
            let r = self.devices(|soc| if size >> 8 != 0 { soc.store(addr, size as u8, v).map(|_| 0) } else { soc.load(addr, size as u8) });
            c.failed.store(r.is_err(), Relaxed);
            c.value.store(r.unwrap_or(0), Relaxed);
            c.state.store(2, Release);
            c.answer.unpark();
        }
        if any {
            self.last_call.store(self.clock.ticks(), Relaxed);
        }
        any
    }

    /// The other side: core `h` has the parent do a device access.
    #[cfg(target_os = "linux")]
    fn call(&self, h: usize, addr: u64, size: u32, v: u64) -> Result<u64, BusError> {
        let c = &self.ctl()[h].call;
        c.addr.store(addr, Relaxed);
        c.size.store(size, Relaxed);
        c.value.store(v, Relaxed);
        c.state.store(1, Release);
        self.kick_device();
        // The parent is often awake already and quick.
        let until = self.clock.ticks() + WATCH[0];
        while c.state.load(Acquire) != 2 && self.clock.ticks() < until {
            std::hint::spin_loop();
        }
        while c.state.load(Acquire) != 2 {
            if self.quit.load(SeqCst) {
                return Err(BusError); // nobody will answer
            }
            c.answer.park_timeout(Duration::from_millis(20));
        }
        c.state.store(0, Relaxed);
        if c.failed.load(Relaxed) { Err(BusError) } else { Ok(c.value.load(Relaxed)) }
    }

    pub(crate) fn retired(&self) -> u64 {
        self.ctl().iter().map(|c| c.retired.load(Relaxed)).sum()
    }

    /// All cores' totals, as each last published them.
    pub(crate) fn totals(&self) -> (Stats, (usize, usize, usize)) {
        let [jit_entries, jit_instr, decodes, flushes, tlb_misses, exceptions, interrupts, live, compiled, bytes] =
            std::array::from_fn(|i| self.ctl().iter().map(|c| c.totals[i].load(Relaxed)).sum::<u64>());
        (Stats { jit_entries, jit_instr, decodes, flushes, tlb_misses, exceptions, interrupts }, (live as usize, compiled as usize, bytes as usize))
    }

    fn all_parked(&self) -> bool {
        self.ctl().iter().filter(|c| c.running.load(SeqCst)).all(|c| c.parked.load(SeqCst))
    }
}

/// The bus one core sees: RAM straight, devices under the lock.
pub struct CoreBus {
    sh: Arc<SharedSeg>,
    ram: *mut u8,
    ram_len: usize,
    h: usize,
    /// The level of the timer's line as the interrupt controller has it.
    ppi: bool,
    /// What the next DSB waits for: a core, the count it must have served, the address space concerned.
    waits: Vec<(usize, u32, Option<u16>)>,
    /// `asked` when requests were last handed to our CPU by `sync` or `enter`: served by the next call.
    serving: u32,
}

unsafe impl Send for CoreBus {}

impl CoreBus {
    fn off(&self, addr: u64, size: u8) -> Option<usize> {
        let o = addr.checked_sub(RAM_BASE)? as usize;
        (o.checked_add(size as usize)? <= self.ram_len).then_some(o)
    }

    /// A load (`v` none) or store outside RAM.
    fn mmio(&mut self, addr: u64, size: u8, v: Option<u64>) -> Result<u64, BusError> {
        #[cfg(target_os = "linux")]
        {
            if let Some(r) = self.sh.gic(|soc| soc.gic_access(addr, size, v)) {
                return Ok(r);
            }
            self.sh.call(self.h, addr, size as u32 | (v.is_some() as u32) << 8, v.unwrap_or(0))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let r = self.sh.devices(|soc| match v {
                Some(v) => soc.store(addr, size, v).map(|_| 0),
                None => soc.load(addr, size),
            });
            if (VIRTIO_BASE..VSOCK_BASE + VIRTIO_SIZE).contains(&addr) {
                self.sh.kick_device();
            }
            r
        }
    }

    /// Requests from other cores. They count as served when this is called again.
    fn requests(&mut self) -> Vec<[u64; 2]> {
        let c = &self.sh.ctl()[self.h];
        if c.done.load(Relaxed) != self.serving {
            c.done.store(self.serving, SeqCst);
        }
        if c.asked.load(SeqCst) == self.serving {
            return Vec::new();
        }
        let mut q = c.queue.lock();
        self.serving = c.asked.load(SeqCst); // changes with the queue
        let n = std::mem::take(&mut q.n);
        q.ops[..n].to_vec()
    }
}

impl Bus for CoreBus {
    #[inline(always)]
    fn shared(&self) -> bool {
        true
    }

    fn ram(&mut self) -> (*mut u8, usize, u64) {
        (self.ram, self.ram_len, RAM_BASE)
    }

    fn load(&mut self, addr: u64, size: u8) -> Result<u64, BusError> {
        if addr >= RAM_BASE {
            let o = self.off(addr, size).ok_or(BusError)?;
            let p = unsafe { self.ram.add(o) };
            return Ok(unsafe {
                match size {
                    1 => p.read() as u64,
                    2 => (p as *const u16).read_unaligned() as u64,
                    4 => (p as *const u32).read_unaligned() as u64,
                    _ => (p as *const u64).read_unaligned(),
                }
            });
        }
        self.mmio(addr, size, None)
    }

    fn store(&mut self, addr: u64, size: u8, v: u64) -> Result<(), BusError> {
        if addr >= RAM_BASE {
            let o = self.off(addr, size).ok_or(BusError)?;
            let p = unsafe { self.ram.add(o) };
            unsafe {
                match size {
                    1 => p.write(v as u8),
                    2 => (p as *mut u16).write_unaligned(v as u16),
                    4 => (p as *mut u32).write_unaligned(v as u32),
                    _ => (p as *mut u64).write_unaligned(v),
                }
            }
            return Ok(());
        }
        self.mmio(addr, size, Some(v)).map(|_| ())
    }

    fn gic_read(&mut self, core: usize, reg: Gic) -> u64 {
        self.sh.gic(|s| s.gic.reg_read(core, reg))
    }
    fn gic_write(&mut self, core: usize, reg: Gic, v: u64) {
        self.sh.gic(|s| s.gic.reg_write(core, reg, v))
    }
    fn set_ppi(&mut self, core: usize, irq: u32, level: bool) {
        if level != self.ppi {
            self.ppi = level;
            self.sh.gic(|s| s.gic.set_ppi(core, irq as usize, level));
        }
    }
    fn irq_line(&mut self, core: usize) -> bool {
        self.sh.ctl()[core].irq.load(SeqCst)
    }

    fn broadcast(&mut self, core: usize, op: [u64; 2], asid: Option<u16>) {
        for (t, c) in self.sh.ctl().iter().enumerate().filter(|(t, _)| *t != core) {
            let n = {
                let mut q = c.queue.lock();
                q.push(op);
                c.asked.fetch_add(1, SeqCst) + 1
            };
            match self.waits.iter_mut().find(|w| w.0 == t) {
                Some(w) => {
                    w.1 = n;
                    if w.2 != asid {
                        w.2 = None;
                    }
                }
                None => self.waits.push((t, n, asid)),
            }
        }
    }

    fn enter(&mut self, core: usize, asid: u16) -> Vec<[u64; 2]> {
        // In this order: whoever broadcasts after looking at `asid` sees the new one and waits.
        self.sh.ctl()[core].asid.store(asid as u32, SeqCst);
        self.requests()
    }

    fn sync(&mut self, _core: usize) -> Option<Vec<[u64; 2]>> {
        if self.waits.is_empty() {
            return None;
        }
        let sh = self.sh.clone();
        self.waits.retain(|&(t, n, asid)| {
            let c = &sh.ctl()[t];
            (c.done.load(SeqCst).wrapping_sub(n) as i32) < 0
                && c.running.load(SeqCst)
                && !c.parked.load(SeqCst)
                && asid.is_none_or(|a| c.asid.load(SeqCst) == a as u32)
        });
        if self.waits.is_empty() || sh.quit.load(SeqCst) || sh.stopped().is_some() {
            self.waits.clear();
            return None;
        }
        #[cfg(not(target_family = "wasm"))]
        std::thread::yield_now();
        #[cfg(target_family = "wasm")]
        std::hint::spin_loop();
        // Serve our own meanwhile: two cores waiting for each other must not deadlock.
        Some(self.requests())
    }
}

/// What a PSCI call on a core's own thread can reach.
struct MtEnv<'a> {
    sh: &'a Shared,
    h: usize,
}

impl PsciEnv for MtEnv<'_> {
    fn cores(&self) -> usize {
        self.sh.ctl().len()
    }
    fn core_on(&self, core: usize) -> bool {
        self.sh.ctl()[core].running.load(SeqCst)
    }
    fn start(&mut self, core: usize, pc: u64, x0: u64) {
        let c = &self.sh.ctl()[core];
        *c.start.lock() = Some((pc, x0));
        c.running.store(true, SeqCst);
        self.sh.wake(core);
    }
    fn stop_self(&mut self) {
        self.sh.ctl()[self.h].running.store(false, SeqCst);
    }
    fn shutdown(&mut self, stop: Stop) {
        self.sh.set_stop(stop);
    }
}

fn serve(cpu: &mut Cpu<CoreBus>) {
    loop {
        let ops = cpu.bus.requests();
        if ops.is_empty() {
            return;
        }
        ops.into_iter().for_each(|op| cpu.remote(op));
    }
}

/// Instructions a core runs between looks at the host's clock (wasm): a millisecond or so. Between them it goes by its instructions,
/// since reading that clock can take as long as running a slice.
const READ: u64 = 1 << 18;

/// How a core knows the time.
struct Watch {
    pace: Pace,
    /// Instructions retired when it last looked at the host's clock.
    read: u64,
}

impl Watch {
    /// Tell the CPU the time, and with it whether its timer or anything else interrupts. `ran`: it has not slept since the last time.
    fn refresh(&mut self, sh: &Shared, cpu: &mut Cpu<CoreBus>, ran: bool) {
        let count = cpu.h.retired();
        if !cfg!(target_family = "wasm") {
            cpu.set_time(sh.now());
        } else if ran && count - self.read < READ {
            // By its own count, not the latest time anyone was told: adding to that, the cores would drive each other ahead.
            cpu.set_time(self.pace.now(count));
        } else {
            let host = sh.host();
            if ran {
                self.pace.after(count, host);
            }
            self.pace.before(count, host);
            self.read = count;
            cpu.pace = self.pace.pace;
            cpu.set_time(self.pace.ticks);
        }
    }
}

/// Sleep until an interrupt is signalled.
fn park(sh: &Shared, h: usize, cpu: &mut Cpu<CoreBus>, watch: &mut Watch) {
    let c = &sh.ctl()[h];
    c.parked.store(true, SeqCst);
    loop {
        serve(cpu);
        watch.refresh(sh, cpu, false);
        if cpu.h.irq || sh.stopped().is_some() || sh.quit.load(SeqCst) || !c.running.load(SeqCst) {
            break;
        }
        let now = sh.now();
        let wake = cpu.h.timer_deadline().map_or(u64::MAX, |t| t.max(now));
        c.wake_at.store(wake, SeqCst);
        let most = Duration::from_millis(20);
        c.parker.park_timeout(if wake == u64::MAX { most } else { Duration::from_nanos((wake - now).saturating_mul(100)).min(most) });
    }
    c.wake_at.store(u64::MAX, SeqCst);
    c.parked.store(false, SeqCst);
    // Whoever saw us asleep did not wait.
    serve(cpu);
}

/// One core's thread of control: its CPU, and the loop body that runs it a slice at a time.
pub struct CoreRunner {
    sh: Arc<SharedSeg>,
    h: usize,
    cpu: Cpu<CoreBus>,
    watch: Watch,
    slices: u32,
}

impl CoreRunner {
    /// Make the CPU for core `h`, taking its starting state (core 0: the machine's, as booted).
    pub fn new(sh: Arc<SharedSeg>, h: usize) -> Self {
        let (ram, ram_len) = {
            let soc = unsafe { &mut *{ sh.soc } };
            (soc.ram.as_mut_ptr(), soc.ram.len())
        };
        let mut cpu = Cpu::new(CoreBus { sh: sh.clone(), ram, ram_len, h, ppi: false, waits: Vec::new(), serving: 0 });
        let clock = sh.clone();
        cpu.clock = Some(Box::new(move |counted| if cfg!(target_family = "wasm") { clock.told(counted) } else { clock.now() }));
        if let Some(mut core) = sh.boot.lock().get_mut(h).and_then(|s| s.take()) {
            cpu.swap_core(&mut core);
        }
        let watch = Watch { pace: Pace::new(sh.base_ticks, sh.ipt).on(), read: 0 };
        let mut core = Self { sh, h, cpu, watch, slices: 0 };
        core.watch.refresh(&core.sh, &mut core.cpu, false);
        core
    }

    /// Make this core's totals readable by the device thread. The block cache has to be scanned, so not every time.
    fn publish(&mut self) {
        let s = self.cpu.stats;
        let to = &self.sh.ctl()[self.h].totals;
        for (to, v) in to.iter().zip([s.jit_entries, s.jit_instr, s.decodes, s.flushes, s.tlb_misses, s.exceptions, s.interrupts]) {
            to.store(v, Relaxed);
        }
        if self.slices % SCAN == 0 {
            let (live, compiled, bytes) = self.cpu.block_cache_usage();
            for (to, v) in to[7..].iter().zip([live, compiled, bytes]) {
                to.store(v as u64, Relaxed);
            }
        }
        self.slices = self.slices.wrapping_add(1);
    }

    /// Compiled code (wasm): see `Cpu::jit_enable`.
    pub fn jit_enable(&mut self, base: usize, chain: bool) {
        self.cpu.jit_enable(base);
        self.cpu.jit_set_chain(chain);
    }

    pub fn jit_outbox(&mut self) -> &[u8] {
        self.cpu.jit_outbox()
    }

    pub fn jit_ack(&mut self) {
        self.cpu.jit_ack();
    }

    pub fn jit_set_threshold(&mut self, n: u16) {
        self.cpu.jit_set_threshold(n);
    }

    /// The CPU's address, as compiled code is handed it.
    pub fn cpu_ptr(&mut self) -> u64 {
        &mut self.cpu as *mut Cpu<CoreBus> as usize as u64
    }

    /// Instructions this core has retired.
    pub fn instret(&self) -> u64 {
        self.cpu.h.retired()
    }

    /// Run for about one slice, or wait if the core is stopped or asleep. False: the machine is going away.
    pub fn slice(&mut self) -> bool {
        let (sh, h) = (&**self.sh.clone(), self.h);
        let cpu = &mut self.cpu;
        let c = &sh.ctl()[h];
        if sh.quit.load(SeqCst) || sh.stopped().is_some() {
            return false;
        }
        serve(cpu);
        if !c.running.load(SeqCst) {
            c.parker.park_timeout(Duration::from_millis(20));
            return true;
        }
        if let Some((pc, x0)) = c.start.lock().take() {
            serve(cpu);
            cpu.reset(pc, x0);
            self.watch.refresh(sh, cpu, false);
        }
        self.watch.refresh(sh, cpu, true);
        let did = cpu.run(sh.slice);
        if cpu.host_call {
            cpu.host_call = false;
            let x = std::array::from_fn(|i| cpu.h.x[i]);
            cpu.h.x[0] = if sh.psci { psci::call(&mut MtEnv { sh, h }, x) } else { u64::MAX };
        }
        c.retired.fetch_add(did, Relaxed);
        self.publish();
        let cpu = &mut self.cpu;
        if cpu.h.wfi {
            cpu.h.wfi = false;
            if cpu.h.retired() - self.watch.read >= READ / 8 {
                // How fast it went.
                self.watch.pace.after(cpu.h.retired(), sh.host());
            }
            park(sh, h, cpu, &mut self.watch);
        }
        true
    }
}

/// The running cores.
pub(crate) struct Mt {
    pub sh: Arc<SharedSeg>,
    /// The cores' processes, until they have ended.
    #[cfg(target_os = "linux")]
    pids: Vec<i32>,
}

impl Drop for Mt {
    fn drop(&mut self) {
        self.sh.quit.store(true, SeqCst);
        for h in 0..self.sh.ctl().len() {
            self.sh.wake(h);
        }
        #[cfg(target_os = "linux")]
        for p in self.pids.drain(..) {
            crate::share::ended(p, true);
        }
    }
}

impl Machine {
    /// What the cores share, built from the machine as it stands (booted, not yet running):
    /// core 0's state moves out of `self.cpu` into `boot`.
    pub(crate) fn build_shared(&mut self) -> Arc<SharedSeg> {
        self.switch_to(0);
        let mut h0 = Core::new(0);
        self.cpu.swap_core(&mut h0);
        let n = self.slots.len();
        let base_ticks = self.now();
        let soc: *mut Soc = &mut self.cpu.bus;
        let all = std::array::from_fn(|h| CoreCtl {
            running: AtomicBool::new(h == 0),
            parked: AtomicBool::new(false),
            wake_at: AtomicU64::new(u64::MAX),
            irq: AtomicBool::new(false),
            asid: AtomicU32::new(0),
            start: Lock::new(None),
            queue: Lock::new(Queue { n: 0, ops: [[0; 2]; 128] }),
            asked: AtomicU32::new(0),
            done: AtomicU32::new(0),
            #[cfg(target_os = "linux")]
            call: Call::default(),
            parker: Parker::default(),
            retired: AtomicU64::new(0),
            totals: Default::default(),
        });
        let mut boot: Vec<Option<Core>> = (1..n).map(|h| Some(Core::new(h))).collect();
        boot.insert(0, Some(h0));
        let shared = Shared {
            soc,
            lock: Lock::new(()),
            all,
            cores: n,
            #[cfg(target_os = "linux")]
            last_call: AtomicU64::new(0),
            clock: Clock::new(),
            base_ticks,
            skipped: AtomicU64::new(0),
            latest: AtomicU64::new(0),
            ipt: self.cfg.instr_per_tick,
            psci: self.cfg.firmware,
            slice: std::env::var("SUBIMAGO_SLICE").ok().and_then(|v| v.parse().ok()).unwrap_or(SLICE),
            stop: Lock::new(None),
            quit: AtomicBool::new(false),
            dev: Parker::default(),
            boot: Lock::new(boot),
        };
        Arc::new(Seg::new(shared, cfg!(target_os = "linux")))
    }

    /// Fork a process per core (once).
    #[cfg(target_os = "linux")]
    pub(crate) fn ensure_cores(&mut self) {
        if self.mt.is_some() {
            return;
        }
        let sh = self.build_shared();
        let mut pids = Vec::new();
        for h in 0..sh.ctl().len() {
            let name = std::ffi::CString::new(format!("cpu{h}")).unwrap();
            let core = || {
                let mut r = CoreRunner::new(sh.clone(), h);
                while r.slice() {}
            };
            pids.push(crate::share::spawn_process(&name, core).expect("fork a core"));
        }
        self.mt = Some(Mt { sh, pids });
    }

    /// Wasm: the Workers are started by the embedder (`sm_mt_core_*`), after `sm_mt_prepare`.
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn ensure_cores(&mut self) {
        assert!(self.mt.is_some(), "cores that run at once need Linux, or sm_mt_prepare");
    }

    /// Wasm: build what the cores share and let the embedder start them.
    #[cfg(target_family = "wasm")]
    pub fn mt_prepare(&mut self) -> usize {
        let sh = self.build_shared();
        let n = sh.ctl().len();
        self.mt = Some(Mt { sh });
        n
    }

    /// The shared state, for a core's Worker to attach to.
    #[cfg(target_family = "wasm")]
    pub fn mt_shared(&self) -> Option<Arc<SharedSeg>> {
        self.mt.as_ref().map(|m| m.sh.clone())
    }

    pub(crate) fn run_mt(&mut self, budget: u64) -> Stop {
        self.ensure_cores();
        let sh = self.mt.as_ref().unwrap().sh.clone();
        #[cfg(target_os = "linux")]
        self.mt.as_mut().unwrap().pids.retain(|p| match crate::share::ended(*p, false) {
            None => true,
            Some(well) => {
                if !well {
                    sh.set_stop(Stop::Exit(101)); // a core crashed or was killed
                }
                false
            }
        });
        let began = sh.now();
        let start = sh.retired();
        let mut quiet = 0;
        loop {
            #[cfg(target_os = "linux")]
            sh.answer_calls();
            let (output, requests, parked_for_fetch) = {
                let _g = sh.lock.lock();
                let now = sh.now();
                let soc = &mut self.cpu.bus;
                soc.service(now);
                sh.sync_lines(soc);
                if let Some(code) = soc.exit {
                    return Stop::Exit(code);
                }
                let requests = soc.net.as_ref().is_some_and(|n| n.gateway.has_commands()) || soc.vsock.as_ref().is_some_and(|v| v.has_frames());
                (soc.uart.has_output(), requests, soc.virtio.as_ref().is_some_and(|v| v.parked()))
            };
            if let Some(s) = sh.stopped() {
                self.stop = Some(s);
                return s;
            }
            // Things the embedder has to act on come first: console bytes to show, requests to carry out.
            if parked_for_fetch {
                return Stop::Fetch;
            }
            if output || requests || sh.retired() - start >= budget || sh.now() - began >= 5_000 * TICKS_PER_US {
                return Stop::Budget;
            }
            // While every core sleeps there is nothing to run, but a core that was just woken has not
            // cleared its flag yet, so only a quiet spell counts. Timers are the cores' own business:
            // wait here for them (and for device kicks) instead of handing the wait to the embedder,
            // which cannot serve the devices while it waits.
            quiet = if sh.all_parked() { quiet + 1 } else { 0 };
            let mut wait = Duration::from_micros(300);
            if quiet >= 3 {
                let now = sh.now();
                let mut wake = sh.ctl().iter().filter(|c| c.running.load(SeqCst)).map(|c| c.wake_at.load(SeqCst)).min().unwrap_or(u64::MAX);
                if let Some(t) = self.cpu.bus.net.as_ref().and_then(|n| n.gateway.deadline()).map(|us| us * TICKS_PER_US) {
                    wake = wake.min(t);
                }
                if wake == u64::MAX && !self.net_waiting() {
                    return Stop::Idle;
                }
                if wake != u64::MAX {
                    // The cores wake by themselves; a browser's Worker has other things to do until then.
                    #[cfg(target_family = "wasm")]
                    if wake > now {
                        if self.cfg.fast_forward && !self.net_waiting() {
                            sh.skipped.fetch_add(wake - now, SeqCst);
                            continue;
                        }
                        return Stop::Sleep(wake - now);
                    }
                    wait = Duration::from_nanos(wake.saturating_sub(now).saturating_mul(100)).clamp(Duration::from_micros(100), Duration::from_millis(2));
                } else {
                    wait = Duration::from_millis(1);
                }
            }
            sh.wait(wait);
        }
    }

    /// Run `f` with the devices locked and the cores told about whatever it changed.
    pub(crate) fn with_devices<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let Some(sh) = self.mt.as_ref().map(|m| m.sh.clone()) else { return f(self) };
        let g = sh.lock.lock();
        let r = f(self);
        sh.sync_lines(&mut self.cpu.bus);
        drop(g);
        r
    }
}
