//! Harts on threads of their own (native builds): real parallelism, with guest time following the
//! host clock. The thread that calls [`Machine::run`] stays the "device thread": it services the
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

use crate::machine::{supervisor_csrs, Machine, Stop, TIMEBASE_HZ};
use crate::sbi::{sbi_call, SbiEnv};
use crate::soc::{Soc, NET_BASE, NET_IRQ, RAM_BASE, UART_IRQ, VIRTIO_BASE, VIRTIO_IRQ, VIRTIO_SIZE};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering::*};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};
use subimago_core::csr::Csr;
use subimago_core::{Bus, BusError, Cpu, Hart, Prv};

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

/// Guest time from the host. Reading the OS clock can cost microseconds (some hosts have only a
/// slow clock source), and a hart looks at it every slice, so on x86-64 the time-stamp counter
/// is calibrated once against the OS clock and read from there.
struct Clock {
    t0: Instant,
    #[cfg(target_arch = "x86_64")]
    tsc0: u64,
    /// TSC counts per 100 ns, in 32.32 fixed point; 0: use `t0`.
    #[cfg(target_arch = "x86_64")]
    per_tick: u64,
}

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
    thread: Mutex<Option<Thread>>,
    retired: AtomicU64,
}

pub(crate) struct Shared {
    soc: *mut Soc,
    /// Taken for every touch of the devices.
    lock: Mutex<()>,
    ctl: Vec<HartCtl>,
    clock: Clock,
    base_ticks: u64,
    sbi: bool,
    jit: bool,
    slice: u64,
    stop: Mutex<Option<Stop>>,
    quit: AtomicBool,
    dev: (Mutex<bool>, Condvar),
}

unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    pub(crate) fn now(&self) -> u64 {
        self.base_ticks + self.clock.ticks()
    }

    fn wake(&self, h: usize) {
        if let Some(t) = self.ctl[h].thread.lock().unwrap().as_ref() {
            t.unpark();
        }
    }

    fn kick_device(&self) {
        *self.dev.0.lock().unwrap() = true;
        self.dev.1.notify_one();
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
                thread::yield_now();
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
        thread::park_timeout(dur);
    }
    c.wake_at.store(u64::MAX, SeqCst);
    c.parked.store(false, SeqCst);
}

struct SendCpu(Cpu<HartBus>);
unsafe impl Send for SendCpu {} // compiled code and block caches are only ever used by the thread that owns the hart

fn hart_main(sh: Arc<Shared>, h: usize, cpu: SendCpu) {
    let mut cpu = cpu.0;
    let c = &sh.ctl[h];
    *c.thread.lock().unwrap() = Some(thread::current());
    loop {
        if sh.quit.load(SeqCst) || sh.stopped().is_some() {
            return;
        }
        if !c.running.load(SeqCst) {
            thread::park_timeout(Duration::from_millis(20));
            continue;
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
        serve_fence(&sh, h, &mut cpu);
        refresh(&sh, h, &mut cpu);
        let slice = sh.slice;
        let mut done = 0;
        while done < slice {
            done += cpu.step_block(slice - done);
            if cpu.host_call {
                cpu.host_call = false;
                let regs = cpu.regs;
                let (err, val, legacy) = sbi_call(&mut MtEnv { sh: &sh, cpu: &mut cpu, h }, &regs);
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
        if cpu.wfi {
            cpu.wfi = false;
            refresh(&sh, h, &mut cpu);
            if cpu.csr.mip & cpu.csr.mie == 0 {
                park(&sh, h, &mut cpu);
            }
        }
    }
}

/// The running threads.
pub(crate) struct Mt {
    pub sh: Arc<Shared>,
    joins: Vec<JoinHandle<()>>,
}

impl Drop for Mt {
    fn drop(&mut self) {
        self.sh.quit.store(true, SeqCst);
        for h in 0..self.sh.ctl.len() {
            self.sh.wake(h);
        }
        for j in self.joins.drain(..) {
            let _ = j.join();
        }
    }
}

impl Machine {
    /// Start a thread per hart (once), moving hart 0's state out of `self.cpu`.
    fn ensure_threads(&mut self) {
        if self.mt.is_some() {
            return;
        }
        self.switch_to(0);
        let mut h0 = Hart::new(0);
        self.cpu.swap_hart(&mut h0);
        let n = self.slots.len();
        let base_ticks = self.now();
        let soc: *mut Soc = &mut self.cpu.bus;
        let ram = self.cpu.bus.ram.as_mut_ptr();
        let ram_len = self.cpu.bus.ram.len();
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
                thread: Mutex::new(None),
                retired: AtomicU64::new(0),
            })
            .collect();
        let sh = Arc::new(Shared {
            soc,
            lock: Mutex::new(()),
            ctl,
            clock: Clock::new(),
            base_ticks,
            sbi: self.cfg.sbi,
            jit: self.cpu.jit_enabled(),
            slice: std::env::var("SUBIMAGO_SLICE").ok().and_then(|v| v.parse().ok()).unwrap_or(SLICE),
            stop: Mutex::new(None),
            quit: AtomicBool::new(false),
            dev: (Mutex::new(false), Condvar::new()),
        });
        let mut joins = Vec::new();
        for h in 0..n {
            let mut cpu = Cpu::new(HartBus { sh: sh.clone(), ram, ram_len }, RAM_BASE);
            cpu.sbi_intercept = self.cfg.sbi;
            if sh.jit {
                cpu.jit_enable(0);
            }
            if h == 0 {
                cpu.swap_hart(&mut h0);
            } else {
                let mut fresh = Hart::new(h as u64);
                cpu.swap_hart(&mut fresh);
            }
            let sh2 = sh.clone();
            joins.push(thread::Builder::new().name(format!("hart{h}")).stack_size(8 << 20).spawn({ let cpu = SendCpu(cpu); move || hart_main(sh2, h, cpu) }).expect("spawn hart"));
        }
        self.mt = Some(Mt { sh, joins });
    }

    pub(crate) fn run_mt(&mut self, budget: u64) -> Stop {
        self.ensure_threads();
        let sh = self.mt.as_ref().unwrap().sh.clone();
        let began = Instant::now();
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
            if output || net || sh.retired() - start >= budget || began.elapsed() >= Duration::from_millis(5) {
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
                    wait = Duration::from_nanos(wake.saturating_sub(now).saturating_mul(100)).clamp(Duration::from_micros(100), Duration::from_millis(2));
                } else {
                    wait = Duration::from_millis(1);
                }
            }
            let g = sh.dev.0.lock().unwrap();
            let _ = sh.dev.1.wait_timeout_while(g, wait, |kicked| !std::mem::take(kicked)).unwrap();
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
