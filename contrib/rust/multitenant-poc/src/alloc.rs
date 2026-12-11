//! `TenantAlloc`: the explicit per-tenant allocator handle (`Vec::new_in(tenant.clone())`).

use crate::scope;
use crate::tenant::{CapMode, TenantCore, TenantId, TenantStats};
use std::alloc::{AllocError, Allocator, Layout};
use std::mem::ManuallyDrop;
use std::ptr::NonNull;
use std::sync::Arc;

/// Owns a tenant's [`TenantCore`] and decides, when the last handle goes away, whether it is safe
/// to delete the tenant's heaps.
///
/// Aligned so that the reference counts of different tenants (in the `Arc` header, changed on
/// every handle clone) never share a cache line; without it, threads using different tenants slow
/// each other down.
#[repr(align(128))]
pub(crate) struct Tenant {
    /// Boxed so its address never changes (the heap index points at it).
    core: ManuallyDrop<Box<TenantCore>>,
}

impl Tenant {
    /// Create a tenant and register its heaps in the heap index.
    pub(crate) fn new(core: TenantCore) -> Result<Self, crate::tenant::CreateError> {
        let core = scope::untracked(|| Box::new(core));
        core.register()?;
        Ok(Tenant {
            core: ManuallyDrop::new(core),
        })
    }
}

impl Drop for Tenant {
    fn drop(&mut self) {
        if self.core.live_bytes() == 0 {
            // No blocks are left and no handle exists, so nothing can reach the heaps any more.
            self.core.unregister();
            scope::untracked(|| unsafe { ManuallyDrop::drop(&mut self.core) });
        } else {
            // Some blocks (for example made inside a scope and stored in plain std types) are still
            // alive. Freeing them later must find this tenant, so keep it (and its heaps) forever.
            // Deleting the heaps would silently move those blocks to the main heap instead.
        }
    }
}

/// An allocator that puts memory into one tenant's heap and charges it to that tenant.
///
/// - Implements [`Allocator`]: use it with `Vec::new_in`, `Box::new_in`,
///   [`try_box_in`](crate::try_box_in). A borrowed `&TenantAlloc` works too (std implements
///   `Allocator` for references); it avoids touching the handle's shared reference count for every
///   buffer, which matters when many threads use one tenant.
/// - Cheap to clone (an `Arc`), `Send` and `Sync`: blocks can be moved to, grown on, and freed on any
///   thread, and stay charged to this tenant until they are freed.
/// - Enforces the tenant's limit as a hard cap: going over returns [`AllocError`]. Use fallible
///   methods (`try_reserve`, `try_box_in`); infallible ones (`push`, `Box::new_in`) abort on error.
#[derive(Clone)]
pub struct TenantAlloc(pub(crate) Arc<Tenant>);

impl TenantAlloc {
    pub(crate) fn core(&self) -> &TenantCore {
        &self.0.core
    }

    /// The tenant's id.
    pub fn id(&self) -> TenantId {
        self.core().id
    }

    /// The tenant's current counters.
    pub fn stats(&self) -> TenantStats {
        self.core().stats()
    }

    /// Has the tenant used more than its limit? Scopes only apply a soft cap, so the application
    /// should check this before admitting new work for the tenant.
    pub fn is_over_budget(&self) -> bool {
        self.core().live_bytes() > self.core().limit()
    }

    /// Run `f` with this tenant as the current tenant of this thread: plain allocations inside
    /// (`Vec`, `String`, `HashMap`, ...) go to this tenant, when the
    /// [`RoutingAllocator`](crate::RoutingAllocator) is the global allocator. Scopes can nest.
    pub fn scope<R>(&self, f: impl FnOnce() -> R) -> R {
        scope::run_in_scope(self.core(), f)
    }

    /// Does this tenant own the block `ptr` points into?
    pub fn owns<T: ?Sized>(&self, ptr: *const T) -> bool {
        self.core().owns(ptr.cast())
    }

    /// Give this tenant's unused memory back to the OS (or to the pool), for example after it
    /// freed a lot. mimalloc also does this by itself over time.
    pub fn collect(&self) {
        self.core().collect();
    }

    /// mimalloc's own statistics for the tenant's main heap, as JSON.
    pub fn heap_stats_json(&self) -> Option<String> {
        scope::untracked(|| {
            self.core()
                .main_heap()
                .stats_json()
                .map(|s| s.as_str().to_owned())
        })
    }

    /// Number of handles to this tenant (including the registry's and active scopes').
    pub(crate) fn handle_count(&self) -> usize {
        Arc::strong_count(&self.0)
    }
}

impl std::fmt::Debug for TenantAlloc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantAlloc")
            .field("id", &self.id())
            .field("stats", &self.stats())
            .finish()
    }
}

unsafe impl Allocator for TenantAlloc {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.core().allocate(layout, false, CapMode::Hard)
    }

    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.core().allocate(layout, true, CapMode::Hard)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        unsafe { self.core().deallocate(ptr, layout) }
    }

    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old: Layout,
        new: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        unsafe { self.core().resize(ptr, old, new, false, CapMode::Hard) }
    }

    unsafe fn grow_zeroed(
        &self,
        ptr: NonNull<u8>,
        old: Layout,
        new: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        unsafe { self.core().resize(ptr, old, new, true, CapMode::Hard) }
    }

    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old: Layout,
        new: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        unsafe { self.core().resize(ptr, old, new, false, CapMode::Hard) }
    }
}

/// Like `Box::new_in`, but returns an error instead of aborting when the allocator fails
/// (`Box::try_new_in` is not stable yet).
pub fn try_box_in<T, A: Allocator>(value: T, alloc: A) -> Result<Box<T, A>, AllocError> {
    let block = alloc.allocate(Layout::new::<T>())?.cast::<T>();
    unsafe {
        block.as_ptr().write(value);
        Ok(Box::from_raw_in(block.as_ptr(), alloc))
    }
}
