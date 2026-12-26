//! Boot a kernel for N instructions and say where it is: `trace Image N`.
use subimago_machine::*;
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let mut m = Machine::new(MachineConfig { ram_mib: 256, ..Default::default() });
    m.boot_linux(&std::fs::read(&a[1]).unwrap(), None, "console=ttyS0 earlycon=uart8250,mmio,0x9000000").unwrap();
    let step: u64 = a[2].parse().unwrap();
    for _ in 0..a[3].parse().unwrap() {
        let s = m.run(step);
        println!("exc {:x?}", m.cpu.h.last_exception());
        println!("{:?} pc {:#x} el {} lr {:#x} sp {:#x} retired {} {:?}", s, m.cpu.h.pc, m.cpu.h.el(), m.cpu.h.x[30], m.cpu.h.x[31], m.retired(), m.stats().0);
        println!("{}", String::from_utf8_lossy(&m.take_output()));
    }
    let [esr, elr, _] = m.cpu.h.last_exception();
    let o = (elr & 0x3fff_ffff) as usize;
    if esr >> 26 == 0 {
        println!("undefined instruction {:#x}", u32::from_le_bytes(m.cpu.bus.ram[o..o + 4].try_into().unwrap()));
    }
}
