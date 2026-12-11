//! Tests for tenant scopes: plain std types, with `RoutingAllocator` as the global allocator.
//!
//! Nothing inside a scope may print or touch other lazily created globals: that memory would be
//! charged to the tenant.

use mimalloc_multitenant_poc::{
    untracked, PoolConfig, PoolFullPolicy, RegistryConfig, RoutingAllocator, TenantAlloc,
    TenantConfig, TenantRegistry,
};
use std::collections::HashMap;

#[global_allocator]
static GLOBAL: RoutingAllocator = RoutingAllocator;

const KIB: usize = 1 << 10;
const MIB: usize = 1 << 20;

/// A registry without a pool and tenants 1..=count, all unlimited.
fn tenants(count: u64) -> (TenantRegistry, Vec<TenantAlloc>) {
    let registry = TenantRegistry::new(RegistryConfig::default()).unwrap();
    let handles = (1..=count)
        .map(|id| registry.add_tenant(id, TenantConfig::UNLIMITED).unwrap())
        .collect();
    (registry, handles)
}

fn live(tenant: &TenantAlloc) -> usize {
    tenant.stats().live_bytes
}

/// T1: thread A serves X and Y, thread B serves Y and Z, with plain std types. Everything lands in
/// the right tenant, and freeing it all on another thread brings every count back to zero.
#[test]
fn threads_serving_several_tenants() {
    let (_registry, t) = tenants(3);
    let (x, y, z) = (t[0].clone(), t[1].clone(), t[2].clone());

    let thread_a = std::thread::spawn({
        let (x, y) = (x.clone(), y.clone());
        move || {
            let rows: Vec<String> =
                x.scope(|| (0..1000).map(|i| format!("row-{i:0>60}")).collect());
            let index: HashMap<u64, Vec<u8>> =
                y.scope(|| (0..64).map(|i| (i, vec![0; 4096])).collect());
            (rows, index)
        }
    });
    let thread_b = std::thread::spawn({
        let (y, z) = (y.clone(), z.clone());
        move || (y.scope(|| vec![1u8; MIB]), z.scope(|| vec![2u8; 3 * MIB]))
    });
    let (rows, index) = thread_a.join().unwrap();
    let (y_buffer, z_buffer) = thread_b.join().unwrap();

    assert!(x.owns(rows.as_ptr()) && x.owns(rows[999].as_ptr()));
    assert!(y.owns(index[&3].as_ptr()) && y.owns(y_buffer.as_ptr()));
    assert!(z.owns(z_buffer.as_ptr()));
    assert!(live(&x) >= 1000 * 64);
    assert!(live(&y) >= 64 * 4096 + MIB);
    assert_eq!(live(&z), 3 * MIB);

    std::thread::spawn(move || drop((rows, index, y_buffer, z_buffer)))
        .join()
        .unwrap();
    assert_eq!((live(&x), live(&y), live(&z)), (0, 0, 0));
}

/// T2: growing X's buffer inside Z's scope, on another thread, keeps it in X and charged to X.
#[test]
fn growing_in_another_tenants_scope_keeps_the_owner() {
    let (_registry, t) = tenants(2);
    let (x, z) = (t[0].clone(), t[1].clone());

    let mut buffer: Vec<u8> = x.scope(|| vec![5; 64 * KIB]);
    let buffer = std::thread::spawn({
        let z = z.clone();
        move || {
            z.scope(|| buffer.resize(4 * MIB, 5));
            buffer
        }
    })
    .join()
    .unwrap();

    assert!(x.owns(buffer.as_ptr()));
    assert!(buffer.iter().all(|&b| b == 5));
    assert_eq!(live(&x), buffer.capacity());
    assert_eq!(live(&z), 0);
    drop(buffer);
    assert_eq!(live(&x), 0);
}

/// Scopes nest, `untracked` opts out, and the previous tenant comes back even after a panic.
#[test]
fn scopes_nest_and_restore() {
    let (_registry, t) = tenants(2);
    let (x, y) = (t[0].clone(), t[1].clone());

    let (in_x, in_y, in_x_again, shared) = x.scope(|| {
        let in_x = vec![0u8; 1000];
        let in_y = y.scope(|| vec![0u8; 2000]);
        let in_x_again = vec![0u8; 3000];
        let shared = untracked(|| vec![0u8; 4000]);
        (in_x, in_y, in_x_again, shared)
    });
    assert_eq!(live(&x), 4000);
    assert_eq!(live(&y), 2000);
    assert!(!x.owns(shared.as_ptr()) && !y.owns(shared.as_ptr()));

    drop((in_x, in_y, in_x_again, shared));
    assert_eq!((live(&x), live(&y)), (0, 0));

    // The panic hook runs inside the scope, so whatever it allocates and keeps (here: the panic
    // message in the test harness's captured output) is charged to Y. Only check the restore.
    let caught = std::panic::catch_unwind(|| x.scope(|| y.scope(|| panic!("boom"))));
    assert!(caught.is_err());
    let after_panic: Vec<u8> = Vec::with_capacity(100);
    assert!(!x.owns(after_panic.as_ptr()) && !y.owns(after_panic.as_ptr()));
}

/// Scopes only have a soft cap: allocation succeeds, and `is_over_budget` tells the application.
#[test]
fn scope_limit_is_soft() {
    let registry = TenantRegistry::new(RegistryConfig::default()).unwrap();
    let tenant = registry
        .add_tenant(1, TenantConfig { limit_bytes: MIB })
        .unwrap();

    let small = tenant.scope(|| vec![0u8; MIB / 2]);
    assert!(!tenant.is_over_budget());
    let big = tenant.scope(|| vec![0u8; MIB]);
    assert!(tenant.is_over_budget());
    assert_eq!(tenant.stats().rejected, 0);
    assert_eq!(tenant.stats().peak_bytes, MIB / 2 + MIB);

    drop((small, big));
    assert!(!tenant.is_over_budget());
}

/// A non-tenant block resized inside a scope stays a non-tenant block.
#[test]
fn non_tenant_block_resized_in_scope_stays_untracked() {
    let (_registry, t) = tenants(1);
    let mut plain = vec![1u8; 1000];
    t[0].scope(|| plain.resize(2 * MIB, 1));
    assert!(!t[0].owns(plain.as_ptr()));
    assert_eq!(live(&t[0]), 0);
}

/// Explicit handles and scopes can be mixed for one tenant; both count toward the same total.
#[test]
fn explicit_and_scoped_memory_share_one_count() {
    let (_registry, t) = tenants(1);
    let tenant = &t[0];
    let mut explicit: Vec<u8, TenantAlloc> = Vec::new_in(tenant.clone());
    explicit.try_reserve_exact(10 * KIB).unwrap();
    let scoped = tenant.scope(|| vec![0u8; 20 * KIB]);
    assert_eq!(live(tenant), 30 * KIB);
    drop((explicit, scoped));
    assert_eq!(live(tenant), 0);
}

/// Scope allocations spill out of a full pool, and the spill is tracked.
#[test]
fn scope_allocations_spill_from_a_full_pool() {
    let pool = PoolConfig {
        size: 32 * MIB,
        commit: false,
        when_full: PoolFullPolicy::Spill,
    };
    let registry = TenantRegistry::new(RegistryConfig { pool: Some(pool) }).unwrap();
    let tenant = registry.add_tenant(1, TenantConfig::UNLIMITED).unwrap();

    let mut pages: Vec<Vec<u8>> = Vec::with_capacity(256);
    for _ in 0..256 {
        pages.push(tenant.scope(|| vec![3u8; 256 * KIB]));
    }
    let stats = tenant.stats();
    assert_eq!(stats.live_bytes, 64 * MIB);
    assert!(stats.spilled_bytes > 0 && stats.spilled_bytes < 64 * MIB);

    drop(pages);
    let stats = tenant.stats();
    assert_eq!((stats.live_bytes, stats.spilled_bytes), (0, 0));
}

/// Dropping every handle (and the registry) while scope-made blocks are alive is safe: the tenant
/// is kept so the blocks can still be freed later.
#[test]
fn blocks_outlive_their_registry() {
    let registry = TenantRegistry::new(RegistryConfig::default()).unwrap();
    let tenant = registry.add_tenant(1, TenantConfig::UNLIMITED).unwrap();
    let mut survivor = tenant.scope(|| vec![9u8; 100 * KIB]);
    drop(tenant);
    drop(registry);

    survivor.resize(MIB, 9);
    assert!(survivor.iter().all(|&b| b == 9));
    drop(survivor);
}
