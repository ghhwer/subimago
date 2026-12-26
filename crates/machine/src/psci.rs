//! PSCI, the firmware interface: starting and stopping cores, power off, reset.

use crate::Stop;

/// What the calls need from the machine; the same for cores on one thread and on their own.
pub(crate) trait PsciEnv {
    fn cores(&self) -> usize;
    fn core_on(&self, core: usize) -> bool;
    fn start(&mut self, core: usize, pc: u64, x0: u64);
    fn stop_self(&mut self);
    fn shutdown(&mut self, stop: Stop);
}

const NOT_SUPPORTED: i64 = -1;
const INVALID: i64 = -2;
const ALREADY_ON: i64 = -4;

/// Returns what goes to x0.
pub(crate) fn call<E: PsciEnv>(env: &mut E, x: [u64; 4]) -> u64 {
    let core = |env: &E, mpidr: u64| (mpidr & 0xff_00ff_ffff < env.cores() as u64).then_some((mpidr & 0xff) as usize);
    (match x[0] as u32 {
        0x8400_0000 => 0x1_0001, // PSCI 1.1
        0x8000_0000 => 0x1_0001, // SMCCC 1.1
        0x8400_0002 => {
            env.stop_self();
            0
        }
        0x8400_0003 | 0xc400_0003 => match core(env, x[1]) {
            None => INVALID,
            Some(c) if env.core_on(c) => ALREADY_ON,
            Some(c) => {
                env.start(c, x[2], x[3]);
                0
            }
        },
        0x8400_0004 | 0xc400_0004 => match core(env, x[1]) {
            None => INVALID,
            Some(c) => !env.core_on(c) as i64,
        },
        0x8400_0006 => 2, // no trusted OS to migrate
        0x8400_0008 => {
            env.shutdown(Stop::Exit(0));
            0
        }
        0x8400_0009 => {
            env.shutdown(Stop::Reboot);
            0
        }
        0x8400_000a => match x[1] as u32 {
            0x8400_0000 | 0x8000_0000 | 0x8400_0002 | 0x8400_0003 | 0xc400_0003 | 0x8400_0004 | 0xc400_0004 | 0x8400_0006 | 0x8400_0008..=0x8400_000a => 0,
            _ => NOT_SUPPORTED,
        },
        _ => NOT_SUPPORTED,
    }) as u64
}
