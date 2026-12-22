//! A RISC-V `virt`-style machine around the Subimago core.
//!
//! RAM, CLINT, PLIC, a 16550 UART, virtio-9p over a layered VFS, virtio-net behind
//! a gateway, a test finisher, a generated device tree
//! and a native SBI (so no firmware blob is needed). Time derives from retired
//! instructions, which keeps runs deterministic and lets idle time be skipped.

mod clint;
mod fdt;
mod machine;
#[cfg(not(target_family = "wasm"))]
mod mt;
mod plic;
mod sbi;
pub mod soc;
mod uart;
mod virtio;
mod virtio_net;

pub use machine::{Machine, MachineConfig, Stop};
pub use soc::{Soc, RAM_BASE};
pub use subimago_core::Cpu;
pub use subimago_net as net;
pub use subimago_vfs as vfs;
