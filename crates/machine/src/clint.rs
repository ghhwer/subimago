//! SiFive-style CLINT: software interrupt (msip), timer compare, free-running time.

/// Most harts a machine can have.
pub const MAX_HARTS: usize = 16;

pub struct Clint {
    /// Per hart: software-interrupt pending, and the timer compare.
    pub msip: [bool; MAX_HARTS],
    pub mtimecmp: [u64; MAX_HARTS],
    /// Mirror of the machine's current time, refreshed by the machine.
    pub mtime: u64,
}

impl Default for Clint {
    fn default() -> Self {
        Self { msip: [false; MAX_HARTS], mtimecmp: [u64::MAX; MAX_HARTS], mtime: 0 }
    }
}

impl Clint {
    pub fn timer_pending(&self, hart: usize) -> bool {
        self.mtime >= self.mtimecmp[hart]
    }

    pub fn read(&self, off: u64, size: u8) -> u64 {
        let word = |v: u64, o: u64| if size == 8 { v } else { (v >> (8 * (o & 4))) & 0xffff_ffff };
        match off {
            0x0000..=0x3fff if off & 3 == 0 && ((off >> 2) as usize) < MAX_HARTS => self.msip[(off >> 2) as usize] as u64,
            0x4000..=0xbff7 if ((off - 0x4000) >> 3) < MAX_HARTS as u64 => word(self.mtimecmp[((off - 0x4000) >> 3) as usize], off),
            0xbff8..=0xbfff => word(self.mtime, off),
            _ => 0,
        }
    }

    pub fn write(&mut self, off: u64, size: u8, v: u64) {
        let merge = |old: u64, o: u64| match size {
            8 => v,
            _ if o & 4 != 0 => (old & 0xffff_ffff) | (v & 0xffff_ffff) << 32,
            _ => (old & !0xffff_ffff) | (v & 0xffff_ffff),
        };
        match off {
            0x0000..=0x3fff if off & 3 == 0 && ((off >> 2) as usize) < MAX_HARTS => self.msip[(off >> 2) as usize] = v & 1 != 0,
            0x4000..=0xbff7 if ((off - 0x4000) >> 3) < MAX_HARTS as u64 => {
                let h = ((off - 0x4000) >> 3) as usize;
                self.mtimecmp[h] = merge(self.mtimecmp[h], off);
            }
            _ => {} // mtime is read-only here: time derives from retired instructions
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_compare_and_split_writes() {
        let mut c = Clint::default();
        assert!(!c.timer_pending(0));
        c.write(0x4000, 4, 100); // low half
        c.write(0x4004, 4, 0); // high half
        c.mtime = 99;
        assert!(!c.timer_pending(0));
        c.mtime = 100;
        assert!(c.timer_pending(0));
        assert_eq!(c.read(0x4000, 8), 100);
        c.write(0x4000, 8, u64::MAX);
        assert!(!c.timer_pending(0));
    }

    #[test]
    fn msip_and_mtime_reads() {
        let mut c = Clint::default();
        c.write(0, 4, 1);
        assert!(c.msip[0]);
        c.mtime = 0x1_2345_6789;
        assert_eq!(c.read(0xbff8, 8), 0x1_2345_6789);
        assert_eq!(c.read(0xbff8, 4), 0x2345_6789);
        assert_eq!(c.read(0xbffc, 4), 1);
    }
}

#[cfg(test)]
mod hart_tests {
    use super::*;

    #[test]
    fn each_hart_has_its_own_timer_and_software_interrupt() {
        let mut c = Clint::default();
        c.write(0x4000 + 8 * 3, 8, 50);
        c.write(4 * 2, 4, 1);
        c.mtime = 60;
        assert!(c.timer_pending(3) && !c.timer_pending(0) && !c.timer_pending(2));
        assert!(c.msip[2] && !c.msip[0] && !c.msip[3]);
        assert_eq!(c.read(0x4000 + 8 * 3, 8), 50);
        assert_eq!(c.read(8, 4), 1);
    }
}
