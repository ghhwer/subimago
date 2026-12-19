//! A RISC-V `virt`-style machine around the Subimago core.
//!
//! RAM, CLINT, PLIC, a 16550 UART, a test finisher, a generated device tree
//! and a native SBI (so no firmware blob is needed). Time derives from retired
//! instructions, which keeps runs deterministic and lets idle time be skipped.

mod clint;
mod fdt;
mod machine;
mod plic;
mod sbi;
pub mod soc;
mod uart;

pub use machine::{Machine, MachineConfig, Stop};
pub use soc::{Soc, RAM_BASE};
