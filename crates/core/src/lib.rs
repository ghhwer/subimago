//! Subimago's AArch64 core: EL0 and EL1 of ARMv8.0 with Advanced SIMD, plus LSE atomics, CRC32, AES, SHA-1 and SHA-256.
//! No I/O and no dependencies.
//!
//! The core only knows about a [`Bus`]. RAM, the interrupt controller and the devices live outside.
//! See docs/DESIGN.md for the design.

mod bus;
mod cpu;
mod crypto;
mod exec;
mod jit;
mod jit_simd;
mod mem;
mod op;
mod simd;
mod softfp;
mod sys;

pub use bus::{Bus, BusError, Gic};
pub use cpu::{Cpu, Core, Stats, PPI_VTIMER};
pub use sys::everything_changed;
