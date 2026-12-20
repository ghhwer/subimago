//! The physical address map (QEMU `virt`-like) and the bus the CPU sees.

use crate::{clint::Clint, plic::Plic, uart::Uart, virtio::Virtio9p, virtio_net::VirtioNet};
use subimago_core::{Bus, BusError};

pub const RAM_BASE: u64 = 0x8000_0000;
pub const FINISHER_BASE: u64 = 0x10_0000;
pub const CLINT_BASE: u64 = 0x0200_0000;
pub const CLINT_SIZE: u64 = 0x1_0000;
pub const PLIC_BASE: u64 = 0x0c00_0000;
pub const PLIC_SIZE: u64 = 0x400_0000;
pub const UART_BASE: u64 = 0x1000_0000;
pub const UART_SIZE: u64 = 0x100;
pub const UART_IRQ: usize = 10;
pub const VIRTIO_BASE: u64 = 0x1000_1000;
pub const VIRTIO_SIZE: u64 = 0x1000;
pub const VIRTIO_IRQ: usize = 1;
pub const NET_BASE: u64 = 0x1000_2000;
pub const NET_IRQ: usize = 2;

pub struct Soc {
    pub ram: Vec<u8>,
    pub clint: Clint,
    pub plic: Plic,
    pub uart: Uart,
    /// The guest filesystem device, if one is attached.
    pub virtio: Option<Virtio9p>,
    /// The network card, if the guest has one.
    pub net: Option<VirtioNet>,
    /// Set when the guest writes the test-finisher (bare-metal tests).
    pub exit: Option<i32>,
}

impl Soc {
    pub fn new(ram_bytes: usize) -> Self {
        Self { ram: vec![0; ram_bytes], clint: Clint::default(), plic: Plic::default(), uart: Uart::default(), virtio: None, net: None, exit: None }
    }

    pub fn ram_end(&self) -> u64 {
        RAM_BASE + self.ram.len() as u64
    }

    /// Let the virtio device process whatever the guest queued (needs RAM access).
    pub fn service_virtio(&mut self, now_secs: u64) {
        if let Some(v) = self.virtio.as_mut() {
            v.service(&mut self.ram, RAM_BASE, now_secs);
        }
    }

    /// Move frames between the guest's network card and the gateway.
    pub fn service_net(&mut self, now_us: u64) {
        if let Some(n) = self.net.as_mut() {
            n.service(&mut self.ram, RAM_BASE, now_us);
        }
    }

    pub fn write_ram(&mut self, addr: u64, bytes: &[u8]) {
        let o = (addr - RAM_BASE) as usize;
        self.ram[o..o + bytes.len()].copy_from_slice(bytes);
    }
}

fn within(addr: u64, base: u64, size: u64) -> Option<u64> {
    (addr >= base && addr < base + size).then(|| addr - base)
}

impl Bus for Soc {
    #[inline(always)]
    fn ram(&mut self) -> Option<(&mut [u8], u64)> {
        Some((&mut self.ram, RAM_BASE))
    }

    #[inline]
    fn load(&mut self, addr: u64, size: u8) -> Result<u64, BusError> {
        if addr >= RAM_BASE {
            let o = (addr - RAM_BASE) as usize;
            let r = &self.ram;
            return match size {
                4 => r.get(o..o + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap()) as u64),
                8 => r.get(o..o + 8).map(|s| u64::from_le_bytes(s.try_into().unwrap())),
                1 => r.get(o).map(|&b| b as u64),
                _ => r.get(o..o + 2).map(|s| u16::from_le_bytes(s.try_into().unwrap()) as u64),
            }
            .ok_or(BusError);
        }
        if let Some(o) = within(addr, CLINT_BASE, CLINT_SIZE) {
            Ok(self.clint.read(o, size))
        } else if let Some(o) = within(addr, PLIC_BASE, PLIC_SIZE) {
            Ok(self.plic.read(o))
        } else if let Some(o) = within(addr, UART_BASE, UART_SIZE) {
            Ok(self.uart.read(o))
        } else if let Some(o) = within(addr, VIRTIO_BASE, VIRTIO_SIZE) {
            Ok(self.virtio.as_mut().map_or(0, |v| v.read(o, size)))
        } else if let Some(o) = within(addr, NET_BASE, VIRTIO_SIZE) {
            Ok(self.net.as_mut().map_or(0, |v| v.read(o, size)))
        } else if within(addr, FINISHER_BASE, 0x1000).is_some() {
            Ok(0)
        } else {
            Err(BusError)
        }
    }

    #[inline]
    fn store(&mut self, addr: u64, size: u8, v: u64) -> Result<(), BusError> {
        if addr >= RAM_BASE {
            let o = (addr - RAM_BASE) as usize;
            let r = &mut self.ram;
            let ok = match size {
                4 => r.get_mut(o..o + 4).map(|s| s.copy_from_slice(&(v as u32).to_le_bytes())),
                8 => r.get_mut(o..o + 8).map(|s| s.copy_from_slice(&v.to_le_bytes())),
                1 => r.get_mut(o).map(|b| *b = v as u8),
                _ => r.get_mut(o..o + 2).map(|s| s.copy_from_slice(&(v as u16).to_le_bytes())),
            };
            return ok.ok_or(BusError);
        }
        if let Some(o) = within(addr, CLINT_BASE, CLINT_SIZE) {
            self.clint.write(o, size, v);
        } else if let Some(o) = within(addr, PLIC_BASE, PLIC_SIZE) {
            self.plic.write(o, v);
        } else if let Some(o) = within(addr, UART_BASE, UART_SIZE) {
            self.uart.write(o, v);
        } else if let Some(o) = within(addr, VIRTIO_BASE, VIRTIO_SIZE) {
            if let Some(dev) = self.virtio.as_mut() {
                dev.write(o, size, v);
            }
        } else if let Some(o) = within(addr, NET_BASE, VIRTIO_SIZE) {
            if let Some(dev) = self.net.as_mut() {
                dev.write(o, size, v);
            }
        } else if within(addr, FINISHER_BASE, 0x1000).is_some() {
            // sifive_test: 0x5555 pass, 0x3333 fail (code in the upper half)
            match v & 0xffff {
                0x5555 => self.exit = Some(0),
                0x3333 => self.exit = Some(((v >> 16) as i32).max(1)),
                _ => {}
            }
        } else {
            return Err(BusError);
        }
        Ok(())
    }
}
