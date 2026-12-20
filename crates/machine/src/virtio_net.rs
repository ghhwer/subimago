//! virtio-net: the guest's ethernet card, wired to the gateway.

use crate::virtio::Mmio;
use subimago_net::Gateway;

const DEVICE_ID_NET: u32 = 1;
const F_MAC: u64 = 1 << 5;
const RX: usize = 0;
const TX: usize = 1;
/// struct virtio_net_hdr with `num_buffers` (VERSION_1). We offer no offloads.
const HDR: usize = 12;
const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

pub struct VirtioNet {
    mmio: Mmio,
    pub gateway: Gateway,
}

impl VirtioNet {
    pub fn new(gateway: Gateway) -> Self {
        Self { mmio: Mmio::new(DEVICE_ID_NET, F_MAC, 2), gateway }
    }

    pub fn irq(&self) -> bool {
        self.mmio.irq()
    }

    pub fn read(&mut self, off: u64, size: u8) -> u64 {
        self.mmio.read(off, size, &GUEST_MAC)
    }

    pub fn write(&mut self, off: u64, size: u8, v: u64) {
        self.mmio.write(off, size, v);
    }

    /// Move frames between the rings and the gateway. `now_us` is guest time.
    pub fn service(&mut self, ram: &mut [u8], base: u64, now_us: u64) {
        let kicked = std::mem::take(&mut self.mmio.notify);
        if kicked && self.mmio.live(TX) && self.transmit(ram, base).is_none() {
            self.mmio.broken();
        }
        let ran = self.gateway.needs_poll(now_us);
        if ran {
            self.gateway.poll(now_us);
        }
        if (kicked || ran) && self.gateway.has_frame() && self.mmio.live(RX) && self.receive(ram, base).is_none() {
            self.mmio.broken();
        }
    }

    fn transmit(&mut self, ram: &mut [u8], base: u64) -> Option<()> {
        while let Some(chain) = self.mmio.peek(TX, ram, base)? {
            if let Some(frame) = chain.req.get(HDR..) {
                self.gateway.guest_frame(frame.to_vec());
            }
            self.mmio.complete(TX, ram, base, chain, &[])?;
        }
        Some(())
    }

    /// Fill posted buffers. Frames stay in the gateway until there is one.
    fn receive(&mut self, ram: &mut [u8], base: u64) -> Option<()> {
        while self.gateway.has_frame() {
            let Some(chain) = self.mmio.peek(RX, ram, base)? else { break };
            let mut buf = vec![0u8; HDR];
            buf[10] = 1; // num_buffers
            buf.extend(self.gateway.pop_frame()?);
            self.mmio.complete(RX, ram, base, chain, &buf)?;
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use subimago_net::NetConfig;

    const BASE: u64 = 0x8000_0000;

    /// Queue `q` lives at `0x1000 * (3q + 1..)`, with one descriptor posted.
    fn post(d: &mut VirtioNet, ram: &mut [u8], q: u64, buf: u64, len: u32, writable: bool) {
        let at = 0x1000 * (3 * q + 1);
        let (desc, avail, used) = (BASE + at, BASE + at + 0x1000, BASE + at + 0x2000);
        d.write(0x30, 4, q);
        d.write(0x38, 4, 8);
        for (r, a) in [(0x80, desc), (0x90, avail), (0xa0, used)] {
            d.write(r, 4, a & 0xffff_ffff);
            d.write(r + 4, 4, a >> 32);
        }
        d.write(0x44, 4, 1);
        let o = at as usize;
        ram[o..o + 8].copy_from_slice(&(BASE + buf).to_le_bytes());
        ram[o + 8..o + 12].copy_from_slice(&len.to_le_bytes());
        ram[o + 12..o + 14].copy_from_slice(&if writable { 2u16 } else { 0 }.to_le_bytes());
        ram[o + 0x1002..o + 0x1004].copy_from_slice(&1u16.to_le_bytes());
    }

    #[test]
    fn a_dhcp_request_comes_back_as_a_reply() {
        let mut d = VirtioNet::new(Gateway::new(NetConfig::default()));
        assert_eq!(d.read(8, 4), 1);
        assert_eq!(d.read(0x100, 1), 0x52);
        for v in [1, 3] {
            d.write(0x70, 4, v);
        }
        d.write(0x24, 4, 1);
        d.write(0x20, 4, 1);
        d.write(0x70, 4, 15);
        let mut ram = vec![0u8; 0x10000];
        // Header, then an Ethernet + IPv4 + UDP DHCPDISCOVER.
        let mut dhcp = vec![0u8; 240];
        dhcp[0] = 1;
        dhcp[236..].copy_from_slice(&[99, 130, 83, 99]);
        dhcp.extend([53, 1, 1, 255]);
        let mut f = vec![0u8; HDR];
        f.extend([0xff; 6]);
        f.extend(GUEST_MAC);
        f.extend([8, 0, 0x45, 0]);
        f.extend((28 + dhcp.len() as u16).to_be_bytes());
        f.extend([0, 0, 0, 0, 64, 17, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255, 0, 68, 0, 67]);
        f.extend((8 + dhcp.len() as u16).to_be_bytes());
        f.extend([0, 0]);
        f.extend(&dhcp);
        ram[0x8000..0x8000 + f.len()].copy_from_slice(&f);
        post(&mut d, &mut ram, TX as u64, 0x8000, f.len() as u32, false);
        post(&mut d, &mut ram, RX as u64, 0x9000, 1526, true);
        d.write(0x50, 4, TX as u64);
        d.service(&mut ram, BASE, 1);
        assert!(d.irq());
        let reply = &ram[0x9000 + HDR..];
        assert_eq!(&reply[6..12], [0x52, 0x54, 0, 0x12, 0x35, 2], "from the gateway");
        assert_eq!(reply[42], 2, "BOOTREPLY");
    }
}
