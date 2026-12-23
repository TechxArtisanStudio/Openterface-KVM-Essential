//! Thread-local allocation counting global allocator.
//!
//! The performance suite installs [`CountingAlloc`] as the binary's global
//! allocator so every benchmark can report how much heap traffic an operation
//! causes. Counters are thread-local: worker threads spawned inside a
//! benchmark do not pollute the measured thread, and the allocator never
//! allocates itself (const-initialised `Cell`s, `try_with` during teardown).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static ALLOC_COUNT: Cell<u64> = const { Cell::new(0) };
    static ALLOC_BYTES: Cell<u64> = const { Cell::new(0) };
}

/// Wrapper around [`System`] that counts allocations on the calling thread.
pub struct CountingAlloc;

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size() as u64);
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size() as u64);
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size as u64);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

fn record(size: u64) {
    let _ = ALLOC_COUNT.try_with(|count| count.set(count.get() + 1));
    let _ = ALLOC_BYTES.try_with(|bytes| bytes.set(bytes.get() + size));
}

/// Reset the calling thread's allocation counters.
pub fn reset() {
    let _ = ALLOC_COUNT.try_with(|count| count.set(0));
    let _ = ALLOC_BYTES.try_with(|bytes| bytes.set(0));
}

/// Read the calling thread's `(allocation count, allocated bytes)`.
pub fn snapshot() -> (u64, u64) {
    let count = ALLOC_COUNT.try_with(Cell::get).unwrap_or(0);
    let bytes = ALLOC_BYTES.try_with(Cell::get).unwrap_or(0);
    (count, bytes)
}
