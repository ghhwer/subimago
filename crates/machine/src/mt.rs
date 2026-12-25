//! Harts on threads of their own: real parallelism. Native builds use OS threads and the host
//! clock; wasm builds with shared memory (`+atomics`) run each hart in a Worker that calls the
//! `sm_mt_*` exports (crates/web), and keep time by instructions retired. The thread that calls
//! [`Machine::run`] stays the "device thread": it services the
//! virtio devices and the network, feeds interrupt lines to the harts, and returns to its caller
//! whenever there is something for the embedder to do.
//!
//! What is shared: guest RAM (read and written in place, as hardware would; atomics and LR/SC go
//! through [`Bus::cas`]), and the devices, which sit behind one lock. Everything else belongs to
//! a hart: registers, CSRs, TLB, decoded blocks and compiled code. So remote fences are requests
//! the target hart serves at its next turn, and interrupts reach a hart as atomic flags it folds
//! into `mip` itself.
//!
//! Not deterministic: this mode is for speed, the interleaved mode (the default) is for tests.

// A wasm build without shared memory cannot start harts; it carries this code unused.
#![cfg_attr(all(target_family = "wasm", not(target_feature = "atomics")), allow(dead_code))]

use crate::machine::{supervisor_csrs, Machine, Stop, TIMEBASE_HZ};
use crate::sbi::{sbi_call, SbiEnv};
use crate::soc::{Soc, NET_BASE, NET_IRQ, RAM_BASE, UART_IRQ, VIRTIO_BASE, VIRTIO_IRQ, VIRTIO_SIZE};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering::*};
use std::sync::{Arc, Mutex};
#[cfg(not(target_family = "wasm"))]
use std::thread::{self, JoinHandle};
use std::time::Duration;
#[cfg(not(target_family = "wasm"))]
use std::time::Instant;
use subimago_core::csr::Csr;
use subimago_core::{Bus, BusError, Cpu, Hart, Prv, Stats};

const SSIP: u64 = 1 << 1;
const MSIP: u64 = 1 << 3;
const STIP: u64 = 1 << 5;
const MTIP: u64 = 1 << 7;
const SEIP: u64 = 1 << 9;
const MEIP: u64 = 1 << 11;
const TICKS_PER_US: u64 = TIMEBASE_HZ as u64 / 1_000_000;

/// Instructions a hart runs between looking at its interrupt flags and fence requests (each exit
/// from a chain of blocks or a compiled loop costs speed; a long slice delays interrupts).
const SLICE: u64 = 8192;

/// Slices between looks at how full a hart's block cache is: a few times a second at full speed.
const SCAN: u32 = 2048;

/// Guest time from the host. Reading the OS clock can cost microseconds (some hosts have only a
/// slow clock source), and a hart looks at it every slice, so on x86-64 the time-stamp counter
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

/// Sleep until woken or a timeout, without losing a wake that comes first (like `thread::park`).
#[cfg(not(target_family = "wasm"))]
#[derive(Default)]
struct Parker {
    woken: Mutex<bool>,
    cv: std::sync::Condvar,
}

#[cfg(not(target_family = "wasm"))]
impl Parker {
    fn park_timeout(&self, d: Duration) {
        let g = self.woken.lock().unwrap();
        let mut g = self.cv.wait_timeout_while(g, d, |w| !*w).unwrap().0;
        *g = false;
    }
    fn unpark(&self) {
        *self.woken.lock().unwrap() = true;
        self.cv.notify_one();
    }
}

/// Without shared memory there is only one thread, and nothing to wait for.
#[cfg(all(target_family = "wasm", not(target_feature = "atomics")))]
#[derive(Default)]
struct Parker;

#[cfg(all(target_family = "wasm", not(target_feature = "atomics")))]
impl Parker {
    fn park_timeout(&self, _d: Duration) {}
    fn unpark(&self) {}
}

/// The same on a futex word (WebAssembly `memory.atomic.wait32` and `notify`, which a Worker may block in).
#[cfg(all(target_family = "wasm", target_feature = "atomics"))]
#[derive(Default)]
struct Parker {
    word: AtomicU32,
}

#[cfg(all(target_family = "wasm", target_feature = "atomics"))]
impl Parker {
    fn park_timeout(&self, d: Duration) {
        if self.word.swap(0, SeqCst) == 1 {
            return;
        }
        let ns = d.as_nanos().min(i64::MAX as u128) as i64;
        // Returns at once if the word is no longer 0 (a wake came in), after `ns` otherwise.
        unsafe { core::arch::wasm32::memory_atomic_wait32(self.word.as_ptr() as *mut i32, 0, ns) };
        self.word.store(0, SeqCst);
    }
    fn unpark(&self) {
        self.word.store(1, SeqCst);
        unsafe { core::arch::wasm32::memory_atomic_notify(self.word.as_ptr() as *mut i32, 1) };
    }
}

pub(crate) struct HartCtl {
    /// Started (SBI hart_start), not stopped.
    running: AtomicBool,
    /// Waiting in `wfi` for an interrupt.
    parked: AtomicBool,
    /// When a parked hart will wake by itself (`time`), or MAX.
    wake_at: AtomicU64,
    /// IPI latch: set by another hart, folded into `mip` by this one.
    ssip: AtomicBool,
    /// Copies of device state under the lock, for lock-free reading: CLINT msip and mtimecmp, and
    /// the PLIC's output lines (bit 0 MEIP, bit 1 SEIP).
    msip: AtomicBool,
    mtimecmp: AtomicU64,
    ext: AtomicU8,
    stimecmp: AtomicU64,
    start: Mutex<Option<(u64, u64)>>,
    fence_req: AtomicU32,
    fence_ack: AtomicU32,
    parker: Parker,
    retired: AtomicU64,
    /// The hart's own totals (`Stats`, then `block_cache_usage`), published for telemetry.
    totals: [AtomicU64; 10],
}

pub struct Shared {
    soc: *mut Soc,
    /// Taken for every touch of the devices.
    lock: Mutex<()>,
    ctl: Vec<HartCtl>,
    #[cfg(not(target_family = "wasm"))]
    clock: Clock,
    base_ticks: u64,
    /// Guest time that passed while every hart slept (wasm: the host's idle skipping; native: unused).
    skipped: AtomicU64,
    /// Retired instructions per `time` tick.
    #[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
    ipt: u64,
    sbi: bool,
    /// Whether the threads compile hot blocks (wasm: each hart's Worker decides, see `jit_enable`).
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    jit: bool,
    slice: u64,
    stop: Mutex<Option<Stop>>,
    quit: AtomicBool,
    dev: Parker,
    /// Hart states waiting for their threads to pick them up.
    #[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
    boot: Mutex<Vec<Option<Hart>>>,
}

unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    /// Guest time in ticks. Native: the host clock. Wasm has no clock to read (the module has
    /// no imports), so time is what the busiest hart has retired, plus idle time skipped.
    pub(crate) fn now(&self) -> u64 {
        #[cfg(not(target_family = "wasm"))]
        return self.base_ticks + self.clock.ticks();
        #[cfg(target_family = "wasm")]
        return self.base_ticks + self.ctl.iter().map(|c| c.retired.load(Relaxed)).max().unwrap_or(0) / self.ipt + self.skipped.load(Relaxed);
    }

    fn wake(&self, h: usize) {
        self.ctl[h].parker.unpark();
    }

    fn kick_device(&self) {
        self.dev.unpark();
    }

    /// Let guest time pass while nothing runs (the embedder slept, or idle time is skipped).
    #[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
    pub(crate) fn skip(&self, ticks: u64) {
        self.skipped.fetch_add(ticks, SeqCst);
    }

    fn set_stop(&self, s: Stop) {
        let mut g = self.stop.lock().unwrap();
        g.get_or_insert(s);
        drop(g);
        for h in 0..self.ctl.len() {
            self.wake(h);
        }
        self.kick_device();
    }

    fn stopped(&self) -> Option<Stop> {
        *self.stop.lock().unwrap()
    }

    /// Bring the copies in `ctl` up to date with the devices (the lock is held) and wake the harts
    /// that have something new.
    fn sync_lines(&self, soc: &mut Soc) {
        soc.plic.set_irq(UART_IRQ, soc.uart.irq());
        soc.plic.set_irq(NET_IRQ, soc.net.as_ref().is_some_and(|n| n.irq()));
        soc.plic.set_irq(VIRTIO_IRQ, soc.virtio.as_ref().is_some_and(|v| v.irq()));
        for (h, c) in self.ctl.iter().enumerate() {
            let ext = soc.plic.irq_for(2 * h) as u8 | (soc.plic.irq_for(2 * h + 1) as u8) << 1;
            let old = c.ext.swap(ext, SeqCst);
            let msip = soc.clint.msip[h];
            let old_msip = c.msip.swap(msip, SeqCst);
            c.mtimecmp.store(soc.clint.mtimecmp[h], SeqCst);
            if ext & !old != 0 || (msip && !old_msip) {
                self.wake(h);
            }
        }
    }

    pub(crate) fn retired(&self) -> u64 {
        self.ctl.iter().map(|c| c.retired.load(Relaxed)).sum()
    }

    /// All harts' totals, as each last published them.
    pub(crate) fn totals(&self) -> (Stats, (usize, usize, usize)) {
        let [jit_entries, jit_instr, decodes, flushes, tlb_misses, exceptions, interrupts, live, compiled, bytes] =
            std::array::from_fn(|i| self.ctl.iter().map(|c| c.totals[i].load(Relaxed)).sum::<u64>());
        (Stats { jit_entries, jit_instr, decodes, flushes, tlb_misses, exceptions, interrupts }, (live as usize, compiled as usize, bytes as usize))
    }

    fn all_parked(&self) -> bool {
        self.ctl.iter().filter(|c| c.running.load(SeqCst)).all(|c| c.parked.load(SeqCst))
    }
}

/// The bus one hart sees: RAM straight, devices under the lock.
pub struct HartBus {
    sh: Arc<Shared>,
    ram: *mut u8,
    ram_len: usize,
}

unsafe impl Send for HartBus {}

impl HartBus {
    fn off(&self, addr: u64, size: u8) -> Option<usize> {
        let o = addr.checked_sub(RAM_BASE)? as usize;
        (o.checked_add(size as usize)? <= self.ram_len).then_some(o)
    }

    fn mmio<R>(&mut self, addr: u64, f: impl FnOnce(&mut Soc) -> R) -> R {
        let sh = &*self.sh;
        let _g = sh.lock.lock().unwrap();
        let soc = unsafe { &mut *sh.soc };
        soc.clint.mtime = sh.now();
        let r = f(soc);
        sh.sync_lines(soc);
        if (VIRTIO_BASE..NET_BASE + VIRTIO_SIZE).contains(&addr) {
            sh.kick_device();
        }
        r
    }
}

impl Bus for HartBus {
    #[inline(always)]
    fn shared(&self) -> bool {
        true
    }

    #[inline(always)]
    fn ram(&mut self) -> Option<(&mut [u8], u64)> {
        Some((unsafe { std::slice::from_raw_parts_mut(self.ram, self.ram_len) }, RAM_BASE))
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
        self.mmio(addr, |soc| soc.load(addr, size))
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
        self.mmio(addr, |soc| soc.store(addr, size, v))
    }

    fn cas(&mut self, addr: u64, size: u8, old: u64, new: u64) -> Result<Result<(), u64>, BusError> {
        if addr < RAM_BASE || size < 4 {
            let cur = self.load(addr, size)?;
            if cur != old {
                return Ok(Err(cur));
            }
            self.store(addr, size, new)?;
            return Ok(Ok(()));
        }
        let o = self.off(addr, size).ok_or(BusError)?;
        let p = unsafe { self.ram.add(o) };
        // The guest checked alignment (AMOs and LR/SC trap if misaligned).
        Ok(unsafe {
            if size == 4 {
                AtomicU32::from_ptr(p as *mut u32).compare_exchange(old as u32, new as u32, SeqCst, SeqCst).map(|_| ()).map_err(|c| c as u64)
            } else {
                AtomicU64::from_ptr(p as *mut u64).compare_exchange(old, new, SeqCst, SeqCst).map(|_| ()).map_err(|c| c)
            }
        })
    }
}

/// What an SBI call on a hart's own thread can reach.
struct MtEnv<'a> {
    sh: &'a Shared,
    cpu: &'a mut Cpu<HartBus>,
    h: usize,
}

impl MtEnv<'_> {
    fn soc<R>(&mut self, f: impl FnOnce(&mut Soc) -> R) -> R {
        let _g = self.sh.lock.lock().unwrap();
        let soc = unsafe { &mut *self.sh.soc };
        let r = f(soc);
        self.sh.sync_lines(soc);
        r
    }
}

impl SbiEnv for MtEnv<'_> {
    fn hart(&self) -> usize {
        self.h
    }
    fn harts(&self) -> usize {
        self.sh.ctl.len()
    }
    fn set_timer(&mut self, deadline: u64) {
        self.sh.ctl[self.h].stimecmp.store(deadline, SeqCst);
    }
    fn console_put(&mut self, b: u8) {
        self.soc(|s| s.uart.write_tx(b));
        self.sh.kick_device();
    }
    fn console_get(&mut self) -> Option<u8> {
        self.soc(|s| s.uart.pop_rx())
    }
    fn send_ipi(&mut self, targets: &[usize]) {
        for &t in targets {
            if t == self.h {
                self.cpu.csr.mip |= SSIP;
            } else {
                self.sh.ctl[t].ssip.store(true, SeqCst);
                self.sh.wake(t);
            }
        }
    }
    fn clear_ipi(&mut self) {
        self.cpu.csr.mip &= !SSIP;
        self.sh.ctl[self.h].ssip.store(false, SeqCst);
    }
    fn local_fence(&mut self) {
        self.cpu.flush_tlb();
    }
    fn remote_fence(&mut self, targets: &[usize]) {
        let mut waiting = Vec::new();
        for &t in targets {
            let c = &self.sh.ctl[t];
            if t != self.h && c.running.load(SeqCst) {
                waiting.push((t, c.fence_req.fetch_add(1, SeqCst) + 1));
                self.sh.wake(t);
            }
        }
        for (t, req) in waiting {
            let c = &self.sh.ctl[t];
            // Serve our own requests meanwhile: two harts fencing each other must not deadlock.
            while (c.fence_ack.load(SeqCst).wrapping_sub(req) as i32) < 0 && c.running.load(SeqCst) && self.sh.stopped().is_none() {
                serve_fence(self.sh, self.h, self.cpu);
                #[cfg(not(target_family = "wasm"))]
                thread::yield_now();
                #[cfg(target_family = "wasm")]
                std::hint::spin_loop();
            }
        }
    }
    fn hart_start(&mut self, h: usize, pc: u64, opaque: u64) {
        let c = &self.sh.ctl[h];
        *c.start.lock().unwrap() = Some((pc, opaque));
        c.running.store(true, SeqCst);
        self.sh.wake(h);
    }
    fn hart_stop(&mut self) -> bool {
        if self.sh.ctl.len() == 1 {
            return false;
        }
        self.sh.ctl[self.h].running.store(false, SeqCst);
        true
    }
    fn hart_running(&self, h: usize) -> bool {
        self.sh.ctl[h].running.load(SeqCst)
    }
    fn shutdown(&mut self, stop: Stop) {
        self.sh.set_stop(stop);
    }
    fn ram_read(&mut self, addr: u64, len: u64) -> Option<Vec<u8>> {
        let (ram, _) = self.cpu.bus.ram()?;
        let o = addr.checked_sub(RAM_BASE)? as usize;
        ram.get(o..o.checked_add(len as usize)?).map(|s| s.to_vec())
    }
    fn ram_write(&mut self, addr: u64, bytes: &[u8]) -> bool {
        let Some((ram, _)) = self.cpu.bus.ram() else { return false };
        let Some(o) = addr.checked_sub(RAM_BASE).map(|o| o as usize) else { return false };
        match o.checked_add(bytes.len()).and_then(|e| ram.get_mut(o..e)) {
            Some(s) => {
                s.copy_from_slice(bytes);
                true
            }
            None => false,
        }
    }
}

fn serve_fence(sh: &Shared, h: usize, cpu: &mut Cpu<HartBus>) {
    let c = &sh.ctl[h];
    let req = c.fence_req.load(SeqCst);
    if c.fence_ack.load(SeqCst) != req {
        cpu.flush_tlb();
        c.fence_ack.store(req, SeqCst);
    }
}

/// Fold this hart's share of the outside world into its `mip` and `time`.
fn refresh(sh: &Shared, h: usize, cpu: &mut Cpu<HartBus>) {
    let c = &sh.ctl[h];
    let now = sh.now();
    cpu.csr.time = now;
    let mut hw = 0;
    if now >= c.mtimecmp.load(SeqCst) {
        hw |= MTIP;
    }
    if c.msip.load(SeqCst) {
        hw |= MSIP;
    }
    let ext = c.ext.load(SeqCst);
    if ext & 1 != 0 {
        hw |= MEIP;
    }
    if ext & 2 != 0 {
        hw |= SEIP;
    }
    let mut owned = MTIP | MSIP | MEIP | SEIP;
    if sh.sbi {
        owned |= STIP;
        if now >= c.stimecmp.load(SeqCst) {
            hw |= STIP;
        }
    }
    cpu.csr.mip = (cpu.csr.mip & !owned) | hw;
    if c.ssip.swap(false, SeqCst) {
        cpu.csr.mip |= SSIP;
    }
}

/// Sleep until something this hart could take is pending.
fn park(sh: &Shared, h: usize, cpu: &mut Cpu<HartBus>) {
    let c = &sh.ctl[h];
    c.parked.store(true, SeqCst);
    loop {
        serve_fence(sh, h, cpu);
        refresh(sh, h, cpu);
        if cpu.csr.mip & cpu.csr.mie != 0 || sh.stopped().is_some() || sh.quit.load(SeqCst) || !c.running.load(SeqCst) {
            break;
        }
        let now = sh.now();
        let mut wake = u64::MAX;
        for (t, bit) in [(c.mtimecmp.load(SeqCst), MTIP), (c.stimecmp.load(SeqCst), STIP)] {
            if cpu.csr.mie & bit != 0 && t != u64::MAX && t > now {
                wake = wake.min(t);
            }
        }
        c.wake_at.store(wake, SeqCst);
        let dur = if wake == u64::MAX { Duration::from_millis(20) } else { Duration::from_nanos((wake - now).saturating_mul(100)).min(Duration::from_millis(20)) };
        c.parker.park_timeout(dur);
    }
    c.wake_at.store(u64::MAX, SeqCst);
    c.parked.store(false, SeqCst);
}

/// One hart's thread of control: its CPU, and the loop body that runs it a slice at a time.
pub struct HartRunner {
    sh: Arc<Shared>,
    h: usize,
    cpu: Cpu<HartBus>,
    slices: u32,
}

impl HartRunner {
    /// Make the CPU for hart `h`, taking its starting state (hart 0: the machine's, as booted).
    pub fn new(sh: Arc<Shared>, h: usize) -> Self {
        let (ram, ram_len) = {
            let soc = unsafe { &mut *sh.soc };
            (soc.ram.as_mut_ptr(), soc.ram.len())
        };
        let mut cpu = Cpu::new(HartBus { sh: sh.clone(), ram, ram_len }, RAM_BASE);
        cpu.sbi_intercept = sh.sbi;
        if let Some(mut hart) = sh.boot.lock().unwrap().get_mut(h).and_then(|s| s.take()) {
            cpu.swap_hart(&mut hart);
        }
        Self { sh, h, cpu, slices: 0 }
    }

    /// Make this hart's totals readable by the device thread. The block cache has to be scanned, so not every time.
    fn publish(&mut self) {
        let s = self.cpu.stats;
        let to = &self.sh.ctl[self.h].totals;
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

    pub fn jit_outbox(&self) -> &[u8] {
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
        &mut self.cpu as *mut Cpu<HartBus> as usize as u64
    }

    /// Instructions this hart has retired.
    pub fn instret(&self) -> u64 {
        self.cpu.csr.instret
    }

    /// Run for about one slice, or wait if the hart is stopped or asleep. False: the machine is going away.
    pub fn slice(&mut self) -> bool {
        let (sh, h) = (&*self.sh.clone(), self.h);
        let cpu = &mut self.cpu;
        let c = &sh.ctl[h];
        if sh.quit.load(SeqCst) || sh.stopped().is_some() {
            return false;
        }
        if !c.running.load(SeqCst) {
            c.parker.park_timeout(Duration::from_millis(20));
            return true;
        }
        if let Some((pc, opaque)) = c.start.lock().unwrap().take() {
            cpu.regs = [0; 33];
            cpu.fregs = [0; 32];
            cpu.csr = Csr { hartid: h as u64, ..Csr::default() };
            cpu.flush_tlb_local();
            cpu.pc = pc;
            cpu.prv = Prv::S;
            cpu.regs[10] = h as u64;
            cpu.regs[11] = opaque;
            supervisor_csrs(&mut cpu.csr);
            c.stimecmp.store(u64::MAX, SeqCst);
            c.ssip.store(false, SeqCst);
        }
        serve_fence(sh, h, cpu);
        refresh(sh, h, cpu);
        let slice = sh.slice;
        let mut done = 0;
        while done < slice {
            done += cpu.step_block(slice - done);
            if cpu.host_call {
                cpu.host_call = false;
                let regs = cpu.regs;
                let (err, val, legacy) = sbi_call(&mut MtEnv { sh, cpu, h }, &regs);
                cpu.regs[10] = err as u64;
                if !legacy {
                    cpu.regs[11] = val;
                }
                break;
            }
            if cpu.wfi || !c.running.load(SeqCst) {
                break;
            }
        }
        // Between LR and SC another hart's turn is not the problem here (the bus compares values),
        // so there is nothing to finish before looking at the outside world.
        c.retired.fetch_add(done, Relaxed);
        self.publish();
        let cpu = &mut self.cpu;
        if cpu.wfi {
            cpu.wfi = false;
            refresh(sh, h, cpu);
            if cpu.csr.mip & cpu.csr.mie == 0 {
                park(sh, h, cpu);
            }
        }
        true
    }
}

#[cfg(not(target_family = "wasm"))]
struct SendRunner(HartRunner);
#[cfg(not(target_family = "wasm"))]
unsafe impl Send for SendRunner {} // compiled code and block caches are only ever used by the thread that owns the hart

/// The running threads.
pub(crate) struct Mt {
    pub sh: Arc<Shared>,
    #[cfg(not(target_family = "wasm"))]
    joins: Vec<JoinHandle<()>>,
}

impl Drop for Mt {
    fn drop(&mut self) {
        self.sh.quit.store(true, SeqCst);
        for h in 0..self.sh.ctl.len() {
            self.sh.wake(h);
        }
        #[cfg(not(target_family = "wasm"))]
        for j in self.joins.drain(..) {
            let _ = j.join();
        }
    }
}

impl Machine {
    /// What the hart threads share, built from the machine as it stands (booted, not yet running):
    /// hart 0's state moves out of `self.cpu` into `boot`.
    pub(crate) fn build_shared(&mut self) -> Arc<Shared> {
        self.switch_to(0);
        let mut h0 = Hart::new(0);
        self.cpu.swap_hart(&mut h0);
        let n = self.slots.len();
        let base_ticks = self.now();
        let soc: *mut Soc = &mut self.cpu.bus;
        let ctl = (0..n)
            .map(|h| HartCtl {
                running: AtomicBool::new(h == 0),
                parked: AtomicBool::new(false),
                wake_at: AtomicU64::new(u64::MAX),
                ssip: AtomicBool::new(false),
                msip: AtomicBool::new(false),
                mtimecmp: AtomicU64::new(u64::MAX),
                ext: AtomicU8::new(0),
                stimecmp: AtomicU64::new(self.slots[h].stimecmp),
                start: Mutex::new(None),
                fence_req: AtomicU32::new(0),
                fence_ack: AtomicU32::new(0),
                parker: Parker::default(),
                retired: AtomicU64::new(0),
                totals: Default::default(),
            })
            .collect();
        let mut boot: Vec<Option<Hart>> = (1..n).map(|h| Some(Hart::new(h as u64))).collect();
        boot.insert(0, Some(h0));
        Arc::new(Shared {
            soc,
            lock: Mutex::new(()),
            ctl,
            #[cfg(not(target_family = "wasm"))]
            clock: Clock::new(),
            base_ticks,
            skipped: AtomicU64::new(0),
            ipt: self.cfg.instr_per_tick,
            sbi: self.cfg.sbi,
            jit: self.cpu.jit_enabled(),
            slice: std::env::var("SUBIMAGO_SLICE").ok().and_then(|v| v.parse().ok()).unwrap_or(SLICE),
            stop: Mutex::new(None),
            quit: AtomicBool::new(false),
            dev: Parker::default(),
            boot: Mutex::new(boot),
        })
    }

    /// Start a thread per hart (once).
    #[cfg(not(target_family = "wasm"))]
    fn ensure_threads(&mut self) {
        if self.mt.is_some() {
            return;
        }
        let sh = self.build_shared();
        let mut joins = Vec::new();
        for h in 0..sh.ctl.len() {
            let mut runner = HartRunner::new(sh.clone(), h);
            if sh.jit {
                runner.cpu.jit_enable(0);
            }
            let runner = SendRunner(runner);
            joins.push(
                thread::Builder::new()
                    .name(format!("hart{h}"))
                    .stack_size(8 << 20)
                    .spawn(move || {
                        let mut r = runner;
                        while r.0.slice() {}
                    })
                    .expect("spawn hart"),
            );
        }
        self.mt = Some(Mt { sh, joins });
    }

    /// Wasm: the Workers are started by the embedder (`sm_mt_hart_*`), after `sm_mt_prepare`.
    #[cfg(target_family = "wasm")]
    fn ensure_threads(&mut self) {
        assert!(self.mt.is_some(), "harts on threads need sm_mt_prepare first");
    }

    /// Wasm: build what the harts share and let the embedder start them.
    #[cfg(target_family = "wasm")]
    pub fn mt_prepare(&mut self) -> usize {
        let sh = self.build_shared();
        let n = sh.ctl.len();
        self.mt = Some(Mt { sh });
        n
    }

    /// The shared state, for a hart's Worker to attach to.
    #[cfg(target_family = "wasm")]
    pub fn mt_shared(&self) -> Option<Arc<Shared>> {
        self.mt.as_ref().map(|m| m.sh.clone())
    }

    pub(crate) fn run_mt(&mut self, budget: u64) -> Stop {
        self.ensure_threads();
        let sh = self.mt.as_ref().unwrap().sh.clone();
        let began = sh.now();
        let start = sh.retired();
        let mut quiet = 0;
        loop {
            let (output, net, parked_for_fetch) = {
                let _g = sh.lock.lock().unwrap();
                let now = sh.now();
                let soc = &mut self.cpu.bus;
                soc.clint.mtime = now;
                soc.service_virtio(now / TIMEBASE_HZ as u64);
                soc.service_net(now / TICKS_PER_US);
                sh.sync_lines(soc);
                if let Some(code) = soc.exit {
                    return Stop::Exit(code);
                }
                (soc.uart.has_output(), soc.net.as_ref().is_some_and(|n| n.gateway.has_commands()), soc.virtio.as_ref().is_some_and(|v| v.parked()))
            };
            if let Some(s) = sh.stopped() {
                self.stop = Some(s);
                return s;
            }
            // Things the embedder has to act on come first: console bytes to show, requests to carry out.
            if parked_for_fetch {
                return Stop::Fetch;
            }
            if output || net || sh.retired() - start >= budget || sh.now() - began >= 5_000 * TICKS_PER_US {
                return Stop::Budget;
            }
            // While every hart sleeps there is nothing to run, but a hart that was just woken has not
            // cleared its flag yet, so only a quiet spell counts. Timers are the harts' own business:
            // wait here for them (and for device kicks) instead of handing the wait to the embedder,
            // which cannot serve the devices while it waits.
            quiet = if sh.all_parked() { quiet + 1 } else { 0 };
            let mut wait = Duration::from_micros(300);
            if quiet >= 3 {
                let now = sh.now();
                let mut wake = sh.ctl.iter().filter(|c| c.running.load(SeqCst)).map(|c| c.wake_at.load(SeqCst)).min().unwrap_or(u64::MAX);
                if let Some(t) = self.cpu.bus.net.as_ref().and_then(|n| n.gateway.deadline()).map(|us| us * TICKS_PER_US) {
                    wake = wake.min(t);
                }
                if wake == u64::MAX && !self.net_waiting() {
                    return Stop::Idle;
                }
                if wake != u64::MAX {
                    // Wasm keeps time by instructions, and no hart is retiring any: idle time passes by decree.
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
            sh.dev.park_timeout(wait);
        }
    }

    /// Run `f` with the devices locked and the harts told about whatever it changed.
    pub(crate) fn with_devices<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let Some(sh) = self.mt.as_ref().map(|m| m.sh.clone()) else { return f(self) };
        let g = sh.lock.lock().unwrap();
        let r = f(self);
        sh.sync_lines(&mut self.cpu.bus);
        drop(g);
        r
    }
}
