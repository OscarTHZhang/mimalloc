//! A fixed-size, lock-free table from a mimalloc heap to the tenant that owns it.
//!
//! The routing global allocator has to find the owner of every block it frees or resizes. It does
//! that with `mi_heap_of(block)` followed by a lookup here. The lookup must never allocate (it runs
//! inside the global allocator) and must be cheap, so the table is a static open-addressing hash
//! table: lookups are lock-free, and inserts/removes (rare: only when tenants come and go) are
//! serialized by a mutex.

use crate::tenant::TenantCore;
use mimalloc::sys;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::Mutex;

/// Number of slots. A power of two, so a hash can be turned into a slot with a shift.
const SLOT_BITS: u32 = 17;
const SLOT_COUNT: usize = 1 << SLOT_BITS;

/// At most half of the slots hold a heap, so probe chains stay short.
/// This is above mimalloc's own limit of about 64,500 live heaps per process.
pub(crate) const MAX_HEAPS: usize = SLOT_COUNT / 2;

/// Marks a slot whose heap was removed. Lookups skip it and keep probing; inserts may reuse it.
const REMOVED: *mut sys::mi_heap_t = ptr::dangling_mut();

struct HeapIndex {
    /// The heap stored in each slot; null means the slot was never used (ends a probe chain).
    heaps: [AtomicPtr<sys::mi_heap_t>; SLOT_COUNT],
    /// The owner of the heap in the same slot. Written before the heap is published.
    owners: [AtomicPtr<TenantCore>; SLOT_COUNT],
    /// Number of heaps currently stored; lets the allocator skip lookups when there are no tenants.
    len: AtomicUsize,
    /// Serializes inserts and removes. Lookups never take it.
    writer: Mutex<()>,
}

static INDEX: HeapIndex = HeapIndex {
    heaps: [const { AtomicPtr::new(ptr::null_mut()) }; SLOT_COUNT],
    owners: [const { AtomicPtr::new(ptr::null_mut()) }; SLOT_COUNT],
    len: AtomicUsize::new(0),
    writer: Mutex::new(()),
};

/// The first slot to probe for `heap` (Fibonacci hashing spreads aligned pointers well).
fn home_slot(heap: *mut sys::mi_heap_t) -> usize {
    ((heap as usize as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - SLOT_BITS)) as usize
}

/// The table is full (see [`MAX_HEAPS`]).
#[derive(Debug)]
pub(crate) struct IndexFull;

/// Record that `heap` belongs to `owner`.
///
/// The caller must call [`unregister`] before `heap` is deleted or `owner` is freed.
pub(crate) fn register(
    heap: *mut sys::mi_heap_t,
    owner: *const TenantCore,
) -> Result<(), IndexFull> {
    let _writer = INDEX.writer.lock().unwrap_or_else(|e| e.into_inner());
    if INDEX.len.load(Ordering::Relaxed) >= MAX_HEAPS {
        return Err(IndexFull);
    }
    let mut slot = home_slot(heap);
    loop {
        let current = INDEX.heaps[slot].load(Ordering::Relaxed);
        debug_assert!(current != heap, "heap registered twice");
        if current.is_null() || current == REMOVED {
            // Publish the owner before the heap, so a lookup that sees the heap also sees its owner.
            INDEX.owners[slot].store(owner.cast_mut(), Ordering::Relaxed);
            INDEX.heaps[slot].store(heap, Ordering::Release);
            INDEX.len.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        slot = (slot + 1) % SLOT_COUNT;
    }
}

/// Forget `heap`. Does nothing if it was not registered.
pub(crate) fn unregister(heap: *mut sys::mi_heap_t) {
    let _writer = INDEX.writer.lock().unwrap_or_else(|e| e.into_inner());
    let Some(slot) = find_slot(heap) else { return };
    INDEX.heaps[slot].store(REMOVED, Ordering::Release);
    INDEX.len.fetch_sub(1, Ordering::Relaxed);

    // If the next slot was never used, no probe chain continues past this point, so this slot and
    // any removed slots right before it can go back to "never used". This keeps lookups of
    // non-tenant heaps short even after many tenants have come and gone.
    if INDEX.heaps[(slot + 1) % SLOT_COUNT]
        .load(Ordering::Relaxed)
        .is_null()
    {
        let mut clear = slot;
        while INDEX.heaps[clear].load(Ordering::Relaxed) == REMOVED {
            INDEX.heaps[clear].store(ptr::null_mut(), Ordering::Release);
            clear = (clear + SLOT_COUNT - 1) % SLOT_COUNT;
        }
    }
}

fn find_slot(heap: *mut sys::mi_heap_t) -> Option<usize> {
    let mut slot = home_slot(heap);
    for _ in 0..SLOT_COUNT {
        let current = INDEX.heaps[slot].load(Ordering::Acquire);
        if current == heap {
            return Some(slot);
        }
        if current.is_null() {
            return None;
        }
        slot = (slot + 1) % SLOT_COUNT;
    }
    None
}

/// The tenant that owns `heap`, if any.
pub(crate) fn owner_of_heap(heap: *mut sys::mi_heap_t) -> Option<*const TenantCore> {
    find_slot(heap).map(|slot| INDEX.owners[slot].load(Ordering::Relaxed).cast_const())
}

/// The tenant that owns the mimalloc block `block` points into, if any. Never allocates.
#[inline]
pub(crate) fn owner_of_block(block: *const u8) -> Option<*const TenantCore> {
    if INDEX.len.load(Ordering::Relaxed) == 0 {
        return None;
    }
    let heap = unsafe { sys::mi_heap_of(block.cast()) };
    // Most non-tenant blocks live in the main heap; skip the table for them.
    if heap.is_null() || heap == main_heap() {
        return None;
    }
    owner_of_heap(heap)
}

fn main_heap() -> *mut sys::mi_heap_t {
    static MAIN: AtomicPtr<sys::mi_heap_t> = AtomicPtr::new(ptr::null_mut());
    let mut heap = MAIN.load(Ordering::Relaxed);
    if heap.is_null() {
        heap = unsafe { sys::mi_heap_main() };
        MAIN.store(heap, Ordering::Relaxed);
    }
    heap
}
