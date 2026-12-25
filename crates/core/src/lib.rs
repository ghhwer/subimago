//! Subimago CPU core: an RV64IMAFDC_Zicsr hart with M/S/U privilege and Sv39,
//! no I/O and no dependencies.
//!
//! The core only knows about a [`Bus`]. Everything else (RAM, devices, the
//! network) lives outside this crate so the core stays small and testable.

pub mod bus;
mod block;
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
mod x64;
mod jit;
pub mod cpu;
pub mod csr;
mod fpu;
mod mmu;
mod rvc;

pub use bus::{Bus, BusError, Ram};
pub use cpu::{Access, Cpu, Exception, Hart, Prv, Stats};
