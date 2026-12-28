use crate::dtb::{self, DtbConfig};
use crate::psci::{self, PsciEnv};
use crate::soc::{Soc, MAX_CORES, RAM_BASE};
use subimago_core::{Bus, Cpu, Core, Stats, PPI_VTIMER};
use crate::net::{Gateway, NetConfig, NetStats};
use crate::vfs::{self, P9Server, Vfs};
use crate::{virtio::Virtio9p, virtio_net::VirtioNet, virtio_vsock::VirtioVsock};

/// The generic timer ticks at this rate.
pub const TIMEBASE_HZ: u32 = 10_000_000;
pub(crate) const TICKS_PER_US: u64 = TIMEBASE_HZ as u64 / 1_000_000;
/// How often (in instructions) devices and timers are looked at.
pub(crate) const POLL_INTERVAL: u64 = 4096;

#[derive(Debug, Clone)]
pub struct MachineConfig {
    pub ram_mib: usize,
    /// Act as the firmware: answer PSCI calls.
    pub firmware: bool,
    /// Retired instructions per timer tick, unless the embedder says what time it is ([`Machine::run_at`]).
    pub instr_per_tick: u64,
    /// When the guest idles with a timer armed: skip straight to the deadline (deterministic and
    /// instant: tests, CI) or, if false, return [`Stop::Sleep`] so the host can wait in real time.
    pub fast_forward: bool,
    /// Number of cores. Core 0 starts running; the others wait for PSCI `CPU_ON`.
    pub cores: usize,
    /// How many instructions a core runs before the next one gets its turn.
    pub quantum: u64,
    /// Run each core in a process of its own (Linux): real parallelism, not reproducible. Needs `fast_forward` off.
    /// The thread that starts them must outlive them.
    pub processes: bool,
}

impl Default for MachineConfig {
    fn default() -> Self {
        Self { ram_mib: 256, firmware: true, instr_per_tick: 10, fast_forward: true, cores: 1, quantum: POLL_INTERVAL, processes: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The instruction budget ran out.
    Budget,
    /// The guest is waiting for an interrupt that only the host can cause
    /// (e.g. console input). Feed input, then call `run` again.
    Idle,
    /// The guest is idle until its next timer, this many `time` ticks away
    /// (`TIMEBASE_HZ` per second). Wait that long (or until input arrives),
    /// then report the elapsed ticks with [`Machine::skip_time`].
    Sleep(u64),
    /// The guest powered off (PSCI `SYSTEM_OFF` or the test finisher).
    Exit(i32),
    /// The guest asked for a reboot.
    Reboot,
    /// The guest filesystem needs layer chunks the store does not have yet (lazy stores only).
    /// Take them with [`Machine::fs_wanted`], put them in the store, call [`Machine::fs_resume`].
    Fetch,
}

pub(crate) struct Slot {
    /// The core's state while it is not the one in `Machine::cpu` (stale while it is).
    pub core: Core,
    pub running: bool,
    /// Executed `wfi` with nothing pending: skipped until something is.
    pub parked: bool,
}

/// Guest time while cores take turns: it passes with the instructions retired. Counted alone, that is the same in every run. Given
/// the host's clock before and after each `run`, it follows that instead.
pub(crate) struct Pace {
    /// Guest time in ticks when `at` instructions had been counted. Idle time that was skipped goes in here.
    pub ticks: u64,
    at: u64,
    /// How many instructions 1024 ticks last from there on.
    pub pace: u64,
    host: Option<Host>,
}

/// Instructions in a run, before there was one.
const USUAL: u64 = 1 << 18;

/// What is known of the host's clock.
struct Host {
    /// What it showed at guest time 0.
    zero: u64,
    /// What it showed, and how many instructions had been counted, when `run` was last called.
    began: (u64, u64),
    /// How many instructions the host really runs in 1024 ticks, and in one call of `run`.
    speed: u64,
    usual: u64,
}

impl Pace {
    pub fn new(ticks: u64, instr_per_tick: u64) -> Self {
        Self { ticks, at: 0, pace: instr_per_tick << 10, host: None }
    }

    /// For a host's clock that shows guest time.
    #[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
    pub fn on(mut self) -> Self {
        self.host = Some(Host { zero: 0, began: (0, 0), speed: self.pace, usual: USUAL });
        self
    }

    pub fn now(&self, count: u64) -> u64 {
        self.ticks + ((count - self.at) << 10) / self.pace
    }

    pub fn before(&mut self, count: u64, host: u64) {
        let now = self.now(count);
        let h = self.host.get_or_insert(Host { zero: host.wrapping_sub(now), began: (0, 0), speed: self.pace, usual: USUAL });
        h.began = (host, count);
        let real = host.wrapping_sub(h.zero);
        // Behind: the guest did not run for a while, or slower than expected. Ahead: time cannot go back, so it goes slower, to be right
        // at the end of this run.
        let ahead = now.saturating_sub(real);
        let usual = (h.usual << 10) / h.speed;
        let pace = h.speed as u128 * usual.max(1) as u128 / usual.saturating_sub(ahead).max(usual / 16).max(1) as u128;
        *self = Self { ticks: now.max(real), at: count, pace: pace as u64, host: self.host.take() };
    }

    pub fn after(&mut self, count: u64, host: u64) {
        let Some(h) = &mut self.host else { return };
        let (did, took) = (count - h.began.1, host.saturating_sub(h.began.0));
        // A short run says little.
        if did >= 1 << 15 && took > 0 {
            h.speed = (h.speed * 3 + ((did << 10) / took).clamp(1 << 6, 1 << 20)) / 4;
            h.usual = did;
        }
    }
}

pub struct Machine {
    // Before `cpu`: the cores stop before the devices go.
    pub(crate) mt: Option<crate::mt::Mt>,
    pub cpu: Cpu<Soc>,
    pub(crate) cfg: MachineConfig,
    pub(crate) cur: usize,
    pub(crate) slots: Vec<Slot>,
    pace: Pace,
    /// With several cores: instructions of guest time that have passed (a round of turns lasts as
    /// long as its longest turn).
    clock: u64,
    pub(crate) stop: Option<Stop>,
    rng_seed: Vec<u8>,
}

impl Machine {
    pub fn new(cfg: MachineConfig) -> Self {
        let mut cfg = cfg;
        cfg.cores = cfg.cores.clamp(1, MAX_CORES);
        cfg.quantum = cfg.quantum.clamp(1, 1 << 30);
        let soc = Soc::new(cfg.ram_mib.checked_mul(1 << 20).expect("guest RAM size does not fit this build's address space"), cfg.cores, cfg.processes);
        let mut cpu = Cpu::new(soc);
        let pace = Pace::new(0, cfg.instr_per_tick);
        cpu.pace = pace.pace;
        let slots = (0..cfg.cores).map(|h| Slot { core: Core::new(h), running: h == 0, parked: false }).collect();
        Self { mt: None, cpu, cfg, cur: 0, slots, pace, clock: 0, stop: None, rng_seed: Vec::new() }
    }

    /// Attach a guest filesystem, shown to Linux as a virtio-9p device with this mount tag.
    /// Call before `boot_linux` (it is in the device tree).
    pub fn attach_fs(&mut self, tag: &str, vfs: Vfs) {
        self.cpu.bus.virtio = Some(Virtio9p::new(tag, P9Server::new(vfs)));
    }

    /// Seed the guest's random pool, via the device tree.
    pub fn seed_rng(&mut self, seed: &[u8]) {
        self.rng_seed = seed.to_vec();
    }

    /// Give the guest a network card behind a gateway. Call before `boot_linux`.
    pub fn attach_net(&mut self, cfg: NetConfig) {
        self.cpu.bus.net = Some(VirtioNet::new(Gateway::new(cfg)));
    }

    /// What the guest's network needs from the host, as relay-protocol frames (drains them).
    pub fn net_commands(&mut self) -> Vec<u8> {
        self.with_devices(|m| m.cpu.bus.net.as_mut().map(|n| n.gateway.take_commands()).unwrap_or_default())
    }

    /// Connection results, data and names from the host, as relay-protocol frames.
    pub fn net_deliver(&mut self, frames: &[u8]) -> Result<(), &'static str> {
        self.with_devices(|m| m.cpu.bus.net.as_mut().ok_or("no network")?.gateway.deliver(frames))
    }

    /// A connection or lookup is open: the host may have something for the guest at any time.
    pub fn net_waiting(&self) -> bool {
        self.cpu.bus.net.as_ref().is_some_and(|n| n.gateway.waiting_on_host())
    }

    /// Let the host open streams to the guest's agent (crates/agent). Call before `boot_linux`.
    pub fn attach_vsock(&mut self) {
        self.cpu.bus.vsock = Some(VirtioVsock::new());
    }

    /// What the streams have for the host, as frames (see `virtio_vsock.rs`; drains them).
    pub fn vsock_frames(&mut self) -> Vec<u8> {
        self.with_devices(|m| m.cpu.bus.vsock.as_mut().map(|v| v.take_frames()).unwrap_or_default())
    }

    /// Frames for the streams.
    pub fn vsock_deliver(&mut self, frames: &[u8]) -> Result<(), &'static str> {
        self.with_devices(|m| m.cpu.bus.vsock.as_mut().ok_or("no vsock device")?.deliver(frames))
    }

    pub fn net_stats(&self) -> Option<NetStats> {
        self.cpu.bus.net.as_ref().map(|n| n.gateway.stats)
    }

    pub fn fs_stats(&self) -> Option<vfs::p9::P9Stats> {
        self.cpu.bus.virtio.as_ref().map(|v| v.server.stats)
    }

    /// Digests of the chunks the blocked guest request needs (drains the list).
    pub fn fs_wanted(&mut self) -> Vec<vfs::Digest> {
        self.with_devices(|m| m.cpu.bus.virtio.as_ref().map(|v| v.server.take_wanted()).unwrap_or_default())
    }

    /// Retry the blocked request after the wanted chunks were put in the store (or marked failed).
    pub fn fs_resume(&mut self) {
        self.with_devices(|m| {
            if let Some(v) = m.cpu.bus.virtio.as_mut() {
                v.resume();
            }
        })
    }

    pub fn fs_mut(&mut self) -> Option<&mut Vfs> {
        self.cpu.bus.virtio.as_mut().map(|v| &mut v.server.vfs)
    }

    /// Copy bytes into RAM (bare-metal programs, test data).
    pub fn load(&mut self, addr: u64, bytes: &[u8]) {
        self.cpu.bus.write_ram(addr, bytes);
    }

    pub fn set_entry(&mut self, pc: u64) {
        self.cpu.reset(pc, 0);
    }

    /// Place a Linux `Image`, optional initramfs and a generated device tree in RAM and set up the
    /// entry state (EL1, MMU off, x0 = device tree).
    pub fn boot_linux(&mut self, image: &[u8], initrd: Option<&[u8]>, cmdline: &str) -> Result<(), String> {
        let u64_at = |o: usize| u64::from_le_bytes(image[o..o + 8].try_into().unwrap());
        if image.len() < 64 || &image[0x38..0x3c] != b"ARM\x64" {
            return Err("not an ARM64 kernel image".into());
        }
        let (text_offset, image_size) = (u64_at(8), u64_at(16).max(image.len() as u64));
        let kernel_base = RAM_BASE + text_offset;
        let ram_end = self.cpu.bus.ram_end();
        if kernel_base + image_size + (4 << 20) > ram_end {
            return Err("kernel does not fit in RAM".into());
        }
        let dtb_addr = (ram_end - 0x20_0000) & !0x1f_ffff;
        let initrd_range = initrd.map(|i| {
            let start = (dtb_addr.saturating_sub(i.len() as u64)) & !0xfff;
            (start, start + i.len() as u64)
        });
        if let (Some((start, _)), Some(i)) = (initrd_range, initrd) {
            if start < kernel_base + image_size + (4 << 20) {
                return Err(format!("not enough RAM: initrd ({} bytes) would overlap the kernel", i.len()));
            }
            self.cpu.bus.write_ram(start, i);
        }
        self.cpu.bus.write_ram(kernel_base, image);
        let dtb = dtb::build(&DtbConfig {
            ram_size: self.cpu.bus.ram.len() as u64,
            cmdline,
            initrd: initrd_range,
            virtio_9p: self.cpu.bus.virtio.is_some(),
            virtio_net: self.cpu.bus.net.is_some(),
            virtio_vsock: self.cpu.bus.vsock.is_some(),
            rng_seed: &self.rng_seed,
            cores: self.cfg.cores,
        });
        self.cpu.bus.write_ram(dtb_addr, &dtb);
        self.cpu.reset(kernel_base, dtb_addr);
        Ok(())
    }

    pub fn cores(&self) -> usize {
        self.cfg.cores
    }

    pub fn cores_running(&self) -> usize {
        self.slots.iter().filter(|s| s.running).count()
    }

    pub(crate) fn switch_to(&mut self, h: usize) {
        if h != self.cur {
            self.cpu.swap_core(&mut self.slots[self.cur].core);
            self.cpu.swap_core(&mut self.slots[h].core);
            self.cur = h;
        }
    }

    fn core(&mut self, h: usize) -> &mut Core {
        if h == self.cur { &mut self.cpu.h } else { &mut self.slots[h].core }
    }

    /// Current guest time in timer ticks.
    pub fn now(&self) -> u64 {
        if let Some(m) = &self.mt {
            return m.sh.now();
        }
        self.pace.now(self.counted())
    }

    /// The instructions that guest time goes by.
    fn counted(&self) -> u64 {
        if self.slots.len() > 1 { self.clock } else { self.cpu.h.retired() }
    }

    /// Like `run`, with guest time following the host's `clock` (in ticks, from any start). Not reproducible.
    pub fn run_at(&mut self, budget: u64, clock: impl Fn() -> u64) -> Stop {
        self.before_run(clock());
        let stop = self.run(budget);
        self.after_run(clock());
        stop
    }

    /// For who cannot use `run_at`: what the host's clock shows just before `run`, and just after it. Cores that run at once
    /// read it themselves.
    pub fn before_run(&mut self, host: u64) {
        if self.mt.is_none() && !self.cfg.processes {
            self.pace.before(self.counted(), host);
            self.cpu.pace = self.pace.pace;
        }
    }

    pub fn after_run(&mut self, host: u64) {
        self.pace.after(self.counted(), host);
    }

    /// Instructions retired by all cores.
    pub fn retired(&self) -> u64 {
        if let Some(m) = &self.mt {
            return m.sh.retired();
        }
        self.cpu.h.retired() + self.slots.iter().enumerate().filter(|(i, _)| *i != self.cur).map(|(_, s)| s.core.retired()).sum::<u64>()
    }

    pub fn stats(&self) -> (Stats, (usize, usize, usize)) {
        match &self.mt {
            Some(m) => m.sh.totals(),
            None => (self.cpu.stats, self.cpu.block_cache_usage()),
        }
    }

    /// Advance guest time by `ticks` without executing anything (the host waited while the guest slept).
    pub fn skip_time(&mut self, ticks: u64) {
        // Cores that run at once have the host's clock, on which it has passed.
        if self.mt.is_none() {
            self.pace.ticks += ticks;
        }
    }

    pub fn push_input(&mut self, bytes: &[u8]) {
        self.with_devices(|m| m.cpu.bus.uart.push_rx(bytes));
    }

    pub fn take_output(&mut self) -> Vec<u8> {
        self.with_devices(|m| m.cpu.bus.uart.take_tx())
    }

    /// Devices, timers and interrupt lines, brought up to date.
    fn poll(&mut self) {
        let now = self.now();
        self.cpu.bus.service(now);
        for h in 0..self.slots.len() {
            let level = self.core(h).timer_deadline().is_some_and(|d| now >= d);
            self.cpu.bus.set_ppi(h, PPI_VTIMER, level);
        }
    }

    fn next_wakeup(&mut self, now: u64) -> Option<u64> {
        let mut best = None;
        for h in 0..self.slots.len() {
            if self.slots[h].running {
                best = best.into_iter().chain(self.core(h).timer_deadline().filter(|t| *t > now)).min();
            }
        }
        let net = self.cpu.bus.net.as_ref().and_then(|n| n.gateway.deadline()).map(|us| us * TICKS_PER_US);
        best.into_iter().chain(net.filter(|t| *t > now)).min()
    }

    fn run_core(&mut self, h: usize, chunk: u64, now: u64, exact: bool) -> u64 {
        self.switch_to(h);
        self.cpu.set_time(now);
        let did = if exact { self.cpu.run_exact(chunk as u32) } else { self.cpu.run(chunk as u32) };
        if !self.cpu.bus.remote.is_empty() {
            for op in std::mem::take(&mut self.cpu.bus.remote) {
                for (i, s) in self.slots.iter_mut().enumerate() {
                    if i != h {
                        s.core.remote(op);
                    }
                }
            }
        }
        if self.cpu.host_call {
            self.cpu.host_call = false;
            let x = std::array::from_fn(|i| self.cpu.h.x[i]);
            let r = if self.cfg.firmware { psci::call(self, x) } else { u64::MAX };
            // Starting another core swaps states.
            self.core(h).x[0] = r;
            self.switch_to(h);
        }
        did
    }

    /// Run for at most about `budget` instructions (all cores together).
    pub fn run(&mut self, budget: u64) -> Stop {
        if self.cfg.processes || self.mt.is_some() {
            return self.run_mt(budget);
        }
        self.run_inner(budget)
    }

    /// Start the cores' processes now instead of with the first `run`: best before the program has threads.
    /// The machine must not be moved afterwards: they know where its devices are.
    pub fn start_cores(&mut self) {
        if self.cfg.processes {
            self.ensure_cores();
        }
    }

    fn run_inner(&mut self, budget: u64) -> Stop {
        let mut left = budget;
        while left > 0 {
            let (stop, did) = self.round(left.min(self.cfg.quantum), None);
            if stop != Stop::Budget {
                return stop;
            }
            left -= did.iter().sum::<u64>().min(left);
        }
        Stop::Budget
    }

    /// Look at the devices once and give every core one turn of `chunk` instructions. Returns how many each ran,
    /// with [`Stop::Budget`] if there is more to do. Given such counts as `exact`, the cores run just as
    /// many in the interpreter: so a machine that uses compiled code can be compared with one that does
    /// not, turn for turn.
    pub fn round(&mut self, chunk: u64, exact: Option<&[u64; MAX_CORES]>) -> (Stop, [u64; MAX_CORES]) {
        let mut all = [0; MAX_CORES];
        if let Some(s) = self.stop {
            return (s, all);
        }
        if let Some(code) = self.cpu.bus.exit {
            return (Stop::Exit(code), all);
        }
        self.poll();
        if self.cpu.bus.virtio.as_ref().is_some_and(|v| v.parked()) {
            return (Stop::Fetch, all);
        }
        let now = self.now();
        let mut ran = false;
        for h in 0..self.slots.len() {
            if !self.slots[h].running {
                continue;
            }
            if self.slots[h].parked {
                if !self.cpu.bus.irq_line(h) {
                    continue;
                }
                self.slots[h].parked = false;
            }
            ran = true;
            all[h] = self.run_core(h, exact.map_or(chunk, |e| e[h]), now, exact.is_some());
            if self.cpu.h.wfi {
                self.cpu.h.wfi = false;
                self.slots[h].parked = true;
            }
            if self.stop.is_some() {
                break;
            }
        }
        self.clock += all.iter().max().unwrap();
        if !ran {
            let now = self.now();
            match self.next_wakeup(now) {
                // Time is not skipped while the outside world may still answer.
                Some(t) if self.cfg.fast_forward && !self.net_waiting() => self.pace.ticks += t - now,
                Some(t) => return (Stop::Sleep(t - now), all),
                None => return (Stop::Idle, all),
            }
        }
        (Stop::Budget, all)
    }

    /// Everything a program could see of core `h`: for comparing machines.
    pub fn core_state(&mut self, h: usize) -> Vec<u64> {
        self.core(h).state()
    }
}

impl PsciEnv for Machine {
    fn cores(&self) -> usize {
        self.slots.len()
    }
    fn core_on(&self, core: usize) -> bool {
        self.slots[core].running
    }
    fn start(&mut self, core: usize, pc: u64, x0: u64) {
        self.switch_to(core);
        self.cpu.reset(pc, x0);
        self.slots[core].running = true;
        self.slots[core].parked = false;
    }
    fn stop_self(&mut self) {
        self.slots[self.cur].running = false;
    }
    fn shutdown(&mut self, stop: Stop) {
        self.stop = Some(stop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs of 300000 instructions on a host that does `mips(i)` of them in a microsecond, with `away(i)` ticks between two runs. Returns
    /// how far guest time was from the host's after a run, at most, not counting the first 50.
    fn worst(mips: impl Fn(u64) -> u64, away: impl Fn(u64) -> u64) -> u64 {
        let zero = 5_000_000;
        let (mut p, mut host, mut count, mut last, mut worst) = (Pace::new(0, 10), zero, 0, 0, 0);
        for i in 0..2000 {
            p.before(count, host);
            for part in 0..=3 {
                let now = p.now(count + part * 100_000);
                assert!(now >= last, "time went back in run {i}");
                last = now;
            }
            count += 300_000;
            host += 300_000 * TICKS_PER_US / mips(i);
            p.after(count, host);
            if i >= 50 {
                worst = worst.max((host - zero).abs_diff(p.now(count)));
            }
            host += away(i);
        }
        worst
    }

    #[test]
    fn guest_time_follows_the_hosts_and_never_goes_back() {
        let ms = 1000 * TICKS_PER_US;
        for mips in [5, 40, 100, 400, 2000] {
            assert!(worst(|_| mips, |_| 0) <= ms / 10, "{mips} MIPS");
            assert!(worst(|_| mips, |i| i % 7 * 3 * ms) <= ms / 10, "{mips} MIPS, with pauses");
        }
        // A host that is ten times as fast now and then is off by a few runs, no more.
        assert!(worst(|i| if i / 40 % 2 == 0 { 40 } else { 400 }, |_| 0) <= 25 * ms);
    }

    #[test]
    fn without_the_hosts_clock_time_is_counted_in_instructions() {
        let p = Pace::new(7, 10);
        assert_eq!([0, 9, 10, 12_345_678_901].map(|n| p.now(n)), [7, 7, 8, 1_234_567_897]);
    }

    fn fake_image(size: u64) -> Vec<u8> {
        let mut img = vec![0u8; 4096];
        img[16..24].copy_from_slice(&size.to_le_bytes());
        img[0x38..0x3c].copy_from_slice(b"ARM\x64");
        img
    }

    #[test]
    fn boot_linux_places_kernel_initrd_and_dtb() {
        let mut m = Machine::new(MachineConfig { ram_mib: 64, ..Default::default() });
        let initrd = vec![0xabu8; 100_000];
        m.boot_linux(&fake_image(8 << 20), Some(&initrd), "console=ttyS0").unwrap();
        assert_eq!((m.cpu.h.pc, m.cpu.h.el()), (RAM_BASE, 1));
        let dtb = m.cpu.h.x[0];
        assert_eq!(dtb & 0x1f_ffff, 0);
        assert_eq!(&m.cpu.bus.ram[(dtb - RAM_BASE) as usize..][..4], &[0xd0, 0x0d, 0xfe, 0xed]);
        let start = (dtb - 100_000) & !0xfff;
        assert_eq!(m.cpu.bus.ram[(start - RAM_BASE) as usize + 99_999], 0xab);
    }

    #[test]
    fn boot_linux_rejects_what_does_not_fit_or_is_not_arm() {
        let mut m = Machine::new(MachineConfig { ram_mib: 16, ..Default::default() });
        assert!(m.boot_linux(&fake_image(64 << 20), None, "").unwrap_err().contains("fit"));
        assert!(m.boot_linux(&vec![0; 4096], None, "").unwrap_err().contains("ARM64"));
        assert!(m.boot_linux(&fake_image(1 << 20), Some(&vec![0; 12 << 20]), "").unwrap_err().contains("not enough RAM"));
    }
}
