//! `TenantRegistry`: creates, finds, and removes tenants, and owns the optional shared pool.

use crate::alloc::{Tenant, TenantAlloc};
use crate::scope::untracked;
use crate::tenant::{CreateError, TenantCore, TenantId, TenantStats};
use mimalloc::{Arena, Heap, ReserveOptions};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

/// What to do when the shared pool has no room left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolFullPolicy {
    /// Fall back to regular mimalloc memory (tracked as `spilled_bytes`). Each tenant gets a second
    /// heap for this.
    Spill,
    /// Fail the allocation. Explicit handles return an error; allocations inside a scope abort the
    /// process (a global allocator cannot report errors), so prefer `Spill` with scopes.
    Fail,
}

/// A memory area reserved up front and shared by all tenants.
#[derive(Clone, Copy, Debug)]
pub struct PoolConfig {
    /// Size in bytes (at least `Arena::min_size()`, 32 MiB). The arena is never given back to the OS.
    pub size: usize,
    /// Commit all of it immediately instead of on first use.
    pub commit: bool,
    pub when_full: PoolFullPolicy,
}

/// How to set up a [`TenantRegistry`].
#[derive(Clone, Copy, Debug, Default)]
pub struct RegistryConfig {
    /// `None`: every tenant gets a normal mimalloc heap (memory comes from the OS as needed).
    pub pool: Option<PoolConfig>,
}

/// Settings for one tenant.
#[derive(Clone, Copy, Debug)]
pub struct TenantConfig {
    /// Memory limit in bytes: hard for explicit handles, soft for scopes.
    pub limit_bytes: usize,
}

impl TenantConfig {
    pub const UNLIMITED: TenantConfig = TenantConfig {
        limit_bytes: usize::MAX,
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryError {
    /// The shared pool could not be reserved.
    PoolReserveFailed,
    AlreadyExists(TenantId),
    NotFound(TenantId),
    /// mimalloc could not create another heap (it allows about 64,500 per process).
    HeapCreationFailed,
    /// The internal heap index is full.
    TooManyTenants,
    /// The tenant still has memory allocated, so its heaps can't be deleted yet.
    StillInUse {
        live_bytes: usize,
    },
    /// Someone still holds a handle to the tenant (a `TenantAlloc` clone, or a collection using it).
    HandlesOutstanding {
        handles: usize,
    },
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

impl std::error::Error for RegistryError {}

/// The set of tenants on this node.
///
/// Dropping the registry drops its handles; tenants that still have live memory are then kept
/// alive (leaked) so that their blocks can still be freed safely.
pub struct TenantRegistry {
    pool: Option<(Arena, PoolFullPolicy)>,
    tenants: RwLock<HashMap<TenantId, TenantAlloc>>,
}

impl TenantRegistry {
    pub fn new(config: RegistryConfig) -> Result<Self, RegistryError> {
        let pool = match config.pool {
            None => None,
            Some(pool) => {
                let options = ReserveOptions {
                    exclusive: true,
                    commit: pool.commit,
                    allow_large_pages: false,
                };
                let arena = Arena::reserve_from_os(pool.size, options)
                    .ok_or(RegistryError::PoolReserveFailed)?;
                Some((arena, pool.when_full))
            }
        };
        Ok(TenantRegistry {
            pool,
            tenants: RwLock::new(HashMap::new()),
        })
    }

    /// The shared pool, if any.
    pub fn pool(&self) -> Option<Arena> {
        self.pool.map(|(arena, _)| arena)
    }

    /// Create a tenant and return a handle to it.
    pub fn add_tenant(
        &self,
        id: TenantId,
        config: TenantConfig,
    ) -> Result<TenantAlloc, RegistryError> {
        untracked(|| {
            let mut tenants = self.tenants.write().unwrap_or_else(|e| e.into_inner());
            if tenants.contains_key(&id) {
                return Err(RegistryError::AlreadyExists(id));
            }
            let (main_heap, spill_heap) = match self.pool {
                None => (Heap::try_new(), None),
                Some((arena, PoolFullPolicy::Fail)) => (Heap::try_new_in_arena(arena), None),
                Some((arena, PoolFullPolicy::Spill)) => {
                    let spill = Heap::try_new().ok_or(RegistryError::HeapCreationFailed)?;
                    (Heap::try_new_in_arena(arena), Some(spill))
                }
            };
            let tenant = TenantCore::new(id, config.limit_bytes, main_heap, spill_heap)
                .and_then(Tenant::new)
                .map_err(|e| match e {
                    CreateError::HeapCreationFailed => RegistryError::HeapCreationFailed,
                    CreateError::TooManyHeaps => RegistryError::TooManyTenants,
                })?;
            let handle = TenantAlloc(Arc::new(tenant));
            tenants.insert(id, handle.clone());
            Ok(handle)
        })
    }

    /// A handle to the tenant with this id.
    pub fn get(&self, id: TenantId) -> Option<TenantAlloc> {
        let tenants = self.tenants.read().unwrap_or_else(|e| e.into_inner());
        tenants.get(&id).cloned()
    }

    /// Remove a tenant and delete its heaps. Refused while it still has memory or other handles,
    /// because deleting a heap with live blocks would silently move them to the main heap.
    pub fn remove(&self, id: TenantId) -> Result<(), RegistryError> {
        untracked(|| {
            let mut tenants = self.tenants.write().unwrap_or_else(|e| e.into_inner());
            let tenant = tenants.get(&id).ok_or(RegistryError::NotFound(id))?;
            // Holding the write lock, nobody can get a new handle, so these checks stay true.
            let handles = tenant.handle_count();
            if handles > 1 {
                return Err(RegistryError::HandlesOutstanding {
                    handles: handles - 1,
                });
            }
            let live_bytes = tenant.stats().live_bytes;
            if live_bytes > 0 {
                return Err(RegistryError::StillInUse { live_bytes });
            }
            tenants.remove(&id);
            Ok(())
        })
    }

    /// Number of tenants.
    pub fn len(&self) -> usize {
        self.tenants.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The counters of every tenant, sorted by id.
    pub fn snapshot(&self) -> Vec<(TenantId, TenantStats)> {
        untracked(|| {
            let tenants = self.tenants.read().unwrap_or_else(|e| e.into_inner());
            let mut all: Vec<_> = tenants.iter().map(|(id, t)| (*id, t.stats())).collect();
            all.sort_unstable_by_key(|(id, _)| *id);
            all
        })
    }
}

impl Drop for TenantRegistry {
    fn drop(&mut self) {
        untracked(|| {
            self.tenants
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .clear()
        });
    }
}
