//! Guest time that is the host's clock: the only place that reads it. With `fast_forward` there is none: time is counted in
//! instructions then (`Machine::now`).

#[cfg(target_family = "wasm")]
use crate::machine::TICKS_PER_US;
use std::sync::atomic::{AtomicU64, Ordering::*};
#[cfg(not(target_family = "wasm"))]
use std::time::Instant;

/// How many instructions a core runs, at most, before the clock is read to see whether a timer is due: a millisecond or less at full
/// speed. Not every slice, because on some hosts reading it takes as long as running one.
pub(crate) const LOOK: u64 = 1 << 17;

/// Cores that run at once share it, in memory they have in common.
pub(crate) struct Clock {
    host: Host,
    /// Guest time in ticks when the host's clock was started.
    base: u64,
    /// Idle time that was skipped.
    skipped: AtomicU64,
    /// The latest time anyone was told. Two cores' host clocks can differ a little, and time must not go back from one to the other.
    latest: AtomicU64,
}

impl Clock {
    pub fn new(base: u64) -> Self {
        Self { host: Host::new(), base, skipped: AtomicU64::new(0), latest: AtomicU64::new(base) }
    }

    /// Read it: guest time in ticks.
    pub fn now(&self) -> u64 {
        let now = self.base + self.skipped.load(SeqCst) + self.host.ticks();
        self.latest.fetch_max(now, SeqCst).max(now)
    }

    /// What it showed when someone last read it.
    pub fn last(&self) -> u64 {
        self.latest.load(SeqCst)
    }

    #[cfg(any(target_family = "wasm", test))]
    pub fn skip(&self, ticks: u64) {
        self.skipped.fetch_add(ticks, SeqCst);
    }

    /// Ticks since it was started, for short waits on the host.
    #[cfg(not(target_family = "wasm"))]
    pub fn ticks(&self) -> u64 {
        self.host.ticks()
    }
}

#[cfg(target_family = "wasm")]
struct Host {
    t0: f64,
}

#[cfg(target_family = "wasm")]
impl Host {
    fn new() -> Self {
        Self { t0: Self::ms() }
    }

    fn ms() -> f64 {
        #[link(wasm_import_module = "env")]
        extern "C" {
            /// Milliseconds since some moment that is the same for all Workers.
            fn clock_ms() -> f64;
        }
        unsafe { clock_ms() }
    }

    fn ticks(&self) -> u64 {
        ((Self::ms() - self.t0) * 1000.0 * TICKS_PER_US as f64) as u64
    }
}

/// Reading the OS clock can cost microseconds, so on x86-64 the time-stamp counter is calibrated once against it and read from there.
#[cfg(not(target_family = "wasm"))]
struct Host {
    t0: Instant,
    #[cfg(target_arch = "x86_64")]
    tsc0: u64,
    /// TSC counts per 100 ns, in 32.32 fixed point; 0: use `t0`.
    #[cfg(target_arch = "x86_64")]
    per_tick: u64,
}

#[cfg(not(target_family = "wasm"))]
impl Host {
    fn new() -> Self {
        let t0 = Instant::now();
        #[cfg(target_arch = "x86_64")]
        {
            let tsc0 = unsafe { core::arch::x86_64::_rdtsc() };
            // Calibrate over a few milliseconds.
            while t0.elapsed() < std::time::Duration::from_millis(4) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_goes_on_from_where_it_starts_and_never_back() {
        let c = Clock::new(1000);
        assert_eq!(c.last(), 1000);
        let a = c.now();
        assert!(a >= 1000 && c.last() == a);
        c.skip(50_000_000);
        assert!(c.now() >= a + 50_000_000);
        // Another core's clock was ahead.
        let ahead = c.now() + 10_000_000;
        c.latest.store(ahead, SeqCst);
        assert_eq!(c.now(), ahead);
    }
}
