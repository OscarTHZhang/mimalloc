//! The "current tenant" of a thread, and the global allocator that routes plain allocations to it.

use crate::heap_index;
use crate::tenant::{CapMode, TenantCore};
use mimalloc::MiMalloc;
use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::ptr::{self, NonNull};

thread_local! {
    /// The tenant plain allocations on this thread are charged to; null means none.
    /// `const` and without a destructor, so reading it never allocates (it runs inside the allocator).
    static CURRENT: Cell<*const TenantCore> = const { Cell::new(ptr::null()) };
}

/// Restores the previous current tenant when dropped, also when the closure panics.
struct RestoreOnDrop(*const TenantCore);

impl Drop for RestoreOnDrop {
    fn drop(&mut self) {
        CURRENT.set(self.0);
    }
}

/// Run `f` with `tenant` as the current tenant. The caller keeps `tenant` alive for the call.
///
/// This is a closure rather than a guard object on purpose: a guard could be leaked or dropped out
/// of order, leaving a tenant "current" after it was freed.
pub(crate) fn run_in_scope<R>(tenant: &TenantCore, f: impl FnOnce() -> R) -> R {
    let _restore = RestoreOnDrop(CURRENT.replace(tenant));
    f()
}

/// Run `f` with no current tenant: its allocations are not charged to anyone. Use it for shared,
/// long-lived data made while serving a tenant (caches, connection state, registries).
pub fn untracked<R>(f: impl FnOnce() -> R) -> R {
    let _restore = RestoreOnDrop(CURRENT.replace(ptr::null()));
    f()
}

#[inline]
fn current_tenant() -> Option<&'static TenantCore> {
    // `try_with` fails only while the thread is being torn down; treat that as "no tenant".
    let tenant = CURRENT.try_with(Cell::get).unwrap_or(ptr::null());
    // Safety: a tenant is current only inside `run_in_scope`, which borrows it for the whole time.
    unsafe { tenant.as_ref() }
}

#[inline]
fn owner_of(block: *const u8) -> Option<&'static TenantCore> {
    // Safety: a tenant stays registered (and alive) while it has live blocks; see `Tenant::drop`.
    heap_index::owner_of_block(block).map(|core| unsafe { &*core })
}

/// A `#[global_allocator]` built on mimalloc that makes tenant scopes work.
///
/// - Allocating: charged to the thread's current tenant (soft cap), in that tenant's heap. With no
///   current tenant it is plain [`MiMalloc`].
/// - Freeing and resizing: always handled by the tenant that owns the block (found from the
///   pointer), whichever thread or scope this happens on. Blocks keep their tenant for life.
///
/// ```ignore
/// #[global_allocator]
/// static GLOBAL: mimalloc_multitenant_poc::RoutingAllocator = mimalloc_multitenant_poc::RoutingAllocator;
/// ```
pub struct RoutingAllocator;

unsafe impl GlobalAlloc for RoutingAllocator {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        match current_tenant() {
            Some(tenant) => block_ptr(tenant.allocate(layout, false, CapMode::Soft)),
            None => unsafe { MiMalloc.alloc(layout) },
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        match current_tenant() {
            Some(tenant) => block_ptr(tenant.allocate(layout, true, CapMode::Soft)),
            None => unsafe { MiMalloc.alloc_zeroed(layout) },
        }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        match owner_of(ptr) {
            Some(tenant) => unsafe { tenant.deallocate(NonNull::new_unchecked(ptr), layout) },
            None => unsafe { MiMalloc.dealloc(ptr, layout) },
        }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        match owner_of(ptr) {
            Some(tenant) => unsafe {
                let new = Layout::from_size_align_unchecked(new_size, layout.align());
                let ptr = NonNull::new_unchecked(ptr);
                block_ptr(tenant.resize(ptr, layout, new, false, CapMode::Soft))
            },
            // Not a tenant block. Our scopes never change mimalloc's default heap, so the block
            // is in the main heap and plain `mi_realloc` resizes it in place there.
            None => unsafe { MiMalloc.realloc(ptr, layout, new_size) },
        }
    }
}

fn block_ptr(block: Result<NonNull<[u8]>, std::alloc::AllocError>) -> *mut u8 {
    block.map_or(ptr::null_mut(), |b| b.as_ptr().cast())
}
