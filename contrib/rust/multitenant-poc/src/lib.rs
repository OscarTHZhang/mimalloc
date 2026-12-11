//! Proof of concept: per-tenant memory on mimalloc heaps, with per-tenant accounting and caps.
//!
//! See `README.md` for the design, results and conclusions, and `REQUIREMENTS.md` for the goals.
//!
//! Two ways to charge memory to a tenant, which can be mixed freely:
//!
//! - **Explicit handle**: [`TenantAlloc`] implements [`std::alloc::Allocator`]
//!   (`Vec::new_in(tenant.clone())`). Hard cap: going over the limit returns an error.
//! - **Scope**: inside `tenant.scope(|| ...)`, plain allocations (`Vec`, `String`, `HashMap`, ...) go
//!   to the tenant, if [`RoutingAllocator`] is the `#[global_allocator]`. Soft cap: check
//!   [`TenantAlloc::is_over_budget`] before admitting work.
//!
//! Either way, a block belongs to the tenant that allocated it until it is freed, whichever thread
//! moves, grows, or frees it.

mod alloc;
mod budget;
mod heap_index;
mod registry;
mod scope;
mod tenant;

pub use alloc::{try_box_in, TenantAlloc};
pub use registry::{
    PoolConfig, PoolFullPolicy, RegistryConfig, RegistryError, TenantConfig, TenantRegistry,
};
pub use scope::{untracked, RoutingAllocator};
pub use tenant::{TenantId, TenantStats};

/// The most heaps the PoC can track; each tenant uses one heap, or two with a spilling pool.
/// mimalloc itself allows about 64,500 live heaps per process.
pub const MAX_HEAPS: usize = heap_index::MAX_HEAPS;
