//! 16550A UART (what Linux calls ns16550a). Transmit is instantaneous; receive
//! is a byte queue fed by the host.

use std::collections::VecDeque;

#[derive(Default)]
pub struct Uart {
    rx: VecDeque<u8>,
    tx: Vec<u8>,
    ier: u8,
    lcr: u8,
    mcr: u8,
    fcr: u8,
    scr: u8,
    dll: u8,
    dlm: u8,
    /// A THR write happened since the last IIR read (THRE interrupt armed).
    thre_pending: bool,
}

const IER_RDA: u8 = 1;
const IER_THRE: u8 = 2;

impl Uart {
    pub fn push_rx(&mut self, bytes: &[u8]) {
        self.rx.extend(bytes);
    }

    pub fn pop_rx(&mut self) -> Option<u8> {
        self.rx.pop_front()
    }

    /// Console output waiting for the host.
    pub fn has_output(&self) -> bool {
        !self.tx.is_empty()
    }

    pub fn take_tx(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.tx)
    }

    /// Console output that bypasses the register interface (a hypercall console).
    pub fn write_tx(&mut self, b: u8) {
        self.tx.push(b);
    }

    fn iir(&self) -> u8 {
        let fifo = if self.fcr & 1 != 0 { 0xc0 } else { 0 };
        let id = if self.ier & IER_RDA != 0 && !self.rx.is_empty() {
            0b0100
        } else if self.ier & IER_THRE != 0 && self.thre_pending {
            0b0010
        } else {
            0b0001
        };
        fifo | id
    }

    pub fn irq(&self) -> bool {
        self.iir() & 1 == 0
    }

    fn dlab(&self) -> bool {
        self.lcr & 0x80 != 0
    }

    pub fn read(&mut self, off: u64) -> u64 {
        (match off {
            0 if self.dlab() => self.dll,
            0 => self.rx.pop_front().unwrap_or(0),
            1 if self.dlab() => self.dlm,
            1 => self.ier,
            2 => {
                let v = self.iir();
                if v & 0xf == 0b0010 {
                    self.thre_pending = false; // reading IIR clears THRE
                }
                v
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => 0x60 | !self.rx.is_empty() as u8, // THRE | TEMT | data ready
            6 => 0xb0,                              // DCD | DSR | CTS asserted
            7 => self.scr,
            _ => 0,
        }) as u64
    }

    pub fn write(&mut self, off: u64, v: u64) {
        let v = v as u8;
        match off {
            0 if self.dlab() => self.dll = v,
            0 => {
                self.tx.push(v);
                self.thre_pending = true;
            }
            1 if self.dlab() => self.dlm = v,
            1 => {
                self.ier = v & 0x0f;
                if self.ier & IER_THRE != 0 {
                    self.thre_pending = true; // enabling THRE with an empty holding reg fires
                }
            }
            2 => self.fcr = v,
            3 => self.lcr = v,
            4 => self.mcr = v,
            7 => self.scr = v,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transmit_and_line_status() {
        let mut u = Uart::default();
        assert_eq!(u.read(5) & 0x61, 0x60, "idle: THRE+TEMT, no data");
        u.write(0, b'h' as u64);
        u.write(0, b'i' as u64);
        assert_eq!(u.take_tx(), b"hi");
    }

    #[test]
    fn receive_interrupt_follows_data_and_ier() {
        let mut u = Uart::default();
        u.push_rx(b"x");
        assert!(!u.irq(), "RDA interrupt disabled");
        u.write(1, IER_RDA as u64);
        assert!(u.irq());
        assert_eq!(u.read(5) & 1, 1);
        assert_eq!(u.read(0), b'x' as u64);
        assert!(!u.irq(), "drained");
    }

    #[test]
    fn thre_interrupt_cleared_by_iir_read() {
        let mut u = Uart::default();
        u.write(1, IER_THRE as u64);
        assert!(u.irq());
        assert_eq!(u.read(2) & 0xf, 0b0010);
        assert!(!u.irq());
        u.write(0, b'a' as u64);
        assert!(u.irq(), "a new THR write re-arms it");
    }

    #[test]
    fn fifo_detection_and_divisor_latch() {
        let mut u = Uart::default();
        u.write(2, 1); // enable FIFOs
        assert_eq!(u.read(2) & 0xc0, 0xc0, "Linux detects a 16550A from IIR[7:6]");
        u.write(3, 0x80);
        u.write(0, 12);
        u.write(1, 0);
        assert_eq!((u.read(0), u.read(1)), (12, 0));
        u.write(3, 0x03);
        assert!(u.take_tx().is_empty(), "divisor writes are not output");
    }
}
