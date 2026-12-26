//! The machine's device tree.

use crate::soc::*;
use crate::fdt::Fdt;

pub struct DtbConfig<'a> {
    pub ram_size: u64,
    pub cmdline: &'a str,
    pub initrd: Option<(u64, u64)>,
    pub virtio_9p: bool,
    pub virtio_net: bool,
    pub virtio_vsock: bool,
    /// Randomness for the guest's pool, or empty.
    pub rng_seed: &'a [u8],
    pub cores: usize,
}

pub fn build(c: &DtbConfig) -> Vec<u8> {
    const GIC: u32 = 1;
    const CLK: u32 = 2;
    const LEVEL: u32 = 4;
    let pair = |v: u64| [(v >> 32) as u32, v as u32];
    let reg = |base: u64, size: u64| [pair(base), pair(size)].concat();
    let mut f = Fdt::default();
    f.begin("");
    f.cells("#address-cells", &[2]);
    f.cells("#size-cells", &[2]);
    f.str("compatible", "linux,dummy-virt");
    f.str("model", "subimago,virt-arm64");
    f.cells("interrupt-parent", &[GIC]);

    f.begin("chosen");
    f.str("bootargs", c.cmdline);
    f.str("stdout-path", "/serial@9000000");
    if !c.rng_seed.is_empty() {
        f.prop("rng-seed", c.rng_seed);
    }
    if let Some((s, e)) = c.initrd {
        f.cells("linux,initrd-start", &pair(s));
        f.cells("linux,initrd-end", &pair(e));
    }
    f.end();

    f.begin("cpus");
    f.cells("#address-cells", &[1]);
    f.cells("#size-cells", &[0]);
    for h in 0..c.cores as u32 {
        f.begin(&format!("cpu@{h}"));
        f.str("device_type", "cpu");
        f.str("compatible", "arm,armv8");
        f.cells("reg", &[h]);
        f.str("enable-method", "psci");
        f.end();
    }
    f.end();

    f.begin("psci");
    f.strs("compatible", &["arm,psci-1.0", "arm,psci-0.2"]);
    f.str("method", "hvc");
    f.end();

    f.begin("memory@40000000");
    f.str("device_type", "memory");
    f.cells("reg", &reg(RAM_BASE, c.ram_size));
    f.end();

    f.begin("timer");
    f.str("compatible", "arm,armv8-timer");
    // secure, non-secure, virtual, hypervisor
    f.cells("interrupts", &[1, 13, LEVEL, 1, 14, LEVEL, 1, 11, LEVEL, 1, 10, LEVEL]);
    f.empty("always-on");
    f.end();

    f.begin("intc@8000000");
    f.str("compatible", "arm,gic-v3");
    f.cells("#interrupt-cells", &[3]);
    f.empty("interrupt-controller");
    f.cells("reg", &[reg(GICD_BASE, GICD_SIZE), reg(GICR_BASE, GICR_STRIDE * c.cores as u64)].concat());
    f.cells("phandle", &[GIC]);
    f.end();

    f.begin("uartclk");
    f.str("compatible", "fixed-clock");
    f.cells("#clock-cells", &[0]);
    f.cells("clock-frequency", &[3_686_400]);
    f.cells("phandle", &[CLK]);
    f.end();

    f.begin("serial@9000000");
    f.str("compatible", "ns16550a");
    f.cells("reg", &reg(UART_BASE, UART_SIZE));
    f.cells("clock-frequency", &[3_686_400]);
    f.cells("interrupts", &[0, UART_IRQ as u32 - 32, LEVEL]);
    f.end();

    for (present, name, base, irq) in [
        (c.virtio_9p, "virtio_mmio@a000000", VIRTIO_BASE, VIRTIO_IRQ),
        (c.virtio_net, "virtio_mmio@a001000", NET_BASE, NET_IRQ),
        (c.virtio_vsock, "virtio_mmio@a002000", VSOCK_BASE, VSOCK_IRQ),
    ] {
        if present {
            f.begin(name);
            f.str("compatible", "virtio,mmio");
            f.cells("reg", &reg(base, VIRTIO_SIZE));
            f.cells("interrupts", &[0, irq as u32 - 32, LEVEL]);
            f.empty("dma-coherent");
            f.end();
        }
    }
    f.end();
    f.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Token values of the format.
    const BEGIN_NODE: u32 = 1;
    const END_NODE: u32 = 2;
    const PROP: u32 = 3;
    const END: u32 = 9;

    fn be(b: &[u8], o: usize) -> u32 {
        u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
    }

    /// Walk the structure block and return (path, prop name, value) triples.
    fn props(d: &[u8]) -> Vec<(String, String, Vec<u8>)> {
        let (so, sto) = (be(d, 8) as usize, be(d, 12) as usize);
        let mut i = so;
        let mut path: Vec<String> = Vec::new();
        let mut out = Vec::new();
        loop {
            let tok = be(d, i);
            i += 4;
            match tok {
                BEGIN_NODE => {
                    let end = d[i..].iter().position(|&c| c == 0).unwrap();
                    path.push(String::from_utf8_lossy(&d[i..i + end]).into());
                    i = (i + end + 1 + 3) & !3;
                }
                END_NODE => {
                    path.pop();
                }
                PROP => {
                    let (len, noff) = (be(d, i) as usize, be(d, i + 4) as usize);
                    let nstart = sto + noff;
                    let nend = d[nstart..].iter().position(|&c| c == 0).unwrap();
                    out.push((path.join("/"), String::from_utf8_lossy(&d[nstart..nstart + nend]).into(), d[i + 8..i + 8 + len].to_vec()));
                    i = (i + 8 + len + 3) & !3;
                }
                END => return out,
                t => panic!("bad token {t}"),
            }
        }
    }

    fn find<'a>(p: &'a [(String, String, Vec<u8>)], path: &str, name: &str) -> &'a [u8] {
        &p.iter().find(|(pa, n, _)| pa == path && n == name).unwrap_or_else(|| panic!("{path}:{name} missing")).2
    }

    #[test]
    fn device_tree_roundtrips() {
        let dtb = build(&DtbConfig { ram_size: 256 << 20, cmdline: "console=ttyS0", initrd: Some((0x4800_0000, 0x4810_0000)), virtio_9p: true, virtio_net: true, virtio_vsock: true, rng_seed: &[7; 32], cores: 2 });
        assert_eq!(be(&dtb, 0), 0xd00d_feed);
        assert_eq!(be(&dtb, 4) as usize, dtb.len(), "totalsize matches");
        let p = props(&dtb);
        let cells = |v: &[u32]| v.iter().flat_map(|c| c.to_be_bytes()).collect::<Vec<_>>();
        assert_eq!(find(&p, "/chosen", "bootargs"), b"console=ttyS0\0");
        assert_eq!(find(&p, "/chosen", "rng-seed"), [7; 32]);
        assert_eq!(find(&p, "/chosen", "linux,initrd-end"), cells(&[0, 0x4810_0000]));
        assert_eq!(find(&p, "/memory@40000000", "reg"), cells(&[0, 0x4000_0000, 0, 256 << 20]));
        assert_eq!(find(&p, "/cpus/cpu@1", "reg"), cells(&[1]));
        assert_eq!(find(&p, "/intc@8000000", "reg"), cells(&[0, 0x0800_0000, 0, 0x1_0000, 0, 0x080a_0000, 0, 0x4_0000]));
        assert_eq!(find(&p, "/serial@9000000", "interrupts"), cells(&[0, 1, 4]));
        assert_eq!(find(&p, "/virtio_mmio@a000000", "interrupts"), cells(&[0, 16, 4]));
        assert_eq!(find(&p, "/virtio_mmio@a001000", "interrupts"), cells(&[0, 17, 4]));
        assert_eq!(find(&p, "/virtio_mmio@a002000", "interrupts"), cells(&[0, 18, 4]));
    }
}
