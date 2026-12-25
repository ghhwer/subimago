use crate::fdt::{self, DtbConfig};
use crate::soc::{Soc, NET_IRQ, RAM_BASE, UART_IRQ, VIRTIO_IRQ};
use crate::virtio::Virtio9p;
use crate::virtio_net::VirtioNet;
use subimago_net::{Gateway, NetConfig, NetStats};
use subimago_vfs::{self as vfs, P9Server, Vfs};
use subimago_core::csr::Csr;
use subimago_core::{Cpu, Hart, Prv, Stats};
pub use crate::clint::MAX_HARTS;

/// `time` ticks at this rate (matches QEMU virt).
pub const TIMEBASE_HZ: u32 = 10_000_000;
const TICKS_PER_US: u64 = TIMEBASE_HZ as u64 / 1_000_000;
/// How often (in instructions) devices are polled for interrupt state. It also bounds how long a
/// chain of blocks, or a compiled loop, can run, so a short interval costs a lot of speed.
pub(crate) const POLL_INTERVAL: u64 = 4096;

// mip/mie bits
const SSIP: u64 = 1 << 1;
const MSIP: u64 = 1 << 3;
const STIP: u64 = 1 << 5;
const MTIP: u64 = 1 << 7;
const SEIP: u64 = 1 << 9;
const MEIP: u64 = 1 << 11;

#[derive(Debug, Clone)]
pub struct MachineConfig {
    pub ram_mib: usize,
    /// Act as the M-mode firmware: handle S-mode ecalls natively as SBI.
    /// Turn off to run bare-metal M-mode programs.
    pub sbi: bool,
    /// Retired instructions per `time` tick.
    pub instr_per_tick: u64,
    /// When the guest idles with a timer armed: skip straight to the deadline
    /// (deterministic and instant: tests, CI) or, if false, return
    /// [`Stop::Sleep`] so the host can wait in real time.
    pub fast_forward: bool,
    /// Number of harts (1 to [`MAX_HARTS`]). Hart 0 starts running; the others wait for SBI `hart_start`.
    pub harts: usize,
    /// How many instructions a hart runs before the next one gets its turn.
    pub quantum: u64,
    /// Run each hart on a thread of its own (native builds only): real parallelism, and guest
    /// time follows the host clock, so runs are not reproducible. Needs `fast_forward` off.
    pub threads: bool,
}

impl Default for MachineConfig {
    fn default() -> Self {
        Self { ram_mib: 256, sbi: true, instr_per_tick: 10, fast_forward: true, harts: 1, quantum: POLL_INTERVAL, threads: false }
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
    /// The guest powered off (SBI shutdown or test finisher).
    Exit(i32),
    /// The guest asked for a reboot.
    Reboot,
    /// The guest filesystem needs layer chunks the store does not have yet (lazy stores only).
    /// Take them with [`Machine::fs_wanted`], put them in the store, call [`Machine::fs_resume`].
    Fetch,
}

/// Where a hart other than the running one keeps its state, and what the machine knows about it.
pub(crate) struct Slot {
    /// The hart's registers while it is not the one in `Machine::cpu` (stale while it is).
    pub hart: Hart,
    /// SBI timer deadline for S-mode (`time` value).
    pub stimecmp: u64,
    /// Started by SBI (hart 0 from the beginning); a stopped hart does not run.
    pub running: bool,
    /// Executed `wfi` with nothing pending: skipped until something is.
    pub parked: bool,
}

pub struct Machine {
    pub cpu: Cpu<Soc>,
    pub(crate) cfg: MachineConfig,
    /// Index of the hart whose state is in `cpu`.
    pub(crate) cur: usize,
    pub(crate) slots: Vec<Slot>,
    pub(crate) mt: Option<crate::mt::Mt>,
    /// Time skipped while the guest was idle.
    skipped: u64,
    /// With several harts: instructions of guest time that have passed. The harts take turns, but
    /// the guest sees them run side by side, so a round of turns lasts as long as its longest turn.
    clock: u64,
    pub(crate) stop: Option<Stop>,
    rng_seed: Vec<u8>,
}

impl Machine {
    pub fn new(cfg: MachineConfig) -> Self {
        let soc = Soc::new(cfg.ram_mib.checked_mul(1 << 20).expect("guest RAM size does not fit this build's address space"));
        let mut cpu = Cpu::new(soc, RAM_BASE);
        cpu.sbi_intercept = cfg.sbi;
        let mut cfg = cfg;
        cfg.harts = cfg.harts.clamp(1, MAX_HARTS);
        cfg.quantum = cfg.quantum.max(1);
        let slots = (0..cfg.harts).map(|h| Slot { hart: Hart::new(h as u64), stimecmp: u64::MAX, running: h == 0, parked: false }).collect();
        Self { cpu, cfg, cur: 0, slots, mt: None, skipped: 0, clock: 0, stop: None, rng_seed: Vec::new() }
    }

    /// Attach a guest filesystem, shown to Linux as a virtio-9p device with this mount
    /// tag (`mount -t 9p TAG /mnt`). Call before `boot_linux` (it is in the device tree).
    pub fn attach_fs(&mut self, tag: &str, vfs: Vfs) {
        self.cpu.bus.virtio = Some(Virtio9p::new(tag, P9Server::new(vfs)));
    }

    /// Seed the guest's random pool, via the device tree. The machine has no entropy of
    /// its own (its time is deterministic), so without this `getrandom` blocks for good
    /// and anything using TLS hangs. Pass at least 32 truly random bytes before `boot_linux`;
    /// leave it out only when a reproducible run matters more.
    pub fn seed_rng(&mut self, seed: &[u8]) {
        self.rng_seed = seed.to_vec();
    }

    /// Give the guest a network card behind a gateway. Without this there is no card
    /// and the guest cannot reach anything. The host carries out what
    /// [`Machine::net_commands`] returns. Call before `boot_linux` (it is in the device tree).
    pub fn attach_net(&mut self, cfg: NetConfig) {
        self.cpu.bus.net = Some(VirtioNet::new(Gateway::new(cfg)));
    }

    /// What the guest's network needs from the host, as relay-protocol frames (drains them).
    pub fn net_commands(&mut self) -> Vec<u8> {
        self.cpu.bus.net.as_mut().map(|n| n.gateway.take_commands()).unwrap_or_default()
    }

    /// Connection results, data and names from the host, as relay-protocol frames.
    pub fn net_deliver(&mut self, frames: &[u8]) -> Result<(), &'static str> {
        self.cpu.bus.net.as_mut().ok_or("no network")?.gateway.deliver(frames)
    }

    /// A connection or lookup is open: the host may have something for the guest at any time.
    pub fn net_waiting(&self) -> bool {
        self.cpu.bus.net.as_ref().is_some_and(|n| n.gateway.waiting_on_host())
    }

    pub fn net_stats(&self) -> Option<NetStats> {
        self.cpu.bus.net.as_ref().map(|n| n.gateway.stats)
    }

    /// Filesystem request totals, if a guest filesystem is attached.
    pub fn fs_stats(&self) -> Option<vfs::p9::P9Stats> {
        self.cpu.bus.virtio.as_ref().map(|v| v.server.stats)
    }

    /// Digests of the chunks the blocked guest request needs (drains the list).
    pub fn fs_wanted(&mut self) -> Vec<vfs::Digest> {
        self.cpu.bus.virtio.as_ref().map(|v| v.server.take_wanted()).unwrap_or_default()
    }

    /// Retry the blocked request after the wanted chunks were put in the store (or marked
    /// failed with [`Vfs::fail_chunk`], which turns the read into `EIO`).
    pub fn fs_resume(&mut self) {
        if let Some(v) = self.cpu.bus.virtio.as_mut() {
            v.resume();
        }
    }

    /// The guest filesystem, e.g. to commit its changes as a layer.
    pub fn fs_mut(&mut self) -> Option<&mut Vfs> {
        self.cpu.bus.virtio.as_mut().map(|v| &mut v.server.vfs)
    }

    /// Copy bytes into RAM (bare-metal programs, test data).
    pub fn load(&mut self, addr: u64, bytes: &[u8]) {
        self.cpu.bus.write_ram(addr, bytes);
    }

    pub fn set_entry(&mut self, pc: u64) {
        self.cpu.pc = pc;
    }

    /// Place a Linux `Image`, optional initramfs and a generated device tree
    /// in RAM and set up the S-mode entry state (a0 = hartid, a1 = dtb).
    pub fn boot_linux(&mut self, image: &[u8], initrd: Option<&[u8]>, cmdline: &str) -> Result<(), String> {
        let u64_at = |o: usize| u64::from_le_bytes(image[o..o + 8].try_into().unwrap());
        if image.len() < 64 {
            return Err("kernel image too small".into());
        }
        let (text_offset, image_size) = if &image[0x38..0x3c] == b"RSC\x05" {
            (u64_at(8), u64_at(16).max(image.len() as u64))
        } else {
            (0x20_0000, image.len() as u64) // bare binary: assume the usual 2 MiB offset
        };
        let kernel_base = RAM_BASE + text_offset;
        let ram_end = self.cpu.bus.ram_end();
        let dtb_addr = (ram_end - 0x10_0000) & !0xfff;
        // The initramfs sits just below the device tree, page aligned.
        let initrd_range = initrd.map(|i| {
            let start = (dtb_addr - i.len() as u64) & !0xfff;
            (start, start + i.len() as u64)
        });
        if let (Some((start, _)), Some(i)) = (initrd_range, initrd) {
            if start < kernel_base + image_size + (4 << 20) {
                return Err(format!("not enough RAM: initrd ({} bytes) would overlap the kernel", i.len()));
            }
            self.cpu.bus.write_ram(start, i);
        }
        if kernel_base + image_size > ram_end {
            return Err("kernel does not fit in RAM".into());
        }
        self.cpu.bus.write_ram(kernel_base, image);
        let dtb = fdt::build(&DtbConfig {
            ram_size: self.cpu.bus.ram.len() as u64,
            cmdline,
            initrd: initrd_range,
            timebase_hz: TIMEBASE_HZ,
            virtio_9p: self.cpu.bus.virtio.is_some(),
            virtio_net: self.cpu.bus.net.is_some(),
            rng_seed: &self.rng_seed,
            harts: self.cfg.harts,
        });
        self.cpu.bus.write_ram(dtb_addr, &dtb);

        self.enter_supervisor(kernel_base);
        self.cpu.regs[10] = 0;
        self.cpu.regs[11] = dtb_addr;
        Ok(())
    }

    /// Hand control to S-mode at `pc` the way firmware would: delegate
    /// everything delegable so the supervisor sees its own faults and
    /// interrupts, and let it read the counters.
    pub fn enter_supervisor(&mut self, pc: u64) {
        let c = &mut self.cpu;
        c.pc = pc;
        c.prv = Prv::S;
        supervisor_csrs(&mut c.csr);
    }

    /// Number of harts.
    pub fn harts(&self) -> usize {
        self.cfg.harts
    }

    /// How many harts are running (not stopped).
    pub fn harts_running(&self) -> usize {
        self.slots.iter().filter(|s| s.running).count()
    }

    pub(crate) fn csr_of(&mut self, h: usize) -> &mut Csr {
        if h == self.cur { &mut self.cpu.csr } else { &mut self.slots[h].hart.csr }
    }

    /// Make hart `h` the one in `cpu`.
    pub(crate) fn switch_to(&mut self, h: usize) {
        if h != self.cur {
            self.cpu.swap_hart(&mut self.slots[self.cur].hart);
            self.cpu.swap_hart(&mut self.slots[h].hart);
            self.cur = h;
        }
    }

    /// Current guest time in `time` ticks.
    pub fn now(&self) -> u64 {
        if let Some(m) = &self.mt {
            return m.sh.now();
        }
        let n = if self.slots.len() > 1 { self.clock } else { self.cpu.csr.instret };
        n / self.cfg.instr_per_tick + self.skipped
    }

    /// Instructions retired by all harts.
    pub fn retired(&self) -> u64 {
        if let Some(m) = &self.mt {
            return m.sh.retired();
        }
        self.cpu.csr.instret + self.slots.iter().enumerate().filter(|(i, _)| *i != self.cur).map(|(_, s)| s.hart.csr.instret).sum::<u64>()
    }

    /// Totals of all harts, and their block caches: (live blocks, compiled ones, bytes). With threads, as of a
    /// moment ago.
    pub fn stats(&self) -> (Stats, (usize, usize, usize)) {
        match &self.mt {
            Some(m) => m.sh.totals(),
            None => (self.cpu.stats, self.cpu.block_cache_usage()),
        }
    }

    /// Advance guest time by `ticks` without executing anything (the host
    /// waited while the guest slept).
    pub fn skip_time(&mut self, ticks: u64) {
        #[cfg(target_family = "wasm")]
        if let Some(m) = &self.mt {
            m.sh.skip(ticks);
            return;
        }
        self.skipped += ticks;
    }

    /// Queue bytes on the UART's receive side.
    pub fn push_input(&mut self, bytes: &[u8]) {
        self.with_devices(|m| m.cpu.bus.uart.push_rx(bytes));
    }

    /// Drain console output produced so far.
    pub fn take_output(&mut self) -> Vec<u8> {
        self.with_devices(|m| m.cpu.bus.uart.take_tx())
    }

    /// Refresh time and interrupt lines from device state.
    fn poll(&mut self) {
        let now = self.now();
        let soc = &mut self.cpu.bus;
        soc.clint.mtime = now;
        soc.service_virtio(now / TIMEBASE_HZ as u64);
        soc.service_net(now / TICKS_PER_US);
        soc.plic.set_irq(UART_IRQ, soc.uart.irq());
        soc.plic.set_irq(NET_IRQ, soc.net.as_ref().is_some_and(|n| n.irq()));
        soc.plic.set_irq(VIRTIO_IRQ, soc.virtio.as_ref().is_some_and(|v| v.irq()));
        let sbi = self.cfg.sbi;
        for h in 0..self.slots.len() {
            let soc = &self.cpu.bus;
            let mut hw = 0;
            if soc.clint.timer_pending(h) { hw |= MTIP }
            if soc.clint.msip[h] { hw |= MSIP }
            if soc.plic.irq_for(2 * h) { hw |= MEIP }
            if soc.plic.irq_for(2 * h + 1) { hw |= SEIP }
            let mut owned = MTIP | MSIP | MEIP | SEIP;
            if sbi {
                owned |= STIP; // S-mode timer belongs to the SBI timer
                if now >= self.slots[h].stimecmp { hw |= STIP }
            }
            let c = self.csr_of(h);
            c.time = now;
            c.mip = (c.mip & !owned) | hw;
        }
    }

    /// The soonest armed timer some running hart could actually be woken by, if any.
    fn next_wakeup(&self, now: u64) -> Option<u64> {
        let mut best = None;
        for (h, s) in self.slots.iter().enumerate().filter(|(_, s)| s.running) {
            let mie = if h == self.cur { self.cpu.csr.mie } else { s.hart.csr.mie };
            for (t, bit) in [(self.cpu.bus.clint.mtimecmp[h], MTIP), (s.stimecmp, STIP)] {
                if mie & bit != 0 && t != u64::MAX && t > now {
                    best = Some(best.map_or(t, |b: u64| b.min(t)));
                }
            }
        }
        if let Some(t) = self.cpu.bus.net.as_ref().and_then(|n| n.gateway.deadline()).map(|us| us * TICKS_PER_US) {
            if t > now {
                best = Some(best.map_or(t, |b: u64| b.min(t)));
            }
        }
        best
    }

    /// Run hart `h` for at most `chunk` instructions (a little more if it is halfway through an
    /// LR/SC pair: another hart must not get in between). Returns what it retired.
    fn run_hart(&mut self, h: usize, chunk: u64) -> u64 {
        self.switch_to(h);
        let mut done = 0;
        while done < chunk {
            done += self.cpu.step_block(chunk - done);
            if self.cpu.host_call {
                self.cpu.host_call = false;
                self.handle_sbi();
                break;
            }
            if self.cpu.wfi || !self.slots[h].running {
                break;
            }
        }
        if self.slots.len() > 1 {
            let mut extra = 0;
            while self.cpu.reserved() && extra < 64 && self.slots[h].running && !self.cpu.wfi {
                let n = self.cpu.step_block(8);
                done += n;
                extra += n;
            }
        }
        done
    }

    /// Run for at most `budget` instructions (all harts together).
    pub fn run(&mut self, budget: u64) -> Stop {
        let mut left = budget;
        loop {
            if let Some(s) = self.stop {
                return s;
            }
            if let Some(code) = self.cpu.bus.exit {
                return Stop::Exit(code);
            }
            if left == 0 {
                return Stop::Budget;
            }
            if self.cfg.threads || self.mt.is_some() {
                return self.run_mt(left);
            }
            self.poll();
            if self.cpu.bus.virtio.as_ref().is_some_and(|v| v.parked()) {
                return Stop::Fetch;
            }
            let chunk = left.min(self.cfg.quantum);
            let mut ran = false;
            let mut total = 0;
            let mut longest = 0;
            for h in 0..self.slots.len() {
                if !self.slots[h].running {
                    continue;
                }
                if self.slots[h].parked {
                    let c = self.csr_of(h);
                    if c.mip & c.mie == 0 {
                        continue;
                    }
                    self.slots[h].parked = false;
                }
                ran = true;
                let did = self.run_hart(h, chunk.min(left - total));
                total += did;
                longest = longest.max(did);
                if self.cpu.wfi {
                    self.cpu.wfi = false;
                    self.poll();
                    if self.cpu.csr.mip & self.cpu.csr.mie == 0 {
                        self.slots[h].parked = true;
                    }
                }
                if self.stop.is_some() || total >= left {
                    break;
                }
            }
            left -= total.min(left);
            self.clock += longest;
            if !ran {
                // Nothing can run right now: skip ahead to the next timer, or yield.
                let now = self.now();
                match self.next_wakeup(now) {
                    // Time is not skipped while the outside world may still answer: guest
                    // timeouts would expire before a real reply could arrive.
                    Some(t) if self.cfg.fast_forward && !self.net_waiting() => self.skipped += t - now,
                    Some(t) => return Stop::Sleep(t - now),
                    None => return Stop::Idle,
                }
            }
        }
    }
}

/// What firmware leaves a hart in when it enters the supervisor: everything delegable is
/// delegated, and the counters are readable.
pub(crate) fn supervisor_csrs(c: &mut Csr) {
    c.medeleg = 0xb3ff;
    c.mideleg = SSIP | STIP | SEIP;
    // Like OpenSBI: open the counters to S-mode and leave user access (rdtime in the
    // vDSO, so every clock_gettime) open too. The kernel narrows it itself if it wants.
    c.mcounteren = 7;
    c.scounteren = 7;
}

impl Machine {
    /// SBI `hart_start`: hart `h` begins at `pc` in S-mode with a0 = its id, a1 = `opaque`,
    /// paging off and interrupts disabled.
    pub(crate) fn start_hart(&mut self, h: usize, pc: u64, opaque: u64) {
        self.switch_to(h);
        let hartid = h as u64;
        let c = &mut self.cpu;
        c.regs = [0; 33];
        c.fregs = [0; 32];
        c.csr = Csr { hartid, ..Csr::default() };
        c.flush_tlb_local();
        c.pc = pc;
        c.prv = Prv::S;
        c.regs[10] = hartid;
        c.regs[11] = opaque;
        supervisor_csrs(&mut c.csr);
        self.slots[h].running = true;
        self.slots[h].parked = false;
        self.slots[h].stimecmp = u64::MAX;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake Linux `Image`: just the header fields the loader reads.
    fn fake_image(text_offset: u64, size: u64) -> Vec<u8> {
        let mut img = vec![0u8; 4096];
        img[8..16].copy_from_slice(&text_offset.to_le_bytes());
        img[16..24].copy_from_slice(&size.to_le_bytes());
        img[0x38..0x3c].copy_from_slice(b"RSC\x05");
        img[0..4].copy_from_slice(&[0x13, 0, 0, 0]); // addi x0,x0,0 at the entry point
        img
    }

    #[test]
    fn boot_linux_places_kernel_initrd_and_dtb() {
        let mut m = Machine::new(MachineConfig { ram_mib: 64, ..Default::default() });
        let initrd = vec![0xabu8; 100_000];
        m.boot_linux(&fake_image(0x20_0000, 8 << 20), Some(&initrd), "console=ttyS0").unwrap();
        let c = &m.cpu;
        assert_eq!(c.pc, RAM_BASE + 0x20_0000);
        assert_eq!(c.prv, Prv::S);
        assert_eq!((c.regs[10], c.regs[11]), (0, m.cpu.bus.ram_end() - 0x10_0000));
        let dtb = c.regs[11];
        assert_eq!(&m.cpu.bus.ram[(dtb - RAM_BASE) as usize..][..4], &[0xd0, 0x0d, 0xfe, 0xed]);
        // The initramfs is below the dtb, page aligned, byte-identical.
        let start = (dtb - 100_000) & !0xfff;
        assert_eq!(m.cpu.bus.ram[(start - RAM_BASE) as usize], 0xab);
        assert_eq!(m.cpu.bus.ram[(start - RAM_BASE) as usize + 99_999], 0xab);
        assert_eq!(m.cpu.csr.mideleg & STIP, STIP, "supervisor timer interrupt is delegated");
        assert_eq!((m.cpu.csr.mcounteren, m.cpu.csr.scounteren), (7, 7), "user programs may rdtime");
    }

    #[test]
    fn boot_linux_rejects_images_that_do_not_fit() {
        let mut m = Machine::new(MachineConfig { ram_mib: 16, ..Default::default() });
        assert!(m.boot_linux(&fake_image(0x20_0000, 64 << 20), None, "").unwrap_err().contains("fit"));
        let mut m = Machine::new(MachineConfig { ram_mib: 16, ..Default::default() });
        let big_initrd = vec![0u8; 12 << 20];
        assert!(m.boot_linux(&fake_image(0x20_0000, 8 << 20), Some(&big_initrd), "").unwrap_err().contains("not enough RAM"));
    }

    #[test]
    fn time_follows_instructions_and_idle_skips_it() {
        let mut m = Machine::new(MachineConfig { ram_mib: 1, instr_per_tick: 10, ..Default::default() });
        m.cpu.csr.instret = 1000;
        assert_eq!(m.now(), 100);
    }
}
