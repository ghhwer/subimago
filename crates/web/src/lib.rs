//! C-ABI surface of the machine for JavaScript (see web/machine.js).
//!
//! Single instance per module, single-threaded. Buffers cross the boundary by
//! allocating in wasm memory (`sm_alloc`), writing from JS, then passing the
//! pointer back. Nothing here needs imports from the host.

use std::cell::RefCell;
use std::rc::Rc;
use subimago_machine::vfs::{Digest, Limits, MemStore, Quota, Store, Vfs};
use subimago_machine::{Cpu, Machine, MachineConfig, Soc, Stop, RAM_BASE};

#[derive(Default)]
struct State {
    machine: Option<Machine>,
    out: Vec<u8>,
    err: String,
    exit_code: i32,
    sleep_ticks: u64,
    /// Layer blobs (manifests and chunks) the guest filesystem is built from.
    store: Rc<MemStore>,
    /// Scratch for values handed back to JS: a digest, a blob, a digest list.
    ret: Vec<u8>,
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
/// 5 the guest filesystem needs chunks (`sm_fs_wanted`, then `sm_store_put`, then `sm_fs_resume`),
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
            Stop::Fetch => 5,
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

// ---- JIT (see crates/core/src/jit.rs) ----
//
// JS grows the exported function table by `sm_jit_slots()`, passes the first new index to
// `sm_jit_enable`, then after every `sm_run` slice installs whatever `sm_jit_outbox_*`
// holds (records of `idx: u32, len: u32, wasm`) at slot `base + idx` and calls `sm_jit_ack`.
// The module it compiles imports `env.memory`, `env.ld` and `env.st` (the two helpers below).

#[no_mangle]
pub extern "C" fn sm_jit_slots() -> u32 {
    Cpu::<Soc>::jit_slots() as u32
}

#[no_mangle]
pub extern "C" fn sm_jit_enable(base: u32) -> i32 {
    with(|st| match st.machine.as_mut() {
        Some(m) => {
            m.cpu.jit_enable(base as usize);
            0
        }
        None => fail(st, "no machine"),
    })
}

#[no_mangle]
pub extern "C" fn sm_jit_outbox_ptr() -> *const u8 {
    with(|st| st.machine.as_ref().map_or(std::ptr::null(), |m| m.cpu.jit_outbox().as_ptr()))
}

#[no_mangle]
pub extern "C" fn sm_jit_outbox_len() -> usize {
    with(|st| st.machine.as_ref().map_or(0, |m| m.cpu.jit_outbox().len()))
}

#[no_mangle]
pub extern "C" fn sm_jit_ack() {
    with(|st| {
        if let Some(m) = st.machine.as_mut() {
            m.cpu.jit_ack();
        }
    })
}

/// Called by compiled code, which runs inside `sm_run`: must not touch `STATE`.
///
/// # Safety
/// `cpu` is the hart pointer the emulator itself passed to the compiled function.
#[no_mangle]
pub unsafe extern "C" fn sm_jit_ld(cpu: *mut Cpu<Soc>, addr: u64, size: u32) -> u64 {
    (*cpu).jit_load(addr, size)
}

/// # Safety
/// As for `sm_jit_ld`.
#[no_mangle]
pub unsafe extern "C" fn sm_jit_st(cpu: *mut Cpu<Soc>, addr: u64, val: u64, size: u32) {
    (*cpu).jit_store(addr, val, size)
}

/// Hits before a block is compiled (tuning).
#[no_mangle]
pub extern "C" fn sm_jit_threshold(n: u32) {
    with(|st| {
        if let Some(m) = st.machine.as_mut() {
            m.cpu.jit_set_threshold(n.min(65535) as u16);
        }
    })
}

/// Where guest RAM lives in wasm memory, and how big it is (differential tests).
#[no_mangle]
pub extern "C" fn sm_ram_ptr() -> *const u8 {
    with(|st| st.machine.as_ref().map_or(std::ptr::null(), |m| m.cpu.bus.ram.as_ptr()))
}

#[no_mangle]
pub extern "C" fn sm_ram_len() -> usize {
    with(|st| st.machine.as_ref().map_or(0, |m| m.cpu.bus.ram.len()))
}

/// Program counter (debugging and differential tests).
#[no_mangle]
pub extern "C" fn sm_pc() -> u64 {
    with(|st| st.machine.as_ref().map_or(0, |m| m.cpu.pc))
}

/// Integer register `i` (0..31); out of range reads as 0.
#[no_mangle]
pub extern "C" fn sm_reg(i: u32) -> u64 {
    with(|st| st.machine.as_ref().map_or(0, |m| m.cpu.regs.get(i as usize).copied().unwrap_or(0)))
}

#[no_mangle]
pub extern "C" fn sm_error_len() -> usize {
    with(|st| st.err.len())
}

#[no_mangle]
pub extern "C" fn sm_error_ptr() -> *const u8 {
    with(|st| st.err.as_ptr())
}

// ---- guest filesystem (layered, over virtio-9p) ----
//
// JS puts blobs (layer manifests and chunks) into the module's store, attaches a
// stack by digest, and after the guest has run can commit its changes as a new
// layer and read the new blobs back out. Digests are always 32 raw bytes.

unsafe fn digests(ptr: *const u8, n: usize) -> Vec<Digest> {
    let b = bytes(ptr, n * 32);
    b.chunks(32).map(|c| c.try_into().unwrap()).collect()
}

/// Add a blob to the store. Its digest (computed here, never trusted from JS) is
/// readable at `sm_ret_ptr`/`sm_ret_len` afterwards.
///
/// # Safety
/// `ptr` must be valid for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn sm_store_put(ptr: *const u8, len: usize) -> i32 {
    let data = bytes(ptr, len);
    with(|st| {
        st.ret = st.store.put(data).to_vec();
        0
    })
}

/// Fetch a blob by digest into the return buffer. Returns its length, or -1 if absent.
///
/// # Safety
/// `digest` must point at 32 bytes.
#[no_mangle]
pub unsafe extern "C" fn sm_store_get(digest: *const u8) -> i64 {
    let d = unsafe { digests(digest, 1)[0] };
    with(|st| match st.store.get(&d) {
        Some(b) => {
            st.ret = b;
            st.ret.len() as i64
        }
        None => -1,
    })
}

/// Put every digest in the store into the return buffer (32 bytes each).
#[no_mangle]
pub extern "C" fn sm_store_list() -> usize {
    with(|st| {
        st.ret = st.store.digests().concat();
        st.ret.len() / 32
    })
}

/// Mount `base` plus `n` layers (bottom to top) from the store and attach them to
/// the machine as the 9p share tagged `root`. Call after `sm_create`, before booting.
///
/// # Safety
/// `base` must point at 32 bytes and `layers` at `32 * n`.
#[no_mangle]
pub unsafe extern "C" fn sm_attach_fs(base: *const u8, layers: *const u8, n: usize) -> i32 {
    let (base, layers) = (digests(base, 1)[0], digests(layers, n));
    with(|st| {
        let Some(m) = st.machine.as_mut() else { return fail(st, "sm_create first") };
        match Vfs::mount(st.store.clone(), &base, &layers, Quota::default(), Limits::default()) {
            Ok(fs) => {
                m.attach_fs("root", fs);
                0
            }
            Err(e) => fail(st, e),
        }
    })
}

/// The guest is blocked on these chunks (digests, 32 bytes each, in the return buffer): fetch them
/// from the layer store, `sm_store_put` each, then `sm_fs_resume`. Returns the count.
#[no_mangle]
pub extern "C" fn sm_fs_wanted() -> usize {
    with(|st| {
        st.ret = st.machine.as_mut().map(|m| m.fs_wanted()).unwrap_or_default().concat();
        st.ret.len() / 32
    })
}

/// Give up on a chunk (fetch failed or the store returned the wrong bytes): reads needing it fail with EIO.
///
/// # Safety
/// `digest` must point at 32 bytes.
#[no_mangle]
pub unsafe extern "C" fn sm_fs_fail(digest: *const u8) {
    let d = digests(digest, 1)[0];
    with(|st| {
        if let Some(fs) = st.machine.as_mut().and_then(|m| m.fs_mut()) {
            fs.fail_chunk(d);
        }
    })
}

/// Retry the blocked guest request.
#[no_mangle]
pub extern "C" fn sm_fs_resume() {
    with(|st| {
        if let Some(m) = st.machine.as_mut() {
            m.fs_resume();
        }
    })
}

/// Make the store lazy: missing chunks park the guest and are requested via `sm_fs_wanted`
/// instead of failing. Manifests must still be present at `sm_attach_fs`.
#[no_mangle]
pub extern "C" fn sm_store_lazy(on: u32) {
    with(|st| st.store.set_lazy(on != 0))
}

/// Validate a stack from the blobs already in the store (see `subimago_vfs::check`): the report
/// (tab-separated lines, see `StackReport::to_text`) is in the return buffer. Works without a machine.
///
/// # Safety
/// `base` must point at 32 bytes and `layers` at `32 * n`.
#[no_mangle]
pub unsafe extern "C" fn sm_check_stack(base: *const u8, layers: *const u8, n: usize) -> i32 {
    let (base, layers) = (digests(base, 1)[0], digests(layers, n));
    with(|st| {
        st.ret = subimago_machine::vfs::check::check_stack(&*st.store, &base, &layers, &Limits::default()).to_text().into_bytes();
        0
    })
}

/// What a commit would contain right now, without committing: lines `A|M|D <TAB> size <TAB> path`.
#[no_mangle]
pub extern "C" fn sm_fs_changes() -> i32 {
    with(|st| {
        let Some(fs) = st.machine.as_mut().and_then(|m| m.fs_mut()) else { return fail(st, "no filesystem attached") };
        let mut out = String::new();
        for (t, p, size) in fs.changes() {
            out += &format!("{t}\t{size}\t{}\n", String::from_utf8_lossy(&p).replace(['\n', '\t'], "?"));
        }
        st.ret = out.into_bytes();
        0
    })
}

/// Commit the guest's changes as a new layer. 1: done, digest in the return buffer;
/// 0: nothing changed; -1: error.
#[no_mangle]
pub extern "C" fn sm_commit() -> i32 {
    with(|st| {
        let Some(fs) = st.machine.as_mut().and_then(|m| m.fs_mut()) else { return fail(st, "no filesystem attached") };
        match fs.commit() {
            Ok(Some(d)) => {
                st.ret = d.to_vec();
                1
            }
            Ok(None) => 0,
            Err(e) => fail(st, format!("commit failed (errno {e})")),
        }
    })
}

#[no_mangle]
pub extern "C" fn sm_ret_ptr() -> *const u8 {
    with(|st| st.ret.as_ptr())
}

#[no_mangle]
pub extern "C" fn sm_ret_len() -> usize {
    with(|st| st.ret.len())
}
