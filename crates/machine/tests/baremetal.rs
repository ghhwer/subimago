//! Runs the bare-metal programs in tests/baremetal on the whole machine.
//! Build them with `make baremetal`; without them these tests report and pass.

use std::{fs, path::PathBuf};
use subimago_machine::{Machine, MachineConfig, Stop, RAM_BASE};

fn program(name: &str) -> Option<Vec<u8>> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("../../image/cache/baremetal/{name}.bin"));
    let b = fs::read(&p).ok();
    if b.is_none() {
        eprintln!("baremetal: {} missing (run `make baremetal`); skipping", p.display());
    }
    b
}

fn machine(sbi: bool, bin: &[u8]) -> Machine {
    let mut m = Machine::new(MachineConfig { ram_mib: 16, sbi, ..Default::default() });
    m.load(RAM_BASE, bin);
    m.set_entry(RAM_BASE);
    m
}

fn run_to_exit(m: &mut Machine) -> (Stop, String) {
    let stop = m.run(50_000_000);
    (stop, String::from_utf8_lossy(&m.take_output()).into_owned())
}

#[test]
fn hello_over_uart() {
    let Some(bin) = program("hello") else { return };
    let mut m = machine(false, &bin);
    assert_eq!(run_to_exit(&mut m), (Stop::Exit(0), "hello from subimago\n".into()));
}

#[test]
fn machine_timer_interrupt_with_idle_fast_forward() {
    let Some(bin) = program("timer") else { return };
    let mut m = machine(false, &bin);
    let (stop, out) = run_to_exit(&mut m);
    assert_eq!((stop, out.as_str()), (Stop::Exit(0), "T"));
    assert!(m.now() >= 50_000, "guest time reached the deadline");
    // Had it been executed, that would be some 500k instructions. The program spins after it exits,
    // until the next device poll.
    assert!(m.cpu.csr.instret < 10_000, "idle time was skipped, not executed (instret={})", m.cpu.csr.instret);
}

#[test]
fn uart_receive_raises_external_interrupt_through_plic() {
    let Some(bin) = program("plic_uart") else { return };
    let mut m = machine(false, &bin);
    // Nothing to do until input arrives: the guest idles.
    assert_eq!(m.run(1_000_000), Stop::Idle);
    m.push_input(b"q");
    assert_eq!(run_to_exit(&mut m), (Stop::Exit(0), "Q".into()));
}

#[test]
fn supervisor_uses_native_sbi() {
    let Some(bin) = program("sbi") else { return };
    let mut m = machine(true, &bin);
    m.enter_supervisor(RAM_BASE);
    assert_eq!(run_to_exit(&mut m), (Stop::Exit(0), "SK".into()));
}

#[test]
fn four_harts_keep_atomics_exact() {
    let Some(bin) = program("smp") else { return };
    // Different turn lengths put the switches in different places, inside LR/SC loops and critical sections too.
    for (quantum, jit) in [(4096, false), (13, false), (3, false), (61, true)] {
        {
            let mut m = Machine::new(MachineConfig { ram_mib: 16, harts: 4, quantum, ..Default::default() });
            if jit {
                m.cpu.jit_enable(0);
            }
            m.load(RAM_BASE, &bin);
            m.enter_supervisor(RAM_BASE);
            let (stop, out) = run_to_exit(&mut m);
            assert_eq!((stop, out.as_str()), (Stop::Exit(0), "P"), "quantum {quantum}, jit {jit}");
            assert_eq!(m.harts_running(), 4);
        }
    }
}

/// The same program with a thread per hart: now the atomics are the host's.
#[cfg(not(target_family = "wasm"))]
#[test]
fn four_harts_on_threads_keep_atomics_exact() {
    let Some(bin) = program("smp") else { return };
    for jit in [false, true] {
        for _ in 0..5 {
            let mut m = Machine::new(MachineConfig { ram_mib: 16, harts: 4, threads: true, fast_forward: false, ..Default::default() });
            if jit {
                m.cpu.jit_enable(0);
            }
            m.load(RAM_BASE, &bin);
            m.enter_supervisor(RAM_BASE);
            let mut out = String::new();
            let began = std::time::Instant::now();
            let stop = loop {
                assert!(began.elapsed().as_secs() < 60, "the harts never finished (a lost update?)");
                match m.run(100_000_000) {
                    Stop::Budget | Stop::Sleep(_) => out += &String::from_utf8_lossy(&m.take_output()),
                    s => break s,
                }
            };
            out += &String::from_utf8_lossy(&m.take_output());
            assert_eq!((stop, out.as_str()), (Stop::Exit(0), "P"), "jit {jit}");
            let (s, (live, _, bytes)) = m.stats();
            assert!(s.decodes > 0 && live > 0 && bytes > 0, "the harts' totals are visible from outside: {s:?}");
        }
    }
}
