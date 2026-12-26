//! The physical address map and the bus the CPU sees.

use crate::gic::Gic;
use crate::share::{map_common, unmap, Seg};
use subimago_core::{Bus, BusError, Gic as GicReg};
use crate::{uart::Uart, virtio::Virtio9p, virtio_net::VirtioNet, virtio_vsock::VirtioVsock};

pub const RAM_BASE: u64 = 0x4000_0000;
pub const GICD_BASE: u64 = 0x0800_0000;
pub const GICD_SIZE: u64 = 0x1_0000;
pub const GICR_BASE: u64 = 0x080a_0000;
pub const GICR_STRIDE: u64 = 0x2_0000;
pub const UART_BASE: u64 = 0x0900_0000;
pub const UART_SIZE: u64 = 0x100;
pub const VIRTIO_BASE: u64 = 0x0a00_0000;
pub const VIRTIO_SIZE: u64 = 0x1000;
pub const NET_BASE: u64 = 0x0a00_1000;
pub const VSOCK_BASE: u64 = 0x0a00_2000;
pub const FINISHER_BASE: u64 = 0x0b00_0000;
/// Interrupt numbers of the devices (shared interrupts start at 32).
pub const UART_IRQ: usize = 33;
pub const VIRTIO_IRQ: usize = 48;
pub const NET_IRQ: usize = 49;
pub const VSOCK_IRQ: usize = 50;
/// Most cores a machine can have: one affinity level's worth for software interrupts.
pub const MAX_CORES: usize = 16;

/// Guest RAM: zeroed, page aligned (the guest's atomics need the host address aligned), never moves.
pub struct Ram {
    ptr: *mut u8,
    len: usize,
    /// What `ptr` points into; `None`: a mapping shared with forked processes.
    heap: Option<*mut u8>,
}

impl Ram {
    /// A page more than asked for, to align in. (Asked for aligned memory, the allocator would clear it by hand, and so
    /// touch all of it, instead of getting it from the OS as zeros.)
    fn layout(len: usize) -> std::alloc::Layout {
        std::alloc::Layout::from_size_align(len.checked_add(4096).expect("guest RAM size"), 16).expect("guest RAM size")
    }
    fn new(len: usize, common: bool) -> Self {
        if common {
            return Self { ptr: map_common(len), len, heap: None };
        }
        let p = unsafe { std::alloc::alloc_zeroed(Self::layout(len)) };
        assert!(!p.is_null(), "no memory for guest RAM");
        Self { ptr: unsafe { p.add(p.align_offset(4096)) }, len, heap: Some(p) }
    }
}
impl Drop for Ram {
    fn drop(&mut self) {
        unsafe {
            match self.heap {
                Some(p) => std::alloc::dealloc(p, Self::layout(self.len)),
                None => unmap(self.ptr, self.len),
            }
        }
    }
}
impl std::ops::Deref for Ram {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}
impl std::ops::DerefMut for Ram {
    fn deref_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

pub struct Soc {
    pub ram: Ram,
    pub gic: Seg<Gic>,
    pub uart: Uart,
    /// The guest filesystem device, if one is attached.
    pub virtio: Option<Virtio9p>,
    /// The network card, if the guest has one.
    pub net: Option<VirtioNet>,
    /// Streams between the host and programs in the guest, if there are any.
    pub vsock: Option<VirtioVsock>,
    /// Set when the guest writes the test finisher (bare-metal tests).
    pub exit: Option<i32>,
    /// Invalidations one core broadcast, for the machine to pass on to the others (cores on one thread).
    pub remote: Vec<[u64; 2]>,
}

impl Soc {
    /// `common`: RAM and the interrupt controller stay shared with processes forked later.
    pub fn new(ram_bytes: usize, cores: usize, common: bool) -> Self {
        Self { ram: Ram::new(ram_bytes, common), gic: Seg::new(Gic::new(cores), common), uart: Uart::default(), virtio: None, net: None, vsock: None, exit: None, remote: Vec::new() }
    }

    pub fn ram_end(&self) -> u64 {
        RAM_BASE + self.ram.len() as u64
    }

    /// Let the devices look at their queues and drive their interrupt lines. `now` in ticks of 100 ns.
    pub fn service(&mut self, now: u64) {
        if let Some(v) = self.virtio.as_mut() {
            v.service(&mut self.ram, RAM_BASE, now / 10_000_000);
        }
        if let Some(n) = self.net.as_mut() {
            n.service(&mut self.ram, RAM_BASE, now / 10);
        }
        if let Some(v) = self.vsock.as_mut() {
            v.service(&mut self.ram, RAM_BASE);
        }
        self.update_lines();
    }

    pub fn update_lines(&mut self) {
        self.gic.set_spi(UART_IRQ, self.uart.irq());
        self.gic.set_spi(VIRTIO_IRQ, self.virtio.as_ref().is_some_and(|v| v.irq()));
        self.gic.set_spi(NET_IRQ, self.net.as_ref().is_some_and(|n| n.irq()));
        self.gic.set_spi(VSOCK_IRQ, self.vsock.as_ref().is_some_and(|v| v.irq()));
    }

    pub fn write_ram(&mut self, addr: u64, bytes: &[u8]) {
        let o = (addr - RAM_BASE) as usize;
        self.ram[o..o + bytes.len()].copy_from_slice(bytes);
    }

    /// A load (`v` none) or store of the interrupt controller's registers, if that is what is at `addr`.
    pub fn gic_access(&mut self, addr: u64, size: u8, v: Option<u64>) -> Option<u64> {
        let dist = within(addr, GICD_BASE, GICD_SIZE);
        let o = dist.or_else(|| within(addr, GICR_BASE, GICR_STRIDE * MAX_CORES as u64))?;
        Some(match (dist.is_some(), v) {
            (true, None) => self.gic.dist_read(o, size),
            (false, None) => self.gic.redist_read(o, size),
            (true, Some(v)) => {
                self.gic.dist_write(o, size, v);
                0
            }
            (false, Some(v)) => {
                self.gic.redist_write(o, size, v);
                0
            }
        })
    }

    fn ram_range(&self, addr: u64, size: u8) -> Option<std::ops::Range<usize>> {
        let o = addr.checked_sub(RAM_BASE)? as usize;
        (o.checked_add(size as usize)? <= self.ram.len()).then_some(o..o + size as usize)
    }
}

fn within(addr: u64, base: u64, size: u64) -> Option<u64> {
    (addr >= base && addr < base + size).then(|| addr - base)
}

impl Bus for Soc {
    fn ram(&mut self) -> (*mut u8, usize, u64) {
        (self.ram.ptr, self.ram.len, RAM_BASE)
    }

    fn load(&mut self, addr: u64, size: u8) -> Result<u64, BusError> {
        if addr >= RAM_BASE {
            let r = self.ram_range(addr, size).ok_or(BusError)?;
            let mut b = [0u8; 8];
            b[..size as usize].copy_from_slice(&self.ram[r]);
            return Ok(u64::from_le_bytes(b));
        }
        let v = if let Some(o) = within(addr, UART_BASE, UART_SIZE) {
            self.uart.read(o)
        } else if let Some(o) = within(addr, VIRTIO_BASE, VIRTIO_SIZE) {
            self.virtio.as_mut().map_or(0, |v| v.read(o, size))
        } else if let Some(o) = within(addr, NET_BASE, VIRTIO_SIZE) {
            self.net.as_mut().map_or(0, |v| v.read(o, size))
        } else if let Some(o) = within(addr, VSOCK_BASE, VIRTIO_SIZE) {
            self.vsock.as_mut().map_or(0, |v| v.read(o, size))
        } else if let Some(v) = self.gic_access(addr, size, None) {
            v
        } else if within(addr, FINISHER_BASE, 0x1000).is_some() {
            0
        } else {
            return Err(BusError);
        };
        self.update_lines();
        Ok(v)
    }

    fn store(&mut self, addr: u64, size: u8, v: u64) -> Result<(), BusError> {
        if addr >= RAM_BASE {
            let r = self.ram_range(addr, size).ok_or(BusError)?;
            self.ram[r].copy_from_slice(&v.to_le_bytes()[..size as usize]);
            return Ok(());
        }
        if let Some(o) = within(addr, UART_BASE, UART_SIZE) {
            self.uart.write(o, v);
        } else if let Some(o) = within(addr, VIRTIO_BASE, VIRTIO_SIZE) {
            if let Some(dev) = self.virtio.as_mut() {
                dev.write(o, size, v);
            }
        } else if let Some(o) = within(addr, NET_BASE, VIRTIO_SIZE) {
            if let Some(dev) = self.net.as_mut() {
                dev.write(o, size, v);
            }
        } else if let Some(o) = within(addr, VSOCK_BASE, VIRTIO_SIZE) {
            if let Some(dev) = self.vsock.as_mut() {
                dev.write(o, size, v);
            }
        } else if self.gic_access(addr, size, Some(v)).is_some() {
        } else if within(addr, FINISHER_BASE, 0x1000).is_some() {
            // 0x5555 pass, 0x3333 fail (code in the upper half)
            match v & 0xffff {
                0x5555 => self.exit = Some(0),
                0x3333 => self.exit = Some(((v >> 16) as i32).max(1)),
                _ => {}
            }
        } else {
            return Err(BusError);
        }
        self.update_lines();
        Ok(())
    }

    fn gic_read(&mut self, core: usize, reg: GicReg) -> u64 {
        self.gic.reg_read(core, reg)
    }
    fn gic_write(&mut self, core: usize, reg: GicReg, v: u64) {
        self.gic.reg_write(core, reg, v)
    }
    fn set_ppi(&mut self, core: usize, irq: u32, level: bool) {
        self.gic.set_ppi(core, irq as usize, level);
    }
    fn irq_line(&mut self, core: usize) -> bool {
        self.gic.signalled(core)
    }
    fn broadcast(&mut self, _core: usize, op: [u64; 2], _asid: Option<u16>) {
        self.remote.push(op);
    }
}
