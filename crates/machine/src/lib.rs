//! An ARM64 `virt`-style machine around the Subimago core.
//!
//! RAM, a GICv3, the generic timer, a 16550 UART, virtio-9p over a layered VFS, virtio-net behind a
//! gateway, virtio-vsock, a test finisher, a generated device tree and native PSCI (so no firmware blob is needed).
//! With one core, time can derive from retired instructions, which keeps runs deterministic and lets idle time be
//! skipped. Several cores run at the same time, as processes or in wasm as Workers, on the host's clock.

#![cfg_attr(all(target_family = "wasm", target_feature = "atomics"), feature(stdarch_wasm_atomic_wait))]
#![cfg_attr(all(target_arch = "wasm64", target_feature = "atomics"), feature(simd_wasm64))]

mod clock;
mod dtb;
mod fdt;
mod gic;
mod machine;
mod mt;
mod psci;
mod share;
pub mod soc;
mod uart;
mod virtio;
mod virtio_net;
mod virtio_vsock;

pub use machine::{Machine, MachineConfig, Stop};
pub use mt::{CoreBus, CoreRunner, SharedSeg as Shared};

pub use soc::{Soc, RAM_BASE};
pub use subimago_core::Cpu;
pub use subimago_net as net;
pub use subimago_vfs as vfs;
