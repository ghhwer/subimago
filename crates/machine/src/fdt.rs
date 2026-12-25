//! Minimal flattened-device-tree writer, plus the machine's device tree.

use crate::soc::*;
use std::collections::HashMap;

const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROP: u32 = 3;
const END: u32 = 9;

#[derive(Default)]
pub struct Fdt {
    structure: Vec<u8>,
    strings: Vec<u8>,
    str_off: HashMap<String, u32>,
}

impl Fdt {
    fn word(&mut self, w: u32) {
        self.structure.extend(w.to_be_bytes());
    }
    fn pad(&mut self) {
        while self.structure.len() % 4 != 0 {
            self.structure.push(0);
        }
    }
    pub fn begin(&mut self, name: &str) {
        self.word(BEGIN_NODE);
        self.structure.extend(name.as_bytes());
        self.structure.push(0);
        self.pad();
    }
    pub fn end(&mut self) {
        self.word(END_NODE);
    }
    pub fn prop(&mut self, name: &str, data: &[u8]) {
        let off = *self.str_off.entry(name.to_string()).or_insert_with(|| {
            let o = self.strings.len() as u32;
            self.strings.extend(name.as_bytes());
            self.strings.push(0);
            o
        });
        self.word(PROP);
        self.word(data.len() as u32);
        self.word(off);
        self.structure.extend(data);
        self.pad();
    }
    pub fn empty(&mut self, name: &str) {
        self.prop(name, &[]);
    }
    pub fn cells(&mut self, name: &str, cells: &[u32]) {
        let d: Vec<u8> = cells.iter().flat_map(|c| c.to_be_bytes()).collect();
        self.prop(name, &d);
    }
    pub fn str(&mut self, name: &str, s: &str) {
        self.strs(name, &[s]);
    }
    pub fn strs(&mut self, name: &str, ss: &[&str]) {
        let mut d = Vec::new();
        for s in ss {
            d.extend(s.as_bytes());
            d.push(0);
        }
        self.prop(name, &d);
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.word(END);
        let (off_rsv, off_struct) = (40u32, 56u32); // header, then one empty reserve entry
        let off_strings = off_struct + self.structure.len() as u32;
        let total = off_strings + self.strings.len() as u32;
        let mut out = Vec::new();
        for w in [0xd00d_feed, total, off_struct, off_strings, off_rsv, 17, 16, 0, self.strings.len() as u32, self.structure.len() as u32] {
            out.extend(w.to_be_bytes());
        }
        out.extend([0u8; 16]);
        out.extend(&self.structure);
        out.extend(&self.strings);
        out
    }
}

pub struct DtbConfig<'a> {
    pub ram_size: u64,
    pub cmdline: &'a str,
    pub initrd: Option<(u64, u64)>,
    pub timebase_hz: u32,
    /// Add the virtio-mmio node for the 9p filesystem device.
    pub virtio_9p: bool,
    /// Add the virtio-mmio node for the network card.
    pub virtio_net: bool,
    /// Randomness for the guest's pool, or empty.
    pub rng_seed: &'a [u8],
    /// How many harts to describe (at least 1).
    pub harts: usize,
}

fn hi(v: u64) -> u32 { (v >> 32) as u32 }
fn lo(v: u64) -> u32 { v as u32 }

pub fn build(c: &DtbConfig) -> Vec<u8> {
    const INTC: u32 = 0x10; // hart h's interrupt controller is INTC + h
    const PLIC: u32 = 2;
    let mut f = Fdt::default();
    f.begin("");
    f.cells("#address-cells", &[2]);
    f.cells("#size-cells", &[2]);
    f.str("compatible", "subimago,virt");
    f.str("model", "subimago,virt");

    f.begin("chosen");
    f.str("bootargs", c.cmdline);
    f.str("stdout-path", "/soc/serial@10000000");
    if !c.rng_seed.is_empty() {
        f.prop("rng-seed", c.rng_seed);
    }
    if let Some((s, e)) = c.initrd {
        f.cells("linux,initrd-start", &[hi(s), lo(s)]);
        f.cells("linux,initrd-end", &[hi(e), lo(e)]);
    }
    f.end();

    f.begin("cpus");
    f.cells("#address-cells", &[1]);
    f.cells("#size-cells", &[0]);
    f.cells("timebase-frequency", &[c.timebase_hz]);
    for h in 0..c.harts.max(1) as u32 {
        f.begin(&format!("cpu@{h}"));
        f.str("device_type", "cpu");
        f.cells("reg", &[h]);
        f.str("status", "okay");
        f.str("compatible", "riscv");
        f.str("riscv,isa", "rv64imafdc_zicsr_zifencei");
        f.str("riscv,isa-base", "rv64i");
        f.strs("riscv,isa-extensions", &["i", "m", "a", "f", "d", "c", "zicsr", "zifencei"]);
        f.str("mmu-type", "riscv,sv39");
        f.begin("interrupt-controller");
        f.cells("#interrupt-cells", &[1]);
        f.empty("interrupt-controller");
        f.str("compatible", "riscv,cpu-intc");
        f.cells("phandle", &[INTC + h]);
        f.end();
        f.end();
    }
    f.end();

    f.begin("memory@80000000");
    f.str("device_type", "memory");
    f.cells("reg", &[hi(RAM_BASE), lo(RAM_BASE), hi(c.ram_size), lo(c.ram_size)]);
    f.end();

    f.begin("soc");
    f.cells("#address-cells", &[2]);
    f.cells("#size-cells", &[2]);
    f.str("compatible", "simple-bus");
    f.empty("ranges");

    f.begin("plic@c000000");
    f.strs("compatible", &["sifive,plic-1.0.0", "riscv,plic0"]);
    f.cells("#interrupt-cells", &[1]);
    f.empty("interrupt-controller");
    f.cells("reg", &[0, PLIC_BASE as u32, 0, PLIC_SIZE as u32]);
    f.cells("riscv,ndev", &[31]);
    let ext: Vec<u32> = (0..c.harts.max(1) as u32).flat_map(|h| [INTC + h, 11, INTC + h, 9]).collect();
    f.cells("interrupts-extended", &ext);
    f.cells("phandle", &[PLIC]);
    f.end();

    f.begin("serial@10000000");
    f.str("compatible", "ns16550a");
    f.cells("reg", &[0, UART_BASE as u32, 0, UART_SIZE as u32]);
    f.cells("clock-frequency", &[3_686_400]);
    f.cells("interrupt-parent", &[PLIC]);
    f.cells("interrupts", &[UART_IRQ as u32]);
    f.end();

    for (present, name, base, irq) in [(c.virtio_9p, "virtio_mmio@10001000", VIRTIO_BASE, VIRTIO_IRQ), (c.virtio_net, "virtio_mmio@10002000", NET_BASE, NET_IRQ)] {
        if present {
            f.begin(name);
            f.str("compatible", "virtio,mmio");
            f.cells("reg", &[0, base as u32, 0, VIRTIO_SIZE as u32]);
            f.cells("interrupt-parent", &[PLIC]);
            f.cells("interrupts", &[irq as u32]);
            f.end();
        }
    }

    f.end(); // soc
    f.end(); // root
    f.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let dtb = build(&DtbConfig { ram_size: 256 << 20, cmdline: "console=ttyS0", initrd: Some((0x8800_0000, 0x8810_0000)), timebase_hz: 10_000_000, virtio_9p: true, virtio_net: true, rng_seed: &[7; 32], harts: 1 });
        assert_eq!(be(&dtb, 0), 0xd00d_feed);
        assert_eq!(be(&dtb, 4) as usize, dtb.len(), "totalsize matches");
        let p = props(&dtb);
        assert_eq!(find(&p, "/chosen", "bootargs"), b"console=ttyS0\0");
        assert_eq!(find(&p, "/chosen", "rng-seed"), [7; 32]);
        assert_eq!(find(&p, "/memory@80000000", "reg"), [0, 0, 0, 0, 0x80, 0, 0, 0, 0, 0, 0, 0, 0x10, 0, 0, 0]);
        assert_eq!(find(&p, "/cpus", "timebase-frequency"), 10_000_000u32.to_be_bytes());
        assert_eq!(find(&p, "/soc/serial@10000000", "interrupts"), 10u32.to_be_bytes());
        assert_eq!(find(&p, "/soc/virtio_mmio@10001000", "compatible"), b"virtio,mmio\0");
        assert_eq!(find(&p, "/soc/virtio_mmio@10001000", "interrupts"), 1u32.to_be_bytes());
        assert_eq!(find(&p, "/soc/virtio_mmio@10002000", "interrupts"), 2u32.to_be_bytes());
        assert_eq!(find(&p, "/chosen", "linux,initrd-end"), [0, 0, 0, 0, 0x88, 0x10, 0, 0]);
    }
}
