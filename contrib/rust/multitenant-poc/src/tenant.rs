//! The per-tenant state: its mimalloc heaps, its counters, and the allocate / free / resize logic
//! shared by the explicit allocator handle and the routing global allocator.

use crate::budget::Budget;
use crate::heap_index;
use mimalloc::{sys, Heap};
use std::alloc::{AllocError, Allocator, Layout};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

/// The id the application uses for a tenant.
pub type TenantId = u64;

/// How a tenant's memory limit is applied to one allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CapMode {
    /// Refuse the allocation if it would go over the limit. Used by explicit `TenantAlloc` handles.
    Hard,
    /// Always allow it, but record it; the application checks `is_over_budget()` to stop admitting
    /// work. Used inside scopes, because a global allocator can only fail by aborting the process.
    Soft,
}

/// A point-in-time copy of a tenant's counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TenantStats {
    /// Bytes currently allocated (as requested by the program, not rounded up by mimalloc).
    /// Exact when the tenant is idle; approximate while it is allocating or freeing on other threads.
    pub live_bytes: usize,
    /// The highest `live_bytes` seen so far. Sampled about every 64 KiB of allocations per thread
    /// group, so short spikes smaller than that may be missed.
    pub peak_bytes: usize,
    /// The part of `live_bytes` that lives outside the shared pool because the pool was full.
    pub spilled_bytes: usize,
    /// The configured limit, or `usize::MAX` for no limit.
    pub limit_bytes: usize,
    /// Number of successful allocations (not counting resizes).
    pub allocations: u64,
    /// Allocations or resizes refused because they would go over a hard limit.
    pub rejected: u64,
    /// Allocations or resizes that failed because no memory was available (pool full with
    /// `PoolFullPolicy::Fail`, or the OS ran out).
    pub failed: u64,
}

/// Rare-event counters, on their own cache lines so that they don't slow down the budget.
#[repr(align(128))]
#[derive(Default)]
struct Counters {
    spilled: AtomicUsize,
    rejected: AtomicU64,
    failed: AtomicU64,
}

/// The memory of one tenant.
///
/// Its address is stored in the heap index, so it must stay at the same place and must outlive
/// every block it allocated. `Tenant` (in `alloc.rs`) makes sure of that.
pub(crate) struct TenantCore {
    pub(crate) id: TenantId,
    budget: Budget,
    /// Where allocations go first: bound to the shared pool if there is one, otherwise a normal heap.
    main_heap: Heap,
    /// Where allocations go when the pool is full (only with `PoolFullPolicy::Spill`).
    spill_heap: Option<Heap>,
    counters: Counters,
}

/// Why a tenant could not be created.
#[derive(Debug)]
pub(crate) enum CreateError {
    /// mimalloc refused to create another heap (it supports about 64,500 per process).
    HeapCreationFailed,
    /// The heap index is full.
    TooManyHeaps,
}

impl TenantCore {
    /// Create the heaps for a tenant. Call [`TenantCore::register`] once it has its final address.
    pub(crate) fn new(
        id: TenantId,
        limit: usize,
        main_heap: Option<Heap>,
        spill_heap: Option<Heap>,
    ) -> Result<Self, CreateError> {
        Ok(TenantCore {
            id,
            budget: Budget::new(limit),
            main_heap: main_heap.ok_or(CreateError::HeapCreationFailed)?,
            spill_heap,
            counters: Counters::default(),
        })
    }

    /// Add this tenant's heaps to the heap index, so its blocks can be found from any pointer.
    pub(crate) fn register(&self) -> Result<(), CreateError> {
        heap_index::register(self.main_heap.as_ptr(), self)
            .map_err(|_| CreateError::TooManyHeaps)?;
        if let Some(spill) = &self.spill_heap {
            if heap_index::register(spill.as_ptr(), self).is_err() {
                heap_index::unregister(self.main_heap.as_ptr());
                return Err(CreateError::TooManyHeaps);
            }
        }
        Ok(())
    }

    pub(crate) fn unregister(&self) {
        heap_index::unregister(self.main_heap.as_ptr());
        if let Some(spill) = &self.spill_heap {
            heap_index::unregister(spill.as_ptr());
        }
    }

    pub(crate) fn main_heap(&self) -> &Heap {
        &self.main_heap
    }

    /// Give this tenant's unused memory back to the OS (or the pool).
    pub(crate) fn collect(&self) {
        self.main_heap.collect(true);
        if let Some(spill) = &self.spill_heap {
            spill.collect(true);
        }
    }

    pub(crate) fn live_bytes(&self) -> usize {
        self.budget.in_use()
    }

    pub(crate) fn limit(&self) -> usize {
        self.budget.limit()
    }

    pub(crate) fn stats(&self) -> TenantStats {
        let c = &self.counters;
        TenantStats {
            live_bytes: self.budget.in_use(),
            peak_bytes: self.budget.peak(),
            spilled_bytes: c.spilled.load(Relaxed),
            limit_bytes: self.budget.limit(),
            allocations: self.budget.allocations(),
            rejected: c.rejected.load(Relaxed),
            failed: c.failed.load(Relaxed),
        }
    }

    /// Does one of this tenant's heaps own the block `ptr` points into?
    pub(crate) fn owns(&self, ptr: *const u8) -> bool {
        self.is_own_heap(unsafe { sys::mi_heap_of(ptr.cast()) })
    }

    fn is_own_heap(&self, heap: *mut sys::mi_heap_t) -> bool {
        heap == self.main_heap.as_ptr()
            || self.spill_heap.as_ref().is_some_and(|s| s.as_ptr() == heap)
    }

    // ---- accounting -------------------------------------------------------------------------

    /// Charge `bytes` to the tenant; a hard cap refuses (and counts the refusal) if that would go
    /// over the limit.
    fn charge(&self, bytes: usize, mode: CapMode) -> Result<(), AllocError> {
        if self.budget.charge(bytes, mode == CapMode::Hard) {
            Ok(())
        } else {
            self.counters.rejected.fetch_add(1, Relaxed);
            Err(AllocError)
        }
    }

    fn refund(&self, bytes: usize) {
        self.budget.refund(bytes);
    }

    /// Is this live block in the spill heap (outside the pool)?
    fn is_spill_block(&self, block: *const u8) -> bool {
        self.spill_heap
            .as_ref()
            .is_some_and(|spill| unsafe { sys::mi_heap_of(block.cast()) } == spill.as_ptr())
    }

    // ---- allocation -------------------------------------------------------------------------

    /// Allocate a block for this tenant and charge it.
    pub(crate) fn allocate(
        &self,
        layout: Layout,
        zeroed: bool,
        mode: CapMode,
    ) -> Result<NonNull<[u8]>, AllocError> {
        if layout.size() == 0 {
            return Ok(dangling(layout));
        }
        self.charge(layout.size(), mode)?;
        match self.allocate_uncharged(layout, zeroed) {
            Ok(block) => {
                self.budget.count_allocation();
                if self.is_spill_block(block.as_ptr().cast()) {
                    self.counters.spilled.fetch_add(layout.size(), Relaxed);
                }
                Ok(block)
            }
            Err(e) => {
                self.refund(layout.size());
                self.counters.failed.fetch_add(1, Relaxed);
                Err(e)
            }
        }
    }

    /// Get memory from the main heap, or from the spill heap when the pool is full.
    fn allocate_uncharged(
        &self,
        layout: Layout,
        zeroed: bool,
    ) -> Result<NonNull<[u8]>, AllocError> {
        let from = |heap: &Heap| {
            if zeroed {
                heap.allocate_zeroed(layout)
            } else {
                heap.allocate(layout)
            }
        };
        from(&self.main_heap).or_else(|e| match &self.spill_heap {
            Some(spill) => from(spill),
            None => Err(e),
        })
    }

    /// Free a block of this tenant (from any thread) and refund it.
    ///
    /// # Safety
    /// `ptr` must be a live block allocated by this tenant with `layout`.
    pub(crate) unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        if layout.size() == 0 {
            return;
        }
        if self.is_spill_block(ptr.as_ptr()) {
            self.counters.spilled.fetch_sub(layout.size(), Relaxed);
        }
        // `mi_free` works for a block of any heap, on any thread.
        unsafe { (&self.main_heap).deallocate(ptr, layout) };
        self.refund(layout.size());
    }

    /// Grow or shrink a block of this tenant; the result still belongs to this tenant.
    ///
    /// mimalloc only resizes a block inside the heap that owns it (asking another heap fails), so
    /// this always resizes in the owner heap. If that fails (for example the pool is full), the
    /// block moves: allocate elsewhere, copy, free the old one.
    ///
    /// # Safety
    /// `ptr` must be a live block allocated by this tenant with `old`, and `new.align() == old.align()`
    /// or as allowed by the `Allocator::grow`/`shrink` contracts.
    pub(crate) unsafe fn resize(
        &self,
        ptr: NonNull<u8>,
        old: Layout,
        new: Layout,
        zero_new_bytes: bool,
        mode: CapMode,
    ) -> Result<NonNull<[u8]>, AllocError> {
        if old.size() == 0 {
            return self.allocate(new, zero_new_bytes, mode);
        }
        if new.size() == 0 {
            unsafe { self.deallocate(ptr, old) };
            return Ok(dangling(new));
        }

        let growing = new.size() > old.size();
        if growing {
            self.charge(new.size() - old.size(), mode)?;
        }

        // Where the block lives decides which heap may resize it. Look it up before resizing:
        // afterwards the old pointer may already be freed.
        let owner_heap = unsafe { sys::mi_heap_of(ptr.as_ptr().cast()) };
        let (owner, was_spilled) = match &self.spill_heap {
            Some(spill) if spill.as_ptr() == owner_heap => (spill, true),
            _ => (&self.main_heap, false),
        };
        let in_place = unsafe {
            if !growing {
                owner.shrink(ptr, old, new)
            } else if zero_new_bytes {
                owner.grow_zeroed(ptr, old, new)
            } else {
                owner.grow(ptr, old, new)
            }
        };

        let (block, is_spilled) = match in_place {
            // Resized by the owner heap, so it is still in the same heap.
            Ok(block) => (block, was_spilled),
            // The owner heap couldn't do it: move the block (pool first, then spill).
            Err(_) => match self.allocate_uncharged(new, zero_new_bytes) {
                Ok(block) => {
                    unsafe {
                        let keep = old.size().min(new.size());
                        ptr::copy_nonoverlapping(ptr.as_ptr(), block.as_ptr().cast::<u8>(), keep);
                        (&self.main_heap).deallocate(ptr, old);
                    }
                    (block, self.is_spill_block(block.as_ptr().cast()))
                }
                Err(e) => {
                    if growing {
                        self.refund(new.size() - old.size());
                    }
                    self.counters.failed.fetch_add(1, Relaxed);
                    return Err(e);
                }
            },
        };

        if was_spilled {
            self.counters.spilled.fetch_sub(old.size(), Relaxed);
        }
        if is_spilled {
            self.counters.spilled.fetch_add(new.size(), Relaxed);
        }
        if !growing {
            self.refund(old.size() - new.size());
        }
        Ok(block)
    }
}

/// A non-null, well-aligned pointer for zero-sized allocations; such blocks are never freed.
fn dangling(layout: Layout) -> NonNull<[u8]> {
    let ptr = ptr::without_provenance_mut::<u8>(layout.align());
    NonNull::slice_from_raw_parts(NonNull::new(ptr).expect("alignment is never 0"), 0)
}
