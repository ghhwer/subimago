//! C-ABI surface of the machine for JavaScript (see web/machine.js).
//!
//! Single instance per module, single-threaded. Buffers cross the boundary by
//! allocating in wasm memory (`sm_alloc`), writing from JS, then passing the
//! pointer back. Nothing here needs imports from the host.

use std::cell::RefCell;
use subimago_machine::{Machine, MachineConfig, Stop, RAM_BASE};

#[derive(Default)]
struct State {
    machine: Option<Machine>,
    out: Vec<u8>,
    err: String,
    exit_code: i32,
    sleep_ticks: u64,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 { &[] } else { std::slice::from_raw_parts(ptr, len) }
}

fn fail(st: &mut State, msg: impl Into<String>) -> i32 {
    st.err = msg.into();
    -1
}

/// Allocate `len` bytes in wasm memory for JS to fill.
#[no_mangle]
pub extern "C" fn sm_alloc(len: usize) -> *mut u8 {
    Box::into_raw(vec![0u8; len].into_boxed_slice()) as *mut u8
}

/// # Safety
/// `ptr`/`len` must come from a matching `sm_alloc`.
#[no_mangle]
pub unsafe extern "C" fn sm_free(ptr: *mut u8, len: usize) {
    drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)));
}

/// Create (or replace) the machine. `sbi` != 0: act as firmware for an S-mode
/// guest (Linux). `sbi` == 0: bare M-mode. `fast_forward` != 0: skip idle time
/// instantly instead of reporting it via `sm_run` = 4.
#[no_mangle]
pub extern "C" fn sm_create(ram_mib: u32, sbi: u32, fast_forward: u32) -> i32 {
    with(|st| {
        st.machine = Some(Machine::new(MachineConfig {
            ram_mib: ram_mib as usize,
            sbi: sbi != 0,
            fast_forward: fast_forward != 0,
            ..Default::default()
        }));
        st.out.clear();
        st.err.clear();
        0
    })
}

/// Boot a Linux `Image` (+ optional initramfs when `initrd_len` > 0).
///
/// # Safety
/// All pointers must be valid for their lengths.
#[no_mangle]
pub unsafe extern "C" fn sm_boot_linux(k: *const u8, klen: usize, i: *const u8, ilen: usize, c: *const u8, clen: usize) -> i32 {
    let (kernel, initrd, cmd) = (bytes(k, klen), bytes(i, ilen), String::from_utf8_lossy(bytes(c, clen)).into_owned());
    with(|st| {
        let Some(m) = st.machine.as_mut() else { return fail(st, "sm_create first") };
        match m.boot_linux(kernel, (!initrd.is_empty()).then_some(initrd), &cmd) {
            Ok(()) => 0,
            Err(e) => fail(st, e),
        }
    })
}

/// Load a flat binary at 0x80000000 and start there. `supervisor` != 0 enters
/// S-mode (needs a machine created with `sbi`).
///
/// # Safety
/// `ptr` must be valid for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn sm_load_flat(ptr: *const u8, len: usize, supervisor: u32) -> i32 {
    let data = bytes(ptr, len);
    with(|st| {
        let Some(m) = st.machine.as_mut() else { return fail(st, "sm_create first") };
        m.load(RAM_BASE, data);
        m.set_entry(RAM_BASE);
        if supervisor != 0 {
            m.enter_supervisor(RAM_BASE);
        }
        0
    })
}

/// Run up to `budget` instructions. Returns 0 budget exhausted, 1 idle
/// (waiting for input), 2 exited (see `sm_exit_code`), 3 reboot, 4 sleeping until
/// a timer (`sm_sleep_ticks` ticks of 10 MHz; report elapsed time with `sm_skip_time`),
/// -1 error.
#[no_mangle]
pub extern "C" fn sm_run(budget: u32) -> i32 {
    with(|st| {
        let Some(m) = st.machine.as_mut() else { return fail(st, "sm_create first") };
        let stop = m.run(budget as u64);
        st.out.extend(m.take_output());
        match stop {
            Stop::Budget => 0,
            Stop::Idle => 1,
            Stop::Exit(c) => {
                st.exit_code = c;
                2
            }
            Stop::Reboot => 3,
            Stop::Sleep(t) => {
                st.sleep_ticks = t;
                4
            }
        }
    })
}

/// # Safety
/// `ptr` must be valid for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn sm_push_input(ptr: *const u8, len: usize) {
    let data = bytes(ptr, len);
    with(|st| {
        if let Some(m) = st.machine.as_mut() {
            m.push_input(data);
        }
    })
}

/// Length of pending console output; read it at `sm_output_ptr`, then `sm_output_clear`.
#[no_mangle]
pub extern "C" fn sm_output_len() -> usize {
    with(|st| st.out.len())
}

#[no_mangle]
pub extern "C" fn sm_output_ptr() -> *const u8 {
    with(|st| st.out.as_ptr())
}

#[no_mangle]
pub extern "C" fn sm_output_clear() {
    with(|st| st.out.clear())
}

#[no_mangle]
pub extern "C" fn sm_exit_code() -> i32 {
    with(|st| st.exit_code)
}

/// Ticks (10 MHz) the guest wants to sleep, after `sm_run` returned 4.
#[no_mangle]
pub extern "C" fn sm_sleep_ticks() -> u64 {
    with(|st| st.sleep_ticks)
}

/// Advance guest time by `ticks` after the host waited.
#[no_mangle]
pub extern "C" fn sm_skip_time(ticks: u64) {
    with(|st| {
        if let Some(m) = st.machine.as_mut() {
            m.skip_time(ticks);
        }
    })
}

/// Retired instruction count (for MIPS readouts).
#[no_mangle]
pub extern "C" fn sm_instret() -> u64 {
    with(|st| st.machine.as_ref().map_or(0, |m| m.cpu.csr.instret))
}

#[no_mangle]
pub extern "C" fn sm_error_len() -> usize {
    with(|st| st.err.len())
}

#[no_mangle]
pub extern "C" fn sm_error_ptr() -> *const u8 {
    with(|st| st.err.as_ptr())
}
