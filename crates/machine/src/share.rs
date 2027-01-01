//! What cores that run at the same time share state with. Natively (Linux and macOS) they are processes: memory that stays
//! common when the process forks, and locks and wake-ups that work in it. In wasm they are Workers on one shared memory.

use std::ops::{Deref, DerefMut};
use std::time::Duration;

/// A value at a fixed address, on the heap or in a mapping that forked processes share.
pub struct Seg<T> {
    ptr: *mut T,
    mapped: bool,
}

impl<T> Seg<T> {
    /// `common`: shared with processes forked from now on. What `T` itself points to is not.
    pub fn new(v: T, common: bool) -> Self {
        if !common {
            return Self { ptr: Box::into_raw(Box::new(v)), mapped: false };
        }
        let ptr = map_common(std::mem::size_of::<T>()) as *mut T;
        assert!(std::mem::align_of::<T>() <= 4096);
        unsafe { ptr.write(v) };
        Self { ptr, mapped: true }
    }
}

impl<T> Drop for Seg<T> {
    fn drop(&mut self) {
        unsafe {
            if self.mapped {
                self.ptr.drop_in_place();
                unmap(self.ptr as *mut u8, std::mem::size_of::<T>());
            } else {
                drop(Box::from_raw(self.ptr));
            }
        }
    }
}

impl<T> Deref for Seg<T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        unsafe { &*self.ptr }
    }
}
impl<T> DerefMut for Seg<T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.ptr }
    }
}

#[cfg(not(target_family = "wasm"))]
pub use native::*;
#[cfg(target_family = "wasm")]
pub use wasm::*;

#[cfg(not(target_family = "wasm"))]
mod native {
    use super::*;
    use std::cell::UnsafeCell;
    use std::sync::atomic::{AtomicU32, Ordering::*};

    extern "C" {
        fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
        fn munmap(addr: *mut u8, len: usize) -> i32;
        fn fork() -> i32;
        fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
        fn _exit(code: i32) -> !;
    }

    /// What is not the same on both systems: the flags of a shared mapping, sleeping on a word that another process wakes,
    /// and having a process end with its parent.
    #[cfg(target_os = "linux")]
    mod os {
        use super::*;
        /// MAP_SHARED | MAP_ANONYMOUS | MAP_NORESERVE
        pub const SHARED_MEMORY: i32 = 0x1 | 0x20 | 0x4000;

        extern "C" {
            fn syscall(n: std::ffi::c_long, ...) -> std::ffi::c_long;
            fn prctl(option: i32, ...) -> i32;
            fn getppid() -> i32;
        }
        #[cfg(target_arch = "x86_64")]
        const SYS_FUTEX: std::ffi::c_long = 202;
        #[cfg(not(target_arch = "x86_64"))]
        const SYS_FUTEX: std::ffi::c_long = 98; // every architecture with the generic table

        /// Sleep while `word` holds `is`, for `d` at most. May return early. (Not FUTEX_PRIVATE: other processes wake us.)
        pub fn futex_wait(word: &AtomicU32, is: u32, d: Option<Duration>) {
            let ts = d.map(|d| [d.as_secs() as i64, d.subsec_nanos() as i64]);
            let ts = ts.as_ref().map_or(std::ptr::null(), |t| t.as_ptr());
            unsafe { syscall(SYS_FUTEX, word.as_ptr(), 0, is, ts) };
        }
        pub fn futex_wake(word: &AtomicU32) {
            unsafe { syscall(SYS_FUTEX, word.as_ptr(), 1, 1) };
        }

        /// In a forked process: have it end with `parent`, and name it.
        pub fn adopt(name: &std::ffi::CStr, parent: i32) {
            unsafe {
                prctl(1, 9usize); // PR_SET_PDEATHSIG, SIGKILL
                prctl(15, name.as_ptr()); // PR_SET_NAME
                if getppid() != parent {
                    _exit(0); // it was gone before we asked
                }
            }
        }
        /// Whether the parent of this forked process has gone, and it has to end by itself. Here the system sees to it.
        pub fn orphaned() -> bool {
            false
        }
    }

    #[cfg(target_os = "macos")]
    mod os {
        use super::*;
        use std::sync::atomic::AtomicI32;
        /// MAP_SHARED | MAP_ANON | MAP_NORESERVE
        pub const SHARED_MEMORY: i32 = 0x1 | 0x1000 | 0x40;

        // What libc++ waits with. The public `os_sync_wait_on_address` needs macOS 14.4.
        extern "C" {
            fn __ulock_wait(operation: u32, addr: *mut std::ffi::c_void, value: u64, timeout_us: u32) -> i32;
            fn __ulock_wake(operation: u32, addr: *mut std::ffi::c_void, value: u64) -> i32;
            fn pthread_setname_np(name: *const std::ffi::c_char) -> i32;
            fn getppid() -> i32;
        }
        /// UL_COMPARE_AND_WAIT_SHARED | ULF_NO_ERRNO
        const OPERATION: u32 = 3 | 0x0100_0000;

        pub fn futex_wait(word: &AtomicU32, is: u32, d: Option<Duration>) {
            // 0 is for ever.
            let us = d.map_or(0, |d| d.as_micros().clamp(1, u32::MAX as u128) as u32);
            unsafe { __ulock_wait(OPERATION, word.as_ptr().cast(), is as u64, us) };
        }
        pub fn futex_wake(word: &AtomicU32) {
            unsafe { __ulock_wake(OPERATION, word.as_ptr().cast(), 0) };
        }

        /// In a forked process: whose it is. 0 in any other.
        static PARENT: AtomicI32 = AtomicI32::new(0);

        pub fn adopt(name: &std::ffi::CStr, parent: i32) {
            PARENT.store(parent, SeqCst);
            unsafe { pthread_setname_np(name.as_ptr()) };
            if orphaned() {
                unsafe { _exit(0) };
            }
        }
        /// There is no signal for a parent's death here: a core asks, at least every 100 ms.
        pub fn orphaned() -> bool {
            let parent = PARENT.load(Relaxed);
            parent != 0 && unsafe { getppid() } != parent
        }
    }

    pub use os::orphaned;
    use os::{futex_wait, futex_wake};

    /// Zeroed memory that stays common with processes forked later.
    pub fn map_common(len: usize) -> *mut u8 {
        // PROT_READ | PROT_WRITE
        let p = unsafe { mmap(std::ptr::null_mut(), len.max(1), 3, os::SHARED_MEMORY, -1, 0) };
        assert!(p as isize != -1, "no shared memory: {}", std::io::Error::last_os_error());
        p
    }
    /// # Safety
    /// `p` came from `map_common(len)` and nothing uses it any more.
    pub unsafe fn unmap(p: *mut u8, len: usize) {
        munmap(p, len.max(1));
    }

    /// A mutex. (One whose holder dies stays locked: the holders here only ever move a few words.)
    pub struct Lock<T> {
        /// 0 free, 1 taken, 2 taken and maybe waited for
        word: AtomicU32,
        v: UnsafeCell<T>,
    }
    unsafe impl<T: Send> Sync for Lock<T> {}
    unsafe impl<T: Send> Send for Lock<T> {}

    pub struct Guard<'a, T>(&'a Lock<T>);

    impl<T> Lock<T> {
        pub fn new(v: T) -> Self {
            Self { word: AtomicU32::new(0), v: UnsafeCell::new(v) }
        }
        #[inline]
        pub fn lock(&self) -> Guard<'_, T> {
            if self.word.compare_exchange(0, 1, Acquire, Relaxed).is_err() {
                self.contended();
            }
            Guard(self)
        }
        #[cold]
        fn contended(&self) {
            for _ in 0..100 {
                if self.word.load(Relaxed) == 0 && self.word.compare_exchange(0, 1, Acquire, Relaxed).is_ok() {
                    return;
                }
                std::hint::spin_loop();
            }
            while self.word.swap(2, Acquire) != 0 {
                futex_wait(&self.word, 2, Some(Duration::from_millis(100)));
                if orphaned() {
                    unsafe { _exit(0) }; // its holder may be the parent that is gone
                }
            }
        }
    }
    impl<T> Drop for Guard<'_, T> {
        #[inline]
        fn drop(&mut self) {
            if self.0.word.swap(0, Release) == 2 {
                futex_wake(&self.0.word);
            }
        }
    }
    impl<T> Deref for Guard<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            unsafe { &*self.0.v.get() }
        }
    }
    impl<T> DerefMut for Guard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            unsafe { &mut *self.0.v.get() }
        }
    }

    /// Lets its one owner sleep until woken or a timeout, without losing a wake that comes first (like `thread::park`).
    #[derive(Default)]
    pub struct Parker {
        /// 0 nothing, 1 woken, 2 asleep
        word: AtomicU32,
    }
    impl Parker {
        pub fn park_timeout(&self, d: Duration) {
            if self.word.compare_exchange(0, 2, SeqCst, SeqCst).is_ok() {
                futex_wait(&self.word, 2, Some(d));
            }
            self.word.store(0, SeqCst);
        }
        pub fn unpark(&self) {
            if self.word.swap(1, SeqCst) == 2 {
                futex_wake(&self.word);
            }
        }
    }

    /// Run `f` in a process of its own, which ends with it, or with the calling thread. What it has written is seen here only in
    /// memory from `map_common`.
    pub fn spawn_process(name: &std::ffi::CStr, f: impl FnOnce()) -> std::io::Result<i32> {
        let parent = std::process::id() as i32;
        match unsafe { fork() } {
            -1 => Err(std::io::Error::last_os_error()),
            0 => unsafe {
                os::adopt(name, parent);
                // Never back into the caller's frames, nor through its destructors.
                let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_ok();
                _exit(if ok { 0 } else { 101 })
            },
            pid => Ok(pid),
        }
    }

    /// Whether a process has ended, and if so whether well. `wait`: until it has.
    pub fn ended(pid: i32, wait: bool) -> Option<bool> {
        let mut status = 0;
        loop {
            return match unsafe { waitpid(pid, &mut status, if wait { 0 } else { 1 }) } {
                0 => None,
                -1 if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => continue,
                -1 => Some(true), // not ours any more
                _ => Some(status == 0),
            };
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Nobody tells a process on macOS that its parent has gone: it has to find out.
        #[cfg(target_os = "macos")]
        #[test]
        fn a_process_notices_that_its_parent_has_gone() {
            // 1: the child runs. 2: it has noticed.
            let seen = Seg::new(AtomicU32::new(0), true);
            let wait_for = |n: u32| {
                let began = std::time::Instant::now();
                while seen.load(SeqCst) < n {
                    assert!(began.elapsed() < Duration::from_secs(5), "never got to {n}");
                    std::thread::sleep(Duration::from_millis(1));
                }
            };
            let parent = spawn_process(c"parent", || {
                spawn_process(c"child", || {
                    seen.store(1, SeqCst);
                    while !orphaned() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    seen.store(2, SeqCst);
                })
                .unwrap();
                wait_for(1); // one that finds its parent gone when it starts ends at once
            })
            .unwrap();
            assert_eq!(ended(parent, true), Some(true));
            wait_for(2);
        }

        #[test]
        fn locks_and_wakes_work_between_processes() {
            struct S {
                n: Lock<u64>,
                a: Parker,
                b: Parker,
                turns: AtomicU32,
            }
            let s = Seg::new(S { n: Lock::new(0), a: Parker::default(), b: Parker::default(), turns: AtomicU32::new(0) }, true);
            let work = || (0..200_000).for_each(|_| *s.n.lock() += 1);
            let pids: Vec<_> = (0..3)
                .map(|i| {
                    spawn_process(c"test", || {
                        work();
                        if i == 0 {
                            // ping-pong: a lost wake would cost the timeout
                            for _ in 0..1000 {
                                s.a.park_timeout(Duration::from_secs(5));
                                s.turns.fetch_add(1, SeqCst);
                                s.b.unpark();
                            }
                        }
                    })
                    .unwrap()
                })
                .collect();
            work();
            let t = std::time::Instant::now();
            for _ in 0..1000 {
                s.a.unpark();
                s.b.park_timeout(Duration::from_secs(5));
            }
            assert!(t.elapsed() < Duration::from_secs(4));
            assert!(pids.iter().all(|p| ended(*p, true) == Some(true)));
            assert_eq!((*s.n.lock(), s.turns.load(SeqCst)), (800_000, 1000));
            assert_eq!(ended(spawn_process(c"test", || std::panic::resume_unwind(Box::new(()))).unwrap(), true), Some(false));
        }
    }
}

#[cfg(target_family = "wasm")]
mod wasm {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    pub fn map_common(_len: usize) -> *mut u8 {
        panic!("wasm has no processes")
    }
    /// # Safety
    /// Nothing to call it with.
    pub unsafe fn unmap(_p: *mut u8, _len: usize) {}

    pub struct Lock<T>(Mutex<T>);
    impl<T> Lock<T> {
        pub fn new(v: T) -> Self {
            Self(Mutex::new(v))
        }
        pub fn lock(&self) -> MutexGuard<'_, T> {
            self.0.lock().unwrap()
        }
    }

    /// Without shared memory there is only one thread, and nothing to wait for.
    #[cfg(not(target_feature = "atomics"))]
    #[derive(Default)]
    pub struct Parker;

    #[cfg(not(target_feature = "atomics"))]
    impl Parker {
        pub fn park_timeout(&self, _d: Duration) {}
        pub fn unpark(&self) {}
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
    use core::arch::wasm32 as arch;
    #[cfg(all(target_arch = "wasm64", target_feature = "atomics"))]
    use core::arch::wasm64 as arch;

    /// The same on a futex word (WebAssembly `memory.atomic.wait32` and `notify`, which a Worker may block in).
    #[cfg(target_feature = "atomics")]
    #[derive(Default)]
    pub struct Parker {
        word: std::sync::atomic::AtomicU32,
    }

    #[cfg(target_feature = "atomics")]
    impl Parker {
        pub fn park_timeout(&self, d: Duration) {
            if self.word.swap(0, std::sync::atomic::Ordering::SeqCst) == 1 {
                return;
            }
            let ns = d.as_nanos().min(i64::MAX as u128) as i64;
            // Returns at once if the word is no longer 0 (a wake came in), after `ns` otherwise.
            unsafe { arch::memory_atomic_wait32(self.word.as_ptr() as *mut i32, 0, ns) };
            self.word.store(0, std::sync::atomic::Ordering::SeqCst);
        }
        pub fn unpark(&self) {
            self.word.store(1, std::sync::atomic::Ordering::SeqCst);
            unsafe { arch::memory_atomic_notify(self.word.as_ptr() as *mut i32, 1) };
        }
    }
}
