//! SiFive-style CLINT: software interrupt (msip), timer compare, free-running time.

pub struct Clint {
    pub msip: bool,
    pub mtimecmp: u64,
    /// Mirror of the machine's current time, refreshed by the machine.
    pub mtime: u64,
}

impl Default for Clint {
    fn default() -> Self {
        Self { msip: false, mtimecmp: u64::MAX, mtime: 0 }
    }
}

impl Clint {
    pub fn timer_pending(&self) -> bool {
        self.mtime >= self.mtimecmp
    }

    pub fn read(&self, off: u64, size: u8) -> u64 {
        let word = |v: u64, o: u64| if size == 8 { v } else { (v >> (8 * (o & 4))) & 0xffff_ffff };
        match off & !7 {
            0x0000 if off < 4 => self.msip as u64,
            0x4000 => word(self.mtimecmp, off),
            0xbff8 => word(self.mtime, off),
            _ => 0,
        }
    }

    pub fn write(&mut self, off: u64, size: u8, v: u64) {
        let merge = |old: u64, o: u64| match size {
            8 => v,
            _ if o & 4 != 0 => (old & 0xffff_ffff) | (v & 0xffff_ffff) << 32,
            _ => (old & !0xffff_ffff) | (v & 0xffff_ffff),
        };
        match off & !7 {
            0x0000 if off < 4 => self.msip = v & 1 != 0,
            0x4000 => self.mtimecmp = merge(self.mtimecmp, off),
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
        assert!(!c.timer_pending());
        c.write(0x4000, 4, 100); // low half
        c.write(0x4004, 4, 0); // high half
        c.mtime = 99;
        assert!(!c.timer_pending());
        c.mtime = 100;
        assert!(c.timer_pending());
        assert_eq!(c.read(0x4000, 8), 100);
        c.write(0x4000, 8, u64::MAX);
        assert!(!c.timer_pending());
    }

    #[test]
    fn msip_and_mtime_reads() {
        let mut c = Clint::default();
        c.write(0, 4, 1);
        assert!(c.msip);
        c.mtime = 0x1_2345_6789;
        assert_eq!(c.read(0xbff8, 8), 0x1_2345_6789);
        assert_eq!(c.read(0xbff8, 4), 0x2345_6789);
        assert_eq!(c.read(0xbffc, 4), 1);
    }
}
