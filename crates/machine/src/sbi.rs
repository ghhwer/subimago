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

impl Machine {
    /// The harts a (mask, base) pair names; `None` if one does not exist. A base of -1 means all.
    fn hart_mask(&self, mask: u64, base: u64) -> Option<Vec<usize>> {
        let n = self.slots.len();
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

    fn ram_slice(&self, addr: u64, len: u64) -> Option<std::ops::Range<usize>> {
        let off = addr.checked_sub(RAM_BASE)? as usize;
        let end = off.checked_add(len as usize)?;
        (end <= self.cpu.bus.ram.len()).then_some(off..end)
    }

    pub(crate) fn handle_sbi(&mut self) {
        let r = self.cpu.regs;
        let (a0, a1, a2, fid, eid) = (r[10], r[11], r[12], r[16], r[17]);
        let legacy = eid <= 8;
        let (err, val): (i64, u64) = match eid {
            // ---- legacy (a0 = result only) ----
            0x00 => {
                self.slots[self.cur].stimecmp = a0;
                (OK, 0)
            }
            0x01 => {
                self.cpu.bus.uart.write_tx(a0 as u8);
                (OK, 0)
            }
            0x02 => match self.cpu.bus.uart.pop_rx() {
                Some(b) => (b as i64, 0),
                None => (-1, 0),
            },
            0x03 => {
                self.cpu.csr.mip &= !SSIP;
                (OK, 0)
            }
            0x04 => {
                self.cpu.csr.mip |= SSIP;
                (OK, 0)
            }
            0x05..=0x07 => {
                self.cpu.flush_tlb();
                (OK, 0)
            }
            0x08 => {
                self.stop = Some(Stop::Exit(0));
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
                self.slots[self.cur].stimecmp = a0;
                (OK, 0)
            }
            EXT_IPI if fid == 0 => match self.hart_mask(a0, a1) {
                // a0 = hart mask, a1 = mask base (-1: all harts)
                Some(targets) => {
                    for h in targets {
                        self.csr_of(h).mip |= SSIP;
                    }
                    (OK, 0)
                }
                None => (ERR_INVALID_PARAM, 0),
            },
            EXT_RFENCE if fid <= 6 => match self.hart_mask(a0, a1) {
                // Remote fences: shared decoded blocks are dropped by the local flush, and every
                // other hart in the mask forgets its translations.
                Some(targets) => {
                    for h in targets {
                        if h != self.cur {
                            self.slots[h].hart.flush_tlb();
                        }
                    }
                    self.cpu.flush_tlb();
                    (OK, 0)
                }
                None => (ERR_INVALID_PARAM, 0),
            },
            EXT_HSM => match fid {
                0 => {
                    // hart_start(hartid, start_addr, opaque)
                    let h = a0 as usize;
                    if a0 >= self.slots.len() as u64 {
                        (ERR_INVALID_PARAM, 0)
                    } else if self.slots[h].running {
                        (ERR_ALREADY_AVAILABLE, 0)
                    } else {
                        // `start_hart` switches harts: say who is calling first.
                        let caller = self.cur;
                        self.start_hart(h, a1, a2);
                        self.switch_to(caller);
                        (OK, 0)
                    }
                }
                1 => {
                    // hart_stop: the calling hart
                    if self.slots.len() == 1 {
                        (ERR_FAILED, 0)
                    } else {
                        self.slots[self.cur].running = false;
                        (OK, 0)
                    }
                }
                2 => match self.slots.get(a0 as usize) {
                    Some(s) => (OK, if s.running { 0 } else { 1 }), // STARTED, STOPPED
                    None => (ERR_INVALID_PARAM, 0),
                },
                _ => (ERR_NOT_SUPPORTED, 0),
            },
            EXT_SRST if fid == 0 => {
                // a0 = reset type (0 shutdown, 1/2 reboot), a1 = reason
                self.stop = Some(if a0 == 0 { Stop::Exit(if a1 == 0 { 0 } else { 1 }) } else { Stop::Reboot });
                (OK, 0)
            }
            EXT_DBCN => match fid {
                0 => {
                    // console_write(num_bytes, base_lo, base_hi)
                    let addr = a1 | a2 << 32;
                    match self.ram_slice(addr, a0) {
                        Some(range) => {
                            let bytes = self.cpu.bus.ram[range].to_vec();
                            bytes.into_iter().for_each(|b| self.cpu.bus.uart.write_tx(b));
                            (OK, a0)
                        }
                        None => (ERR_INVALID_PARAM, 0),
                    }
                }
                1 => {
                    // console_read(num_bytes, base_lo, base_hi)
                    let addr = a1 | a2 << 32;
                    match self.ram_slice(addr, a0) {
                        Some(range) => {
                            let mut n = 0;
                            for i in range {
                                match self.cpu.bus.uart.pop_rx() {
                                    Some(b) => {
                                        self.cpu.bus.ram[i] = b;
                                        n += 1;
                                    }
                                    None => break,
                                }
                            }
                            (OK, n)
                        }
                        None => (ERR_INVALID_PARAM, 0),
                    }
                }
                2 => {
                    self.cpu.bus.uart.write_tx(a0 as u8);
                    (OK, 0)
                }
                _ => (ERR_NOT_SUPPORTED, 0),
            },
            _ => (ERR_NOT_SUPPORTED, 0),
        };
        self.cpu.regs[10] = err as u64;
        if !legacy {
            self.cpu.regs[11] = val;
        }
    }
}
