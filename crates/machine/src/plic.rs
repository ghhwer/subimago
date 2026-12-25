//! SiFive-style PLIC with 31 sources and 2 contexts per hart (hart h: M = 2h, S = 2h + 1).
//! Sources are level-triggered; a claimed source is masked until completed.

pub const SOURCES: usize = 32;
pub const CONTEXTS: usize = 2 * crate::clint::MAX_HARTS;

#[derive(Default)]
pub struct Plic {
    priority: [u32; SOURCES],
    /// Raw device line levels.
    level: u32,
    /// Claimed but not yet completed.
    in_flight: u32,
    enable: [u32; CONTEXTS],
    threshold: [u32; CONTEXTS],
}

impl Plic {
    pub fn set_irq(&mut self, src: usize, level: bool) {
        debug_assert!(src > 0 && src < SOURCES);
        if level {
            self.level |= 1 << src;
        } else {
            self.level &= !(1 << src);
        }
    }

    fn pending(&self) -> u32 {
        self.level & !self.in_flight
    }

    /// Best claimable source for a context, if any.
    fn best(&self, ctx: usize) -> Option<usize> {
        let cand = self.pending() & self.enable[ctx];
        (1..SOURCES)
            .filter(|&s| cand >> s & 1 == 1 && self.priority[s] > self.threshold[ctx])
            .max_by_key(|&s| (self.priority[s], std::cmp::Reverse(s)))
    }

    /// Should the context's external-interrupt line be raised?
    pub fn irq_for(&self, ctx: usize) -> bool {
        self.best(ctx).is_some()
    }

    pub fn read(&mut self, off: u64) -> u64 {
        match off {
            0x0..=0x7f => self.priority[(off / 4) as usize] as u64,
            0x1000 => self.pending() as u64,
            0x2000..=0x3fff => {
                let ctx = ((off - 0x2000) / 0x80) as usize;
                if ctx < CONTEXTS && (off - 0x2000) % 0x80 == 0 { self.enable[ctx] as u64 } else { 0 }
            }
            0x20_0000..=0x3f_ffff => {
                let ctx = ((off - 0x20_0000) / 0x1000) as usize;
                if ctx >= CONTEXTS {
                    return 0;
                }
                match (off - 0x20_0000) % 0x1000 {
                    0 => self.threshold[ctx] as u64,
                    4 => match self.best(ctx) {
                        Some(s) => {
                            self.in_flight |= 1 << s;
                            s as u64
                        }
                        None => 0,
                    },
                    _ => 0,
                }
            }
            _ => 0,
        }
    }

    pub fn write(&mut self, off: u64, v: u64) {
        let v = v as u32;
        match off {
            0x4..=0x7f => self.priority[(off / 4) as usize] = v & 7,
            0x2000..=0x3fff => {
                let ctx = ((off - 0x2000) / 0x80) as usize;
                if ctx < CONTEXTS && (off - 0x2000) % 0x80 == 0 {
                    self.enable[ctx] = v & !1;
                }
            }
            0x20_0000..=0x3f_ffff => {
                let ctx = ((off - 0x20_0000) / 0x1000) as usize;
                if ctx >= CONTEXTS {
                    return;
                }
                match (off - 0x20_0000) % 0x1000 {
                    0 => self.threshold[ctx] = v & 7,
                    4 => {
                        if (v as usize) < SOURCES {
                            self.in_flight &= !(1 << v); // complete
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Plic {
        let mut p = Plic::default();
        p.write(4 * 10, 3); // priority of source 10
        p.write(0x2000 + 0x80, 1 << 10); // enable src 10 on S context
        p.write(0x20_1000, 0); // threshold 0
        p
    }

    #[test]
    fn claim_complete_cycle_is_level_triggered() {
        let mut p = setup();
        assert!(!p.irq_for(1));
        p.set_irq(10, true);
        assert!(p.irq_for(1));
        assert!(!p.irq_for(0), "not enabled on the M context");
        assert_eq!(p.read(0x20_1004), 10, "claim");
        assert!(!p.irq_for(1), "masked while in flight");
        assert_eq!(p.read(0x20_1004), 0, "nothing else to claim");
        p.write(0x20_1004, 10); // complete while line still high
        assert!(p.irq_for(1), "re-raised: level-triggered");
        p.set_irq(10, false);
        assert!(!p.irq_for(1));
    }

    #[test]
    fn threshold_and_priority_order() {
        let mut p = setup();
        p.write(4 * 5, 6);
        p.write(0x2000 + 0x80, 1 << 10 | 1 << 5);
        p.set_irq(10, true);
        p.set_irq(5, true);
        assert_eq!(p.read(0x20_1004), 5, "higher priority first");
        p.write(0x20_1000, 3);
        assert!(!p.irq_for(1), "src 10 (prio 3) not above threshold 3");
    }
}
