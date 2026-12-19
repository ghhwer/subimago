//! Native SBI: what an M-mode firmware (OpenSBI) would do for a single hart.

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
                self.stimecmp = a0;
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
                self.stimecmp = a0;
                (OK, 0)
            }
            EXT_IPI if fid == 0 => {
                // a0 = hart mask, a1 = mask base (-1: all harts). Only hart 0 exists.
                if a1 == u64::MAX || (a1 == 0 && a0 & 1 == 1) {
                    self.cpu.csr.mip |= SSIP;
                }
                (OK, 0)
            }
            EXT_RFENCE if fid <= 6 => {
                self.cpu.flush_tlb();
                (OK, 0)
            }
            EXT_HSM => match fid {
                0 => (if a0 == 0 { ERR_ALREADY_AVAILABLE } else { ERR_INVALID_PARAM }, 0),
                1 => (ERR_FAILED, 0),
                2 => (if a0 == 0 { OK } else { ERR_INVALID_PARAM }, 0), // 0 = STARTED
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
