//! The allocator of the 64-bit build: the standard one, but memory grows in big steps.
//!
//! Firefox copies the whole memory whenever a 64-bit one grows (a quarter of a second with 512 MiB of guest RAM),
//! and the standard allocator grows it by as little as 64 KiB, which streaming layers in does all the time.

use std::alloc::{GlobalAlloc, Layout, System};

const STEP: usize = 128 << 20;

struct BigSteps;

#[global_allocator]
static ALLOCATOR: BigSteps = BigSteps;

fn pages() -> usize {
    core::arch::wasm64::memory_size(0)
}

/// If an allocation made memory grow, grow it further. What is freed here is what the next ones are cut from: the
/// standard allocator never gives memory back.
unsafe fn after(p: *mut u8, before: usize) -> *mut u8 {
    if pages() != before {
        let room = Layout::from_size_align_unchecked(STEP, 16);
        let r = System.alloc(room);
        if !r.is_null() {
            System.dealloc(r, room);
        }
    }
    p
}

unsafe impl GlobalAlloc for BigSteps {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let before = pages();
        after(System.alloc(l), before)
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        // Guest RAM: take the step along with it, and give the end back, so that nothing is copied.
        if l.size() >= STEP {
            if let Ok(more) = Layout::from_size_align(l.size().saturating_add(STEP), l.align()) {
                let p = System.alloc_zeroed(more);
                if !p.is_null() {
                    return System.realloc(p, more, l.size());
                }
            }
        }
        let before = pages();
        after(System.alloc_zeroed(l), before)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
        let before = pages();
        after(System.realloc(p, l, size), before)
    }
}
