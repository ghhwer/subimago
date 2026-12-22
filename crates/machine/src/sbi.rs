//! Native SBI: what an M-mode firmware (OpenSBI) would do, for as many harts as the machine has.

use crate::machine::Machine;
use crate::soc::RAM_BASE;
use crate::Stop;

const OK: i64 = 0;
const ERR_FAILED: i64 = -1;
const ERR_NOT_SUPPORTED: i64 = -2;
const ERR_INVALID_PARAM: i64 = -3;
const ERR_ALREADY_AVAILABLE: i64 = -6;

const EXT_BASE: u64 = 0x10;
const EXT_TIME: u64 = 0x5449_4d45;
const EXT_IPI: u64 = 0x73_5049;
const EXT_RFENCE: u64 = 0x5246_4e43;
const EXT_HSM: u64 = 0x48_534d;
const EXT_SRST: u64 = 0x5352_5354;
const EXT_DBCN: u64 = 0x4442_434e;

const SSIP: u64 = 1 << 1;

fn supported(eid: u64) -> bool {
    matches!(eid, 0..=8 | EXT_BASE | EXT_TIME | EXT_IPI | EXT_RFENCE | EXT_HSM | EXT_SRST | EXT_DBCN)
}

/// What the SBI needs from the machine it runs in. The same calls are served for harts
/// interleaved on one thread ([`Machine`]) and for harts on threads of their own.
pub(crate) trait SbiEnv {
    /// The calling hart, and how many there are.
    fn hart(&self) -> usize;
    fn harts(&self) -> usize;
    fn set_timer(&mut self, deadline: u64);
    fn console_put(&mut self, b: u8);
    fn console_get(&mut self) -> Option<u8>;
    /// Raise the supervisor software interrupt on these harts.
    fn send_ipi(&mut self, targets: &[usize]);
    /// Clear the caller's own supervisor software interrupt.
    fn clear_ipi(&mut self);
    /// Forget translations and decoded code on the caller (SBI fences are `sfence.vma` and `fence.i` together).
    fn local_fence(&mut self);
    /// The same on the other harts of `targets`, returning once they have.
    fn remote_fence(&mut self, targets: &[usize]);
    fn hart_start(&mut self, h: usize, pc: u64, opaque: u64);
    /// Stop the caller. False if it is the only hart.
    fn hart_stop(&mut self) -> bool;
    fn hart_running(&self, h: usize) -> bool;
    fn shutdown(&mut self, stop: Stop);
    fn ram_read(&mut self, addr: u64, len: u64) -> Option<Vec<u8>>;
    fn ram_write(&mut self, addr: u64, bytes: &[u8]) -> bool;
}

/// The harts a (mask, base) pair names; `None` if one does not exist. A base of -1 means all.
fn hart_mask(n: usize, mask: u64, base: u64) -> Option<Vec<usize>> {
    if base == u64::MAX {
        return Some((0..n).collect());
    }
    let mut out = Vec::new();
    for i in 0..64u64 {
        if mask >> i & 1 == 1 {
            let h = base.checked_add(i)? as usize;
            if h >= n {
                return None;
            }
            out.push(h);
        }
    }
    Some(out)
}

/// One SBI call: `r` holds x0..x31 of the caller. Returns what goes to a0 and a1, and whether
/// the call was a legacy one (those return a single value in a0).
pub(crate) fn sbi_call<E: SbiEnv>(env: &mut E, r: &[u64; 33]) -> (i64, u64, bool) {
    let (a0, a1, a2, fid, eid) = (r[10], r[11], r[12], r[16], r[17]);
    let legacy = eid <= 8;
    let (err, val): (i64, u64) = match eid {
        // ---- legacy (a0 = result only) ----
        0x00 => {
            env.set_timer(a0);
            (OK, 0)
        }
        0x01 => {
            env.console_put(a0 as u8);
            (OK, 0)
        }
        0x02 => match env.console_get() {
            Some(b) => (b as i64, 0),
            None => (-1, 0),
        },
        0x03 => {
            env.clear_ipi();
            (OK, 0)
        }
        0x04 => {
            let me = env.hart();
            env.send_ipi(&[me]);
            (OK, 0)
        }
        0x05..=0x07 => {
            env.local_fence();
            (OK, 0)
        }
        0x08 => {
            env.shutdown(Stop::Exit(0));
            (OK, 0)
        }
        // ---- base ----
        EXT_BASE => match fid {
            0 => (OK, 2 << 24),   // spec 2.0
            1 => (OK, 0x5342_494d), // impl id: "SBIM" (subimago)
            2 => (OK, 1),
            3 => (OK, supported(a0) as u64),
            4..=6 => (OK, 0),
            _ => (ERR_NOT_SUPPORTED, 0),
        },
        EXT_TIME if fid == 0 => {
            env.set_timer(a0);
            (OK, 0)
        }
        EXT_IPI if fid == 0 => match hart_mask(env.harts(), a0, a1) {
            // a0 = hart mask, a1 = mask base (-1: all harts)
            Some(targets) => {
                env.send_ipi(&targets);
                (OK, 0)
            }
            None => (ERR_INVALID_PARAM, 0),
        },
        EXT_RFENCE if fid <= 6 => match hart_mask(env.harts(), a0, a1) {
            Some(targets) => {
                env.local_fence();
                env.remote_fence(&targets);
                (OK, 0)
            }
            None => (ERR_INVALID_PARAM, 0),
        },
        EXT_HSM => match fid {
            0 => {
                // hart_start(hartid, start_addr, opaque)
                let h = a0 as usize;
                if a0 >= env.harts() as u64 {
                    (ERR_INVALID_PARAM, 0)
                } else if env.hart_running(h) {
                    (ERR_ALREADY_AVAILABLE, 0)
                } else {
                    env.hart_start(h, a1, a2);
                    (OK, 0)
                }
            }
            1 => {
                // hart_stop: the calling hart
                if env.hart_stop() { (OK, 0) } else { (ERR_FAILED, 0) }
            }
            2 => {
                if a0 >= env.harts() as u64 {
                    (ERR_INVALID_PARAM, 0)
                } else {
                    (OK, if env.hart_running(a0 as usize) { 0 } else { 1 }) // STARTED, STOPPED
                }
            }
            _ => (ERR_NOT_SUPPORTED, 0),
        },
        EXT_SRST if fid == 0 => {
            // a0 = reset type (0 shutdown, 1/2 reboot), a1 = reason
            env.shutdown(if a0 == 0 { Stop::Exit(if a1 == 0 { 0 } else { 1 }) } else { Stop::Reboot });
            (OK, 0)
        }
        EXT_DBCN => match fid {
            0 => {
                // console_write(num_bytes, base_lo, base_hi)
                match env.ram_read(a1 | a2 << 32, a0) {
                    Some(bytes) => {
                        bytes.into_iter().for_each(|b| env.console_put(b));
                        (OK, a0)
                    }
                    None => (ERR_INVALID_PARAM, 0),
                }
            }
            1 => {
                // console_read(num_bytes, base_lo, base_hi)
                let addr = a1 | a2 << 32;
                if env.ram_read(addr, a0).is_none() {
                    (ERR_INVALID_PARAM, 0)
                } else {
                    let mut got = Vec::new();
                    while (got.len() as u64) < a0 {
                        match env.console_get() {
                            Some(b) => got.push(b),
                            None => break,
                        }
                    }
                    env.ram_write(addr, &got);
                    (OK, got.len() as u64)
                }
            }
            2 => {
                env.console_put(a0 as u8);
                (OK, 0)
            }
            _ => (ERR_NOT_SUPPORTED, 0),
        },
        _ => (ERR_NOT_SUPPORTED, 0),
    };
    (err, val, legacy)
}

/// The environment of harts interleaved on one thread.
struct Interleaved<'a>(&'a mut Machine);

impl Machine {
    fn ram_slice(&self, addr: u64, len: u64) -> Option<std::ops::Range<usize>> {
        let off = addr.checked_sub(RAM_BASE)? as usize;
        let end = off.checked_add(len as usize)?;
        (end <= self.cpu.bus.ram.len()).then_some(off..end)
    }

    pub(crate) fn handle_sbi(&mut self) {
        let r = self.cpu.regs;
        let (err, val, legacy) = sbi_call(&mut Interleaved(self), &r);
        self.cpu.regs[10] = err as u64;
        if !legacy {
            self.cpu.regs[11] = val;
        }
    }
}

impl SbiEnv for Interleaved<'_> {
    fn hart(&self) -> usize {
        self.0.cur
    }
    fn harts(&self) -> usize {
        self.0.slots.len()
    }
    fn set_timer(&mut self, deadline: u64) {
        let c = self.0.cur;
        self.0.slots[c].stimecmp = deadline;
    }
    fn console_put(&mut self, b: u8) {
        self.0.cpu.bus.uart.write_tx(b);
    }
    fn console_get(&mut self) -> Option<u8> {
        self.0.cpu.bus.uart.pop_rx()
    }
    fn send_ipi(&mut self, targets: &[usize]) {
        for &h in targets {
            self.0.csr_of(h).mip |= SSIP;
        }
    }
    fn clear_ipi(&mut self) {
        self.0.cpu.csr.mip &= !SSIP;
    }
    fn local_fence(&mut self) {
        self.0.cpu.flush_tlb(); // also drops the decoded blocks, which every hart shares
    }
    fn remote_fence(&mut self, targets: &[usize]) {
        for &h in targets {
            if h != self.0.cur {
                self.0.slots[h].hart.flush_tlb();
            }
        }
    }
    fn hart_start(&mut self, h: usize, pc: u64, opaque: u64) {
        // `start_hart` switches harts: come back to the caller afterwards.
        let caller = self.0.cur;
        self.0.start_hart(h, pc, opaque);
        self.0.switch_to(caller);
    }
    fn hart_stop(&mut self) -> bool {
        if self.0.slots.len() == 1 {
            return false;
        }
        let c = self.0.cur;
        self.0.slots[c].running = false;
        true
    }
    fn hart_running(&self, h: usize) -> bool {
        self.0.slots[h].running
    }
    fn shutdown(&mut self, stop: Stop) {
        self.0.stop = Some(stop);
    }
    fn ram_read(&mut self, addr: u64, len: u64) -> Option<Vec<u8>> {
        let r = self.0.ram_slice(addr, len)?;
        Some(self.0.cpu.bus.ram[r].to_vec())
    }
    fn ram_write(&mut self, addr: u64, bytes: &[u8]) -> bool {
        match self.0.ram_slice(addr, bytes.len() as u64) {
            Some(r) => {
                self.0.cpu.bus.ram[r].copy_from_slice(bytes);
                true
            }
            None => false,
        }
    }
}
