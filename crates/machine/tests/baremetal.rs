//! Runs the programs in tests/baremetal on the whole machine.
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

fn machine(cfg: MachineConfig, bin: &[u8]) -> Machine {
    let mut m = Machine::new(MachineConfig { ram_mib: 16, ..cfg });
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
    let mut m = machine(MachineConfig { firmware: false, ..Default::default() }, &bin);
    assert_eq!(run_to_exit(&mut m), (Stop::Exit(0), "hello from subimago\n".into()));
}

#[test]
fn timer_interrupt_with_idle_fast_forward_then_firmware_power_off() {
    let Some(bin) = program("timer") else { return };
    let mut m = machine(MachineConfig::default(), &bin);
    assert_eq!(run_to_exit(&mut m), (Stop::Exit(0), "SK".into()));
    assert!(m.now() >= 50_000, "guest time reached the deadline");
    // Had it been executed, that would be some 500k instructions.
    assert!(m.retired() < 10_000, "idle time was skipped, not executed ({} instructions)", m.retired());
}

#[test]
fn uart_receive_raises_an_interrupt_through_the_gic() {
    let Some(bin) = program("echo") else { return };
    let mut m = machine(MachineConfig { firmware: false, ..Default::default() }, &bin);
    // Nothing to do until input arrives: the guest idles.
    assert_eq!(m.run(1_000_000), Stop::Idle);
    m.push_input(b"q");
    assert_eq!(run_to_exit(&mut m), (Stop::Exit(0), "Q".into()));
}

#[test]
fn four_cores_keep_atomics_exact() {
    let Some(bin) = program("smp") else { return };
    // Different turn lengths put the switches in different places, inside exclusive loops and critical sections too.
    for quantum in [4096, 61, 13, 3] {
        let mut m = machine(MachineConfig { cores: 4, quantum, ..Default::default() }, &bin);
        assert_eq!(run_to_exit(&mut m), (Stop::Exit(0), "P".into()), "quantum {quantum}");
    }
}

/// The same program with a process per core: now the atomics are the host's.
#[cfg(target_os = "linux")]
#[test]
fn four_cores_in_processes_keep_atomics_exact() {
    let Some(bin) = program("smp") else { return };
    for _ in 0..5 {
        let mut m = machine(MachineConfig { cores: 4, processes: true, fast_forward: false, ..Default::default() }, &bin);
        let (mut out, began) = (String::new(), std::time::Instant::now());
        let stop = loop {
            assert!(began.elapsed().as_secs() < 60, "the cores never finished (a lost update?)");
            let stop = m.run(100_000_000);
            out += &String::from_utf8_lossy(&m.take_output());
            if !matches!(stop, Stop::Budget | Stop::Sleep(_) | Stop::Idle) {
                break stop;
            }
        };
        assert_eq!((stop, out.as_str()), (Stop::Exit(0), "P"));
    }
}
