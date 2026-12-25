//! A RISC-V `virt`-style machine around the Subimago core.
//!
//! RAM, CLINT, PLIC, a 16550 UART, virtio-9p over a layered VFS, virtio-net behind
//! a gateway, a test finisher, a generated device tree
//! and a native SBI (so no firmware blob is needed). Time derives from retired
//! instructions, which keeps runs deterministic and lets idle time be skipped.

// The build with threads (`+atomics`, via -Zbuild-std) blocks on futex words directly.
#![cfg_attr(all(target_family = "wasm", target_feature = "atomics"), feature(stdarch_wasm_atomic_wait))]

mod clint;
mod fdt;
mod machine;
mod mt;
mod plic;
mod sbi;
pub mod soc;
mod uart;
mod virtio;
mod virtio_net;

pub use machine::{Machine, MachineConfig, Stop};
pub use mt::{HartBus, HartRunner, Shared};
pub use soc::{Soc, RAM_BASE};
pub use subimago_core::Cpu;
pub use subimago_net as net;
pub use subimago_vfs as vfs;
