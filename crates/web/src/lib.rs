//! C-ABI surface of the machine for JavaScript (see sdk/emulator.js).
//!
//! Single instance per module, single-threaded. Buffers cross the boundary by
//! allocating in wasm memory (`sm_alloc`), writing from JS, then passing the
//! pointer back. Nothing here needs imports from the host.

#![cfg_attr(target_arch = "wasm64", feature(simd_wasm64))]

#[cfg(target_arch = "wasm64")]
mod grow;

use std::cell::RefCell;
use std::rc::Rc;
use subimago_machine::net::{NetConfig, Policy};
use subimago_machine::vfs::{Digest, Limits, MemStore, Params, Quota, Store, Vfs};
use subimago_machine::{Machine, MachineConfig, Stop, RAM_BASE};
use subimago_machine::{Cpu, Soc};
#[cfg(target_feature = "atomics")]
use subimago_machine::{CoreBus, CoreRunner};

/// The CPU type code compiled for the only core calls back into. A core on a Worker has `sm_mt_jit_*`.
type JitCpu = Cpu<Soc>;

#[derive(Default)]
struct State {
    machine: Option<Machine>,
    out: Vec<u8>,
    err: String,
    exit_code: i32,
    sleep_ticks: u64,
    /// Layer blobs (manifests and chunks) the guest filesystem is built from.
    store: Rc<MemStore>,
    /// Values for the templates of the next `sm_attach_fs`, which takes them.
    params: Params,
    /// What the next `sm_attach_fs` lets the guest write.
    quota: Quota,
    /// Scratch for values handed back to JS: a digest, a blob, a digest list.
    ret: Vec<u8>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

// Every integer crossing the boundary is 64-bit, whatever the build's pointer width, so the
// wasm32 and wasm64 modules look identical to JS (which sees BigInts; sdk/emulator.js adapts).

fn ptr(p: u64) -> *const u8 {
    p as usize as *const u8
}

unsafe fn bytes<'a>(p: u64, len: u64) -> &'a [u8] {
    if len == 0 { &[] } else { std::slice::from_raw_parts(ptr(p), len as usize) }
}

fn fail(st: &mut State, msg: impl Into<String>) -> i64 {
    st.err = msg.into();
    -1
}

/// Pointer width of this build in bits (32 or 64).
#[no_mangle]
pub extern "C" fn sm_ptr_bits() -> u64 {
    usize::BITS as u64
}

/// Allocate `len` bytes in wasm memory for JS to fill.
#[no_mangle]
pub extern "C" fn sm_alloc(len: u64) -> u64 {
    Box::into_raw(vec![0u8; len as usize].into_boxed_slice()) as *mut u8 as usize as u64
}

/// # Safety
/// `ptr`/`len` must come from a matching `sm_alloc`.
#[no_mangle]
pub unsafe extern "C" fn sm_free(ptr: u64, len: u64) {
    drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr as usize as *mut u8, len as usize)));
}

/// Create (or replace) the machine. `firmware` != 0: answer PSCI calls, as Linux needs. `fast_forward` != 0:
/// count time in instructions and skip idle time instantly; 0: time is the clock the module imports, and idle time is
/// reported via `sm_run` = 4.
#[no_mangle]
pub extern "C" fn sm_create(ram_mib: u64, firmware: u64, fast_forward: u64) -> i64 {
    sm_create_smp(ram_mib, firmware, fast_forward, 1)
}

/// Like `sm_create`, with `cores` cores (1 to 16). Several need a build with shared memory and a Worker each
/// (`sm_mt_*`); the other builds refuse.
#[no_mangle]
pub extern "C" fn sm_create_smp(ram_mib: u64, firmware: u64, fast_forward: u64, cores: u64) -> i64 {
    with(|st| {
        if ram_mib.checked_mul(1 << 20).and_then(|b| usize::try_from(b).ok()).is_none() {
            return fail(st, format!("{ram_mib} MiB of guest RAM does not fit this {}-bit build; use the 64-bit module", usize::BITS));
        }
        if cores > 1 && !cfg!(target_feature = "atomics") {
            return fail(st, format!("{cores} cores need a module with shared memory"));
        }
        st.machine = Some(Machine::new(MachineConfig {
            ram_mib: ram_mib as usize,
            firmware: firmware != 0,
            fast_forward: fast_forward != 0,
            cores: cores.clamp(1, 16) as usize,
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
pub unsafe extern "C" fn sm_boot_linux(k: u64, klen: u64, i: u64, ilen: u64, c: u64, clen: u64) -> i64 {
    let (kernel, initrd, cmd) = (bytes(k, klen), bytes(i, ilen), String::from_utf8_lossy(bytes(c, clen)).into_owned());
    with(|st| {
        let Some(m) = st.machine.as_mut() else { return fail(st, "sm_create first") };
        match m.boot_linux(kernel, (!initrd.is_empty()).then_some(initrd), &cmd) {
            Ok(()) => 0,
            Err(e) => fail(st, e),
        }
    })
}

/// Load a flat binary at the start of RAM (0x40000000) and start there, in EL1.
///
/// # Safety
/// `ptr` must be valid for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn sm_load_flat(ptr: u64, len: u64) -> i64 {
    let data = bytes(ptr, len);
    with(|st| {
        let Some(m) = st.machine.as_mut() else { return fail(st, "sm_create first") };
        m.load(RAM_BASE, data);
        m.set_entry(RAM_BASE);
        0
    })
}

/// Run up to `budget` instructions. Returns 0 budget exhausted, 1 idle
/// (waiting for input), 2 exited (see `sm_exit_code`), 3 reboot, 4 sleeping until
/// a timer (`sm_sleep_ticks` ticks of 10 MHz; with `fast_forward`, report elapsed time with `sm_skip_time`),
/// 5 the guest filesystem needs chunks (`sm_fs_wanted`, then `sm_store_put`, then `sm_fs_resume`),
/// -1 error.
#[no_mangle]
pub extern "C" fn sm_run(budget: u64) -> i64 {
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
pub unsafe extern "C" fn sm_push_input(ptr: u64, len: u64) {
    let data = bytes(ptr, len);
    with(|st| {
        if let Some(m) = st.machine.as_mut() {
            m.push_input(data);
        }
    })
}

/// Length of pending console output; read it at `sm_output_ptr`, then `sm_output_clear`.
#[no_mangle]
pub extern "C" fn sm_output_len() -> u64 {
    with(|st| st.out.len() as u64)
}

#[no_mangle]
pub extern "C" fn sm_output_ptr() -> u64 {
    with(|st| st.out.as_ptr() as usize as u64)
}

#[no_mangle]
pub extern "C" fn sm_output_clear() {
    with(|st| st.out.clear())
}

#[no_mangle]
pub extern "C" fn sm_exit_code() -> i64 {
    with(|st| st.exit_code as i64)
}

/// Ticks (10 MHz) the guest wants to sleep, after `sm_run` returned 4.
#[no_mangle]
pub extern "C" fn sm_sleep_ticks() -> u64 {
    with(|st| st.sleep_ticks)
}

/// Advance guest time by `ticks` after the host waited, if time is counted (`fast_forward`).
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
    with(|st| st.machine.as_ref().map_or(0, |m| m.retired()))
}

/// Guest time in `time` ticks (10 MHz).
#[no_mangle]
pub extern "C" fn sm_now() -> u64 {
    with(|st| st.machine.as_ref().map_or(0, |m| m.now()))
}

/// Seed the guest's random pool with host randomness (see `Machine::seed_rng`). Call before booting.
///
/// # Safety
/// `ptr` must be valid for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn sm_seed_rng(ptr: u64, len: u64) {
    let data = bytes(ptr, len);
    with(|st| {
        if let Some(m) = st.machine.as_mut() {
            m.seed_rng(data);
        }
    })
}

// ---- network (see crates/net) ----
//
// The module has no sockets: after `sm_run`, JS takes the relay-protocol frames in
// `sm_net_take`, carries them out, and hands the results to `sm_net_deliver`.

/// Give the guest a network card. Call after `sm_create`, before booting. `allow_private`
/// != 0 lets it ask for loopback and LAN addresses (the relay decides for itself too).
#[no_mangle]
pub extern "C" fn sm_net_attach(allow_private: u64, seed: u64) -> i64 {
    with(|st| {
        let Some(m) = st.machine.as_mut() else { return fail(st, "sm_create first") };
        let policy = Policy { allow_private: allow_private != 0, allowed_ports: None };
        m.attach_net(NetConfig { policy, seed, ..Default::default() });
        0
    })
}

/// Move the pending network requests into the return buffer. Returns their length.
#[no_mangle]
pub extern "C" fn sm_net_take() -> u64 {
    with(|st| {
        st.ret = st.machine.as_mut().map(|m| m.net_commands()).unwrap_or_default();
        st.ret.len() as u64
    })
}

/// # Safety
/// `ptr` must be valid for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn sm_net_deliver(ptr: u64, len: u64) -> i64 {
    let data = bytes(ptr, len);
    with(|st| {
        let Some(m) = st.machine.as_mut() else { return fail(st, "sm_create first") };
        match m.net_deliver(data) {
            Ok(()) => 0,
            Err(e) => fail(st, e),
        }
    })
}

// ---- streams to the guest's agent (see crates/machine/src/virtio_vsock.rs and crates/agent) ----

/// Let the host open streams to the guest. Call after `sm_create`, before booting.
#[no_mangle]
pub extern "C" fn sm_vsock_attach() -> i64 {
    with(|st| match st.machine.as_mut() {
        Some(m) => {
            m.attach_vsock();
            0
        }
        None => fail(st, "sm_create first"),
    })
}

/// Move the frames for the host into the return buffer. Returns their length.
#[no_mangle]
pub extern "C" fn sm_vsock_take() -> u64 {
    with(|st| {
        st.ret = st.machine.as_mut().map(|m| m.vsock_frames()).unwrap_or_default();
        st.ret.len() as u64
    })
}

/// # Safety
/// `ptr` must be valid for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn sm_vsock_deliver(ptr: u64, len: u64) -> i64 {
    let data = bytes(ptr, len);
    with(|st| {
        let Some(m) = st.machine.as_mut() else { return fail(st, "sm_create first") };
        match m.vsock_deliver(data) {
            Ok(()) => 0,
            Err(e) => fail(st, e),
        }
    })
}

// ---- JIT (see crates/core/src/jit.rs) ----
//
// JS grows the exported function table by `sm_jit_slots()`, passes the first new index to
// `sm_jit_enable` (with whether the host can tail-call, which lets compiled blocks jump to each
// other), then after every `sm_run` slice installs whatever `sm_jit_outbox_*`
// holds (records of `idx: u32, len: u32, wasm`) at slot `base + idx` and calls `sm_jit_ack`.
// The module it compiles imports `env.memory`, `env.ld` and `env.st` (the helpers below), and when
// chaining also `env.lookup` and the function table as `env.table`.

#[no_mangle]
pub extern "C" fn sm_jit_slots() -> u64 {
    JitCpu::jit_slots() as u64
}

#[no_mangle]
pub extern "C" fn sm_jit_enable(base: u64, chain: u64) -> i64 {
    with(|st| match st.machine.as_mut() {
        Some(m) => {
            m.cpu.jit_enable(base as usize);
            m.cpu.jit_set_chain(chain != 0);
            0
        }
        None => fail(st, "no machine"),
    })
}

#[no_mangle]
pub extern "C" fn sm_jit_outbox_ptr() -> u64 {
    with(|st| st.machine.as_mut().map_or(0, |m| m.cpu.jit_outbox().as_ptr() as usize as u64))
}

#[no_mangle]
pub extern "C" fn sm_jit_outbox_len() -> u64 {
    with(|st| st.machine.as_mut().map_or(0, |m| m.cpu.jit_outbox().len() as u64))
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
/// `cpu` is the core pointer the emulator itself passed to the compiled function.
#[no_mangle]
pub unsafe extern "C" fn sm_jit_ld(cpu: u64, addr: u64, size: u32) -> u64 {
    (*(cpu as usize as *mut JitCpu)).jit_load(addr, size)
}

/// # Safety
/// As for `sm_jit_ld`.
#[no_mangle]
pub unsafe extern "C" fn sm_jit_st(cpu: u64, addr: u64, val: u64, size: u32) {
    (*(cpu as usize as *mut JitCpu)).jit_store(addr, val, size)
}

/// # Safety
/// As for `sm_jit_ld`.
#[no_mangle]
pub unsafe extern "C" fn sm_jit_fp(cpu: u64, inst: u32, raw: u32) {
    (*(cpu as usize as *mut JitCpu)).jit_fp(inst, raw)
}

/// # Safety
/// As for `sm_jit_ld`.
#[no_mangle]
pub unsafe extern "C" fn sm_jit_step(cpu: u64) -> u32 {
    (*(cpu as usize as *mut JitCpu)).jit_step()
}

/// For compiled code that is about to leave towards `pc`: the function table slot of the compiled
/// block there (to tail-call), or -1.
///
/// # Safety
/// As for `sm_jit_ld`.
#[no_mangle]
pub unsafe extern "C" fn sm_jit_lookup(cpu: u64, pc: u64) -> i64 {
    (*(cpu as usize as *mut JitCpu)).jit_lookup(pc)
}

/// Most blocks compiled into one function (tuning).
#[no_mangle]
pub extern "C" fn sm_jit_region(n: u64) {
    with(|st| {
        if let Some(m) = st.machine.as_mut() {
            m.cpu.jit_set_region(n.min(64) as usize);
        }
    })
}

/// Hits before a block is compiled (tuning).
#[no_mangle]
pub extern "C" fn sm_jit_threshold(n: u64) {
    with(|st| {
        if let Some(m) = st.machine.as_mut() {
            m.cpu.jit_set_threshold(n.min(65535) as u16);
        }
    })
}

/// Where guest RAM lives in wasm memory, and how big it is (differential tests).
#[no_mangle]
pub extern "C" fn sm_ram_ptr() -> u64 {
    with(|st| st.machine.as_ref().map_or(0, |m| m.cpu.bus.ram.as_ptr() as usize as u64))
}

#[no_mangle]
pub extern "C" fn sm_ram_len() -> u64 {
    with(|st| st.machine.as_ref().map_or(0, |m| m.cpu.bus.ram.len() as u64))
}

/// Program counter (debugging and differential tests).
#[no_mangle]
pub extern "C" fn sm_pc() -> u64 {
    with(|st| st.machine.as_ref().map_or(0, |m| m.cpu.pc()))
}

/// Integer register `i` (0..31); out of range reads as 0.
#[no_mangle]
pub extern "C" fn sm_reg(i: u64) -> u64 {
    with(|st| st.machine.as_ref().map_or(0, |m| m.cpu.reg(i as usize)))
}

#[no_mangle]
pub extern "C" fn sm_error_len() -> u64 {
    with(|st| st.err.len() as u64)
}

#[no_mangle]
pub extern "C" fn sm_error_ptr() -> u64 {
    with(|st| st.err.as_ptr() as usize as u64)
}

// ---- guest filesystem (layered, over virtio-9p) ----
//
// JS puts blobs (layer manifests and chunks) into the module's store, attaches a
// stack by digest, and after the guest has run can commit its changes as a new
// layer and read the new blobs back out. Digests are always 32 raw bytes.

unsafe fn digests(p: u64, n: u64) -> Vec<Digest> {
    let b = bytes(p, n * 32);
    b.chunks(32).map(|c| c.try_into().unwrap()).collect()
}

/// Add a blob to the store. Its digest (computed here, never trusted from JS) is
/// readable at `sm_ret_ptr`/`sm_ret_len` afterwards.
///
/// # Safety
/// `ptr` must be valid for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn sm_store_put(ptr: u64, len: u64) -> i64 {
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
pub unsafe extern "C" fn sm_store_get(digest: u64) -> i64 {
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
pub extern "C" fn sm_store_list() -> u64 {
    with(|st| {
        st.ret = st.store.digests().concat();
        (st.ret.len() / 32) as u64
    })
}

/// Give a value for a parameter the layers' templates need. Call before `sm_attach_fs`.
///
/// # Safety
/// Both pointers must be valid for their lengths.
#[no_mangle]
pub unsafe extern "C" fn sm_fs_param(name: u64, name_len: u64, value: u64, value_len: u64) -> i64 {
    let (name, value) = (String::from_utf8_lossy(bytes(name, name_len)), bytes(value, value_len).to_vec());
    with(|st| match st.params.insert(&name, value) {
        Ok(()) => 0,
        Err(e) => {
            st.params = Params::default(); // the caller starts over
            fail(st, e)
        }
    })
}

/// How many MiB of file data the guest may write (0: the default). Call before `sm_attach_fs`.
#[no_mangle]
pub extern "C" fn sm_fs_space(mib: u64) {
    with(|st| st.quota = if mib == 0 { Quota::default() } else { Quota::with_space(mib) })
}

/// Mount `base` plus `n` layers (bottom to top) from the store and attach them to
/// the machine as the 9p share tagged `root`. Call after `sm_create`, before booting.
///
/// # Safety
/// `base` must point at 32 bytes and `layers` at `32 * n`.
#[no_mangle]
pub unsafe extern "C" fn sm_attach_fs(base: u64, layers: u64, n: u64) -> i64 {
    attach(digests(base, 1)[0], &digests(layers, n), None)
}

/// `sm_attach_fs` with the layer `draft` on top, as if the guest had made those changes: the next commit
/// covers them too.
///
/// # Safety
/// `base` and `draft` must point at 32 bytes and `layers` at `32 * n`.
#[no_mangle]
pub unsafe extern "C" fn sm_attach_fs_draft(base: u64, layers: u64, n: u64, draft: u64) -> i64 {
    attach(digests(base, 1)[0], &digests(layers, n), Some(digests(draft, 1)[0]))
}

fn attach(base: Digest, layers: &[Digest], draft: Option<Digest>) -> i64 {
    with(|st| {
        let params = std::mem::take(&mut st.params);
        let Some(m) = st.machine.as_mut() else { return fail(st, "sm_create first") };
        let (store, quota, limits) = (st.store.clone(), st.quota, Limits::default());
        let fs = match &draft {
            Some(d) => Vfs::mount_draft(store, &base, layers, d, params, quota, limits),
            None => Vfs::mount_with(store, &base, layers, params, quota, limits),
        };
        match fs {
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
pub extern "C" fn sm_fs_wanted() -> u64 {
    with(|st| {
        st.ret = st.machine.as_mut().map(|m| m.fs_wanted()).unwrap_or_default().concat();
        (st.ret.len() / 32) as u64
    })
}

/// Give up on a chunk (fetch failed or the store returned the wrong bytes): reads needing it fail with EIO.
///
/// # Safety
/// `digest` must point at 32 bytes.
#[no_mangle]
pub unsafe extern "C" fn sm_fs_fail(digest: u64) {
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
pub extern "C" fn sm_store_lazy(on: u64) {
    with(|st| st.store.set_lazy(on != 0))
}

/// Validate a stack from the blobs already in the store (see `subimago_vfs::check`): the report
/// (tab-separated lines, see `StackReport::to_text`) is in the return buffer. Works without a machine.
///
/// # Safety
/// `base` must point at 32 bytes and `layers` at `32 * n`.
#[no_mangle]
pub unsafe extern "C" fn sm_check_stack(base: u64, layers: u64, n: u64) -> i64 {
    let (base, layers) = (digests(base, 1)[0], digests(layers, n));
    with(|st| {
        st.ret = subimago_machine::vfs::check::check_stack(&*st.store, &base, &layers, &Limits::default()).to_text().into_bytes();
        0
    })
}

/// What a commit would contain right now, without committing: lines `A|M|D <TAB> size <TAB> path`.
#[no_mangle]
pub extern "C" fn sm_fs_changes() -> i64 {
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
pub extern "C" fn sm_commit() -> i64 {
    with(|st| {
        let Some(fs) = st.machine.as_mut().and_then(|m| m.fs_mut()) else { return fail(st, "no filesystem attached") };
        match fs.commit() {
            Ok(Some(d)) => {
                st.ret = d.to_vec();
                1
            }
            Ok(None) => 0,
            Err(e) => {
                let why = fs.commit_error(e);
                fail(st, why)
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn sm_ret_ptr() -> u64 {
    with(|st| st.ret.as_ptr() as usize as u64)
}

#[no_mangle]
pub extern "C" fn sm_ret_len() -> u64 {
    with(|st| st.ret.len() as u64)
}

/// Differential tests, with one core: one turn of `chunk` instructions, or, with `exact` != 0, of just as many as the
/// u64 at `count` says, in the interpreter. What it ran goes to `count` and the core's state to the return buffer.
/// Returns 0 while there is more to do.
/// # Safety
/// `count` must point at a u64.
#[no_mangle]
pub unsafe extern "C" fn sm_round(chunk: u64, exact: u64, count: u64) -> i64 {
    with(|st| {
        let Some(m) = st.machine.as_mut() else { return fail(st, "sm_create first") };
        let count = &mut *(count as usize as *mut u64);
        let (stop, did) = m.round(chunk, (exact != 0).then_some(*count));
        *count = did;
        st.out.extend(m.take_output());
        st.ret = m.core_state().into_iter().flat_map(|v| v.to_le_bytes()).collect();
        (stop != Stop::Budget) as i64
    })
}

/// Telemetry: little-endian u64 totals in the return buffer (`sm_ret_ptr`), in the order of
/// `STAT_NAMES` in sdk/emulator.js. Returns how many.
#[no_mangle]
pub extern "C" fn sm_stats() -> u64 {
    with(|st| {
        let Some(m) = st.machine.as_ref() else { return 0 };
        let (s, (live, compiled, cache_bytes)) = m.stats();
        let p9 = m.fs_stats().unwrap_or_default();
        let v = [
            s.jit_entries,
            s.jit_instr,
            s.decodes,
            s.flushes,
            s.tlb_misses,
            s.exceptions,
            s.interrupts,
            live as u64,
            compiled as u64,
            cache_bytes as u64,
            p9.requests,
            p9.read_bytes,
            p9.write_bytes,
            p9.waits,
            st.store.len() as u64,
            st.store.bytes(),
        ];
        st.ret = v.iter().flat_map(|x| x.to_le_bytes()).collect();
        v.len() as u64
    })
}

// ---- cores on threads (the build with shared memory and `+atomics`) ----
//
// One instance of this module runs per core, each in its own Worker, all on the same shared
// memory. The page's own instance is the device thread: it boots the machine, calls `sm_mt_prepare`
// and then `sm_run` as usual (which services devices and waits). Each core's Worker calls
// `sm_mt_core_new(h)` once, then `sm_mt_core_slice()` over and over, installing what
// `sm_mt_jit_*` hands out between slices exactly as the page does for `sm_run`.

#[cfg(all(target_family = "wasm", target_feature = "atomics"))]
mod threads {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::Arc;
    use subimago_machine::Shared;

    static SHARED: AtomicUsize = AtomicUsize::new(0);

    thread_local! {
        static CORE: RefCell<Option<CoreRunner>> = const { RefCell::new(None) };
    }

    /// Build what the cores share. Returns how many cores there are.
    #[no_mangle]
    pub extern "C" fn sm_mt_prepare() -> i64 {
        with(|st| {
            let Some(m) = st.machine.as_mut() else { return fail(st, "sm_create first") };
            let n = m.mt_prepare();
            let sh = m.mt_shared().expect("just built");
            SHARED.store(Arc::into_raw(sh) as usize, SeqCst);
            n as i64
        })
    }

    /// In a core's Worker: make this instance's CPU for core `h`.
    #[no_mangle]
    pub extern "C" fn sm_mt_core_new(h: u64) -> i64 {
        let p = SHARED.load(SeqCst) as *const Shared;
        if p.is_null() {
            return -1;
        }
        let sh = unsafe {
            Arc::increment_strong_count(p);
            Arc::from_raw(p)
        };
        CORE.with(|c| *c.borrow_mut() = Some(CoreRunner::new(sh, h as usize)));
        0
    }

    /// Run the core for a slice (or wait, if it is stopped or asleep). 0: the machine is going away.
    #[no_mangle]
    pub extern "C" fn sm_mt_core_slice() -> i64 {
        CORE.with(|c| c.borrow_mut().as_mut().map_or(0, |r| r.slice() as i64))
    }

    #[no_mangle]
    pub extern "C" fn sm_mt_core_instret() -> u64 {
        CORE.with(|c| c.borrow().as_ref().map_or(0, |r| r.instret()))
    }

    /// # Safety
    /// As for `sm_jit_ld`, on a core's Worker.
    #[no_mangle]
    pub unsafe extern "C" fn sm_mt_jit_ld(cpu: u64, addr: u64, size: u32) -> u64 {
        (*(cpu as usize as *mut subimago_machine::Cpu<CoreBus>)).jit_load(addr, size)
    }

    /// # Safety
    /// As for `sm_jit_ld`, on a core's Worker.
    #[no_mangle]
    pub unsafe extern "C" fn sm_mt_jit_st(cpu: u64, addr: u64, val: u64, size: u32) {
        (*(cpu as usize as *mut subimago_machine::Cpu<CoreBus>)).jit_store(addr, val, size)
    }

    /// # Safety
    /// As for `sm_jit_ld`, on a core's Worker.
    #[no_mangle]
    pub unsafe extern "C" fn sm_mt_jit_fp(cpu: u64, inst: u32, raw: u32) {
        (*(cpu as usize as *mut subimago_machine::Cpu<CoreBus>)).jit_fp(inst, raw)
    }

    /// # Safety
    /// As for `sm_jit_ld`, on a core's Worker.
    #[no_mangle]
    pub unsafe extern "C" fn sm_mt_jit_step(cpu: u64) -> u32 {
        (*(cpu as usize as *mut subimago_machine::Cpu<CoreBus>)).jit_step()
    }

    /// # Safety
    /// As for `sm_jit_ld`, on a core's Worker.
    #[no_mangle]
    pub unsafe extern "C" fn sm_mt_jit_lookup(cpu: u64, pc: u64) -> i64 {
        (*(cpu as usize as *mut subimago_machine::Cpu<CoreBus>)).jit_lookup(pc)
    }

    #[no_mangle]
    pub extern "C" fn sm_mt_jit_enable(base: u64, chain: u64) {
        CORE.with(|c| {
            if let Some(r) = c.borrow_mut().as_mut() {
                r.jit_enable(base as usize, chain != 0);
            }
        })
    }

    #[no_mangle]
    pub extern "C" fn sm_mt_jit_threshold(n: u64) {
        CORE.with(|c| {
            if let Some(r) = c.borrow_mut().as_mut() {
                r.jit_set_threshold(n.min(65535) as u16);
            }
        })
    }

    #[no_mangle]
    pub extern "C" fn sm_mt_jit_outbox_ptr() -> u64 {
        CORE.with(|c| c.borrow_mut().as_mut().map_or(0, |r| r.jit_outbox().as_ptr() as usize as u64))
    }

    #[no_mangle]
    pub extern "C" fn sm_mt_jit_outbox_len() -> u64 {
        CORE.with(|c| c.borrow_mut().as_mut().map_or(0, |r| r.jit_outbox().len() as u64))
    }

    #[no_mangle]
    pub extern "C" fn sm_mt_jit_ack() {
        CORE.with(|c| {
            if let Some(r) = c.borrow_mut().as_mut() {
                r.jit_ack();
            }
        })
    }
}
