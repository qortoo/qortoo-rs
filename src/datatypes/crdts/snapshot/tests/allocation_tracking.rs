//! Requested byte accounting for allocations on the benchmark thread.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Allocations {
    pub allocations: usize,
    pub reallocations: usize,
    pub requested_bytes: usize,
    pub released_bytes: usize,
    pub peak_growth_bytes: usize,
}

thread_local! {
    static ACTIVE: Cell<Option<Allocations>> = const { Cell::new(None) };
}

struct TrackingAllocator;

#[global_allocator]
static ALLOCATOR: TrackingAllocator = TrackingAllocator;

fn record(allocated: usize, released: usize, allocations: usize, reallocations: usize) {
    // Access may fail during thread teardown. No accounting is needed then.
    let _ = ACTIVE.try_with(|active| {
        if let Some(mut stats) = active.get() {
            stats.allocations = stats.allocations.saturating_add(allocations);
            stats.reallocations = stats.reallocations.saturating_add(reallocations);
            stats.requested_bytes = stats.requested_bytes.saturating_add(allocated);
            stats.released_bytes = stats.released_bytes.saturating_add(released);
            let growth = stats.requested_bytes.saturating_sub(stats.released_bytes);
            stats.peak_growth_bytes = stats.peak_growth_bytes.max(growth);
            active.set(Some(stats));
        }
    });
}

// SAFETY: Forward every operation and its layout unchanged to System. Accounting
// uses only thread-local integers and does not allocate, inspect pointers or unwind.
unsafe impl GlobalAlloc for TrackingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller supplies a valid allocation layout.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record(layout.size(), 0, 1, 0);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller supplies a valid allocation layout.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record(layout.size(), 0, 1, 0);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: The caller supplies the original pointer and layout.
        unsafe { System.dealloc(ptr, layout) };
        record(0, layout.size(), 0, 0);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: The caller supplies a valid pointer, original layout and new size.
        let ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !ptr.is_null() {
            record(new_size, layout.size(), 0, 1);
        }
        ptr
    }
}

struct ResetTracking;

impl Drop for ResetTracking {
    fn drop(&mut self) {
        ACTIVE.set(None);
    }
}

pub(super) fn track<T>(action: impl FnOnce() -> T) -> (T, Allocations) {
    assert!(ACTIVE.get().is_none(), "nested allocation measurement");
    ACTIVE.set(Some(Allocations::default()));
    let _reset = ResetTracking;
    let result = action();
    (result, ACTIVE.get().unwrap())
}

#[test]
fn can_track_peak_growth_with_a_buffer_from_an_earlier_phase() {
    let (buffer, create) = track(|| std::hint::black_box(vec![0_u8; 64]));
    assert_eq!(
        create,
        Allocations {
            allocations: 1,
            requested_bytes: 64,
            peak_growth_bytes: 64,
            ..Allocations::default()
        }
    );

    let (remaining, replace) = track(|| {
        let mut buffer = buffer;
        buffer.reserve_exact(64);
        let replacement = std::hint::black_box(vec![0_u8; 32]);
        drop(std::hint::black_box(buffer));
        replacement
    });
    assert_eq!(
        replace,
        Allocations {
            allocations: 1,
            reallocations: 1,
            requested_bytes: 160,
            released_bytes: 192,
            peak_growth_bytes: 96,
        }
    );

    let ((), release) = track(|| drop(std::hint::black_box(remaining)));
    assert_eq!(
        release,
        Allocations {
            released_bytes: 32,
            ..Allocations::default()
        }
    );
}
