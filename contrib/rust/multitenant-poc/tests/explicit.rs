//! Tests for explicit `TenantAlloc` handles (no routing global allocator in this binary).

use mimalloc::Arena;
use mimalloc_multitenant_poc::{
    try_box_in, PoolConfig, PoolFullPolicy, RegistryConfig, RegistryError, TenantAlloc,
    TenantConfig, TenantRegistry,
};
use std::alloc::{Allocator, Layout};

const KIB: usize = 1 << 10;
const MIB: usize = 1 << 20;

fn registry_without_pool() -> TenantRegistry {
    TenantRegistry::new(RegistryConfig::default()).unwrap()
}

fn registry_with_pool(size: usize, when_full: PoolFullPolicy) -> TenantRegistry {
    let pool = PoolConfig {
        size,
        commit: false,
        when_full,
    };
    TenantRegistry::new(RegistryConfig { pool: Some(pool) }).unwrap()
}

fn limited(limit_bytes: usize) -> TenantConfig {
    TenantConfig { limit_bytes }
}

/// A vector of `len` bytes of `fill`, charged to `tenant`; panics if the tenant refuses.
fn filled(tenant: &TenantAlloc, len: usize, fill: u8) -> Vec<u8, TenantAlloc> {
    let mut v = Vec::new_in(tenant.clone());
    v.try_reserve_exact(len).expect("allocation refused");
    v.resize(len, fill);
    v
}

/// T3: going over a hard cap returns an error (never aborts) and doesn't affect other tenants.
#[test]
fn hard_cap_refuses_without_affecting_others() {
    let registry = registry_without_pool();
    let small = registry.add_tenant(1, limited(MIB)).unwrap();
    let big = registry.add_tenant(2, TenantConfig::UNLIMITED).unwrap();

    let mut v = filled(&small, 1000 * KIB, 7);
    assert_eq!(small.stats().live_bytes, 1000 * KIB);
    // Growing past the 1 MiB limit is refused, and the vector is left as it was.
    assert!(v.try_reserve_exact(600 * KIB).is_err());
    assert_eq!(v.len(), 1000 * KIB);
    assert!(v.iter().all(|&b| b == 7));
    // So is a fresh allocation, also through the fallible Box helper.
    assert!(try_box_in([0u8; 32 * 1024], small.clone()).is_err());

    let stats = small.stats();
    assert_eq!(stats.live_bytes, 1000 * KIB);
    assert_eq!(stats.rejected, 2);
    assert!(stats.peak_bytes <= MIB);

    let other = filled(&big, 4 * MIB, 1);
    assert_eq!(big.stats().live_bytes, 4 * MIB);
    assert_eq!(big.stats().rejected, 0);

    drop((v, other));
    assert_eq!(small.stats().live_bytes, 0);
    assert_eq!(big.stats().live_bytes, 0);
}

/// Budget handed out to busy threads but not used is taken back before refusing: a hard cap only
/// refuses when the tenant is really full.
#[test]
fn hard_cap_uses_budget_left_unused_by_other_threads() {
    let registry = registry_without_pool();
    let tenant = registry.add_tenant(1, limited(MIB)).unwrap();

    // Many threads allocate and free small buffers; each keeps some unused budget afterwards.
    std::thread::scope(|s| {
        for _ in 0..32 {
            s.spawn(|| {
                for _ in 0..100 {
                    drop(filled(&tenant, 1000, 1));
                }
            });
        }
    });
    assert_eq!(tenant.stats().live_bytes, 0);

    // Almost the whole limit in one go still fits.
    let big = filled(&tenant, MIB - 100, 2);
    assert_eq!(tenant.stats().rejected, 0);
    let mut over: Vec<u8, _> = Vec::new_in(&tenant);
    assert!(over.try_reserve_exact(200).is_err());
    drop(big);
    assert_eq!(tenant.stats().live_bytes, 0);
}

/// A block keeps its tenant while it is moved to, grown on, and freed on other threads.
#[test]
fn blocks_stay_with_their_tenant_across_threads() {
    let registry = registry_without_pool();
    let x = registry.add_tenant(1, TenantConfig::UNLIMITED).unwrap();
    let y = registry.add_tenant(2, TenantConfig::UNLIMITED).unwrap();

    let v = std::thread::spawn({
        let x = x.clone();
        move || filled(&x, 100 * KIB, 3)
    })
    .join()
    .unwrap();
    assert!(x.owns(v.as_ptr()) && !y.owns(v.as_ptr()));

    // Grown on another thread, which is also allocating for tenant Y.
    let (v, w) = std::thread::spawn({
        let y = y.clone();
        move || {
            let mut v = v;
            v.try_reserve_exact(MIB).unwrap();
            v.resize(v.len() + MIB, 3);
            (v, filled(&y, 50 * KIB, 4))
        }
    })
    .join()
    .unwrap();
    assert!(x.owns(v.as_ptr()));
    assert!(v.iter().all(|&b| b == 3));
    assert_eq!(x.stats().live_bytes, v.capacity());
    assert_eq!(y.stats().live_bytes, 50 * KIB);

    // Freed on a third thread.
    std::thread::spawn(move || drop((v, w))).join().unwrap();
    assert_eq!(x.stats().live_bytes, 0);
    assert_eq!(y.stats().live_bytes, 0);
}

/// T4: a full pool spills to regular memory, data survives a move across the boundary, and freed
/// pool space is used again.
#[test]
fn pool_spills_when_full_and_is_reused_after_free() {
    let pool_size = 64 * MIB;
    let registry = registry_with_pool(pool_size, PoolFullPolicy::Spill);
    let pool = registry.pool().unwrap();
    let tenant = registry.add_tenant(1, TenantConfig::UNLIMITED).unwrap();

    let page = 256 * KIB;
    let pages: Vec<_> = (0..(96 * MIB / page))
        .map(|i| filled(&tenant, page, i as u8))
        .collect();
    let in_pool = pages.iter().filter(|p| pool.contains(p.as_ptr())).count();
    let stats = tenant.stats();
    assert!(in_pool > 0 && in_pool < pages.len(), "in pool: {in_pool}");
    assert_eq!(stats.live_bytes, 96 * MIB);
    assert_eq!(stats.spilled_bytes, (pages.len() - in_pool) * page);
    assert_eq!(stats.failed, 0);

    // Grow one vector from 1 KiB to 16 MiB: the pool can't hold it, so it moves out, data intact.
    let mut grower = filled(&tenant, KIB, 0xAB);
    while grower.capacity() < 16 * MIB {
        grower.try_reserve_exact(grower.capacity()).unwrap();
    }
    assert!(grower.iter().all(|&b| b == 0xAB));
    assert!(!pool.contains(grower.as_ptr()));

    // Free most pool pages: new allocations land in the pool again.
    let mut pages = pages;
    pages.retain(|p| !pool.contains(p.as_ptr()));
    let again: Vec<_> = (0..40).map(|_| filled(&tenant, page, 1)).collect();
    let back_in_pool = again.iter().filter(|p| pool.contains(p.as_ptr())).count();
    assert_eq!(back_in_pool, again.len());

    let spilled_pages = pages.len() * page;
    assert_eq!(
        tenant.stats().spilled_bytes,
        spilled_pages + grower.capacity()
    );

    drop((pages, grower, again));
    let stats = tenant.stats();
    assert_eq!((stats.live_bytes, stats.spilled_bytes), (0, 0));
}

/// With `PoolFullPolicy::Fail`, a full pool is an error the caller can handle.
#[test]
fn full_pool_with_fail_policy_returns_errors() {
    let registry = registry_with_pool(Arena::min_size(), PoolFullPolicy::Fail);
    let tenant = registry.add_tenant(1, TenantConfig::UNLIMITED).unwrap();

    let mut pages = Vec::new();
    loop {
        let mut v: Vec<u8, _> = Vec::new_in(tenant.clone());
        if v.try_reserve_exact(MIB).is_err() {
            break;
        }
        pages.push(v);
        assert!(pages.len() < 1000, "the pool never filled up");
    }
    let stats = tenant.stats();
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.spilled_bytes, 0);
    assert_eq!(stats.live_bytes, pages.len() * MIB);

    pages.pop();
    let mut one_more: Vec<u8, _> = Vec::new_in(tenant.clone());
    assert!(one_more.try_reserve_exact(MIB).is_ok());
    drop(one_more);
    drop(pages);
    assert_eq!(tenant.stats().live_bytes, 0);
}

/// Growing with zeroes, shrinking, large alignment, and zero-sized allocations.
#[test]
fn resize_keeps_data_alignment_and_zeroes() {
    let registry = registry_without_pool();
    let tenant = registry.add_tenant(1, limited(16 * MIB)).unwrap();

    unsafe {
        let small = Layout::from_size_align(100, 4096).unwrap();
        let large = Layout::from_size_align(3 * MIB, 4096).unwrap();
        let block = tenant.allocate(small).unwrap().cast::<u8>();
        block.as_ptr().write_bytes(9, 100);

        let grown = tenant
            .grow_zeroed(block, small, large)
            .unwrap()
            .cast::<u8>();
        assert_eq!(grown.as_ptr() as usize % 4096, 0);
        let bytes = std::slice::from_raw_parts(grown.as_ptr(), large.size());
        assert!(bytes[..100].iter().all(|&b| b == 9));
        assert!(bytes[100..].iter().all(|&b| b == 0));
        assert_eq!(tenant.stats().live_bytes, large.size());

        let shrunk = tenant.shrink(grown, large, small).unwrap().cast::<u8>();
        assert_eq!(shrunk.as_ptr() as usize % 4096, 0);
        assert!(std::slice::from_raw_parts(shrunk.as_ptr(), 100)
            .iter()
            .all(|&b| b == 9));
        assert_eq!(tenant.stats().live_bytes, 100);
        tenant.deallocate(shrunk, small);
    }

    let unit = try_box_in((), tenant.clone()).unwrap();
    let empty: Vec<u64, _> = Vec::with_capacity_in(0, tenant.clone());
    assert_eq!(tenant.stats().live_bytes, 0);
    drop((unit, empty));
    assert_eq!(tenant.stats().live_bytes, 0);
}

/// T8: a tenant can only be removed when nothing refers to it and it has no memory left.
#[test]
fn removal_is_refused_while_tenant_is_in_use() {
    let registry = registry_without_pool();
    let tenant = registry.add_tenant(7, TenantConfig::UNLIMITED).unwrap();
    assert_eq!(
        registry.add_tenant(7, TenantConfig::UNLIMITED).unwrap_err(),
        RegistryError::AlreadyExists(7)
    );

    let data = filled(&tenant, 10 * KIB, 1);
    drop(tenant);
    // `data` still holds a handle.
    assert!(matches!(
        registry.remove(7),
        Err(RegistryError::HandlesOutstanding { handles: 1 })
    ));
    drop(data);
    registry.remove(7).unwrap();
    assert_eq!(registry.remove(7), Err(RegistryError::NotFound(7)));
    assert!(registry.get(7).is_none());

    // The id can be used again.
    let again = registry.add_tenant(7, TenantConfig::UNLIMITED).unwrap();
    assert_eq!(again.stats().live_bytes, 0);
}

/// FR1: thousands of tenants can be created, used, and removed.
#[test]
fn thousands_of_tenants() {
    let registry = registry_without_pool();
    let count = 4000;
    for id in 0..count {
        registry.add_tenant(id, limited(MIB)).unwrap();
    }
    assert_eq!(registry.len(), count as usize);

    let data: Vec<_> = (0..count)
        .map(|id| filled(&registry.get(id).unwrap(), 1000, id as u8))
        .collect();
    let snapshot = registry.snapshot();
    assert_eq!(snapshot.len(), count as usize);
    assert!(snapshot.iter().all(|(_, s)| s.live_bytes == 1000));

    drop(data);
    for id in 0..count {
        registry.remove(id).unwrap();
    }
    assert!(registry.is_empty());
}
