//! The PoC: `RoutingAllocator` as the global allocator, and each way of allocating for a tenant.
//!
//! Compare with `global_mimalloc.rs` (plain mimalloc as the global allocator), which runs the same
//! workload under the same names.
//!
//! cargo bench -p mimalloc-multitenant-poc --bench tenant_alloc

mod common;

use common::{bench, churn, config, on_threads, thread_count, SIZES, THREADED_SIZES};
use criterion::{criterion_group, criterion_main, Criterion};
use mimalloc::Heap;
use mimalloc_multitenant_poc::{
    PoolConfig, PoolFullPolicy, RegistryConfig, RoutingAllocator, TenantAlloc, TenantConfig,
    TenantRegistry,
};
use std::alloc::Global;

#[global_allocator]
static GLOBAL: RoutingAllocator = RoutingAllocator;

/// A limit the benchmarks never reach: the cap is checked on every allocation but never hit.
const LIMIT: TenantConfig = TenantConfig {
    limit_bytes: 64 << 30,
};

fn single_thread(c: &mut Criterion) {
    let registry = TenantRegistry::new(RegistryConfig::default()).unwrap();
    let pooled_registry = TenantRegistry::new(RegistryConfig {
        pool: Some(PoolConfig {
            size: 4 << 30,
            commit: false,
            when_full: PoolFullPolicy::Spill,
        }),
    })
    .unwrap();
    let tenant = registry.add_tenant(0, LIMIT).unwrap();
    let pooled_tenant = pooled_registry.add_tenant(0, LIMIT).unwrap();
    let heap = Heap::new();

    let mut group = c.benchmark_group("single_thread");
    for (size, label) in SIZES {
        // A raw mimalloc heap with no accounting: is a heap as fast as the global allocator?
        bench(&mut group, "mimalloc_heap", label, 1, |ops| {
            on_threads(1, |_, start| churn(&heap, size, ops, start))
        });
        // `Vec::with_capacity_in(size, &tenant)`: accounting and a hard cap.
        bench(&mut group, "tenant_ref", label, 1, |ops| {
            on_threads(1, |_, start| churn(&tenant, size, ops, start))
        });
        // The same, with the tenant's heap inside a shared pool.
        bench(&mut group, "tenant_ref_pool", label, 1, |ops| {
            on_threads(1, |_, start| churn(&pooled_tenant, size, ops, start))
        });
        // A plain `Vec` inside `tenant.scope(..)`: routing, accounting, and a soft cap.
        bench(&mut group, "tenant_scope", label, 1, |ops| {
            on_threads(1, |_, start| {
                tenant.scope(|| churn(Global, size, ops, start))
            })
        });
        // A plain `Vec` outside any scope: what non-tenant code pays for the routing allocator.
        bench(&mut group, "routing_no_scope", label, 1, |ops| {
            on_threads(1, |_, start| churn(Global, size, ops, start))
        });
    }
    group.finish();

    for t in [&tenant, &pooled_tenant] {
        assert_eq!(t.stats().live_bytes, 0, "every buffer was freed");
    }
}

fn multi_thread(c: &mut Criterion) {
    let threads = thread_count();
    let registry = TenantRegistry::new(RegistryConfig::default()).unwrap();
    let tenants: Vec<TenantAlloc> = (0..threads as u64)
        .map(|id| registry.add_tenant(id, LIMIT).unwrap())
        .collect();
    let heaps: Vec<Heap> = (0..threads).map(|_| Heap::new()).collect();

    let mut group = c.benchmark_group(format!("threads_{threads}"));
    for (size, label) in THREADED_SIZES {
        // "own": every thread has its own tenant (or heap). "shared": all threads use the first one.
        for shared in [false, true] {
            let pick = |thread: usize| if shared { 0 } else { thread };
            let suffix = if shared { "shared" } else { "own" };
            bench(
                &mut group,
                &format!("mimalloc_heap_{suffix}"),
                label,
                threads,
                |ops| on_threads(threads, |t, start| churn(&heaps[pick(t)], size, ops, start)),
            );
            bench(
                &mut group,
                &format!("tenant_ref_{suffix}"),
                label,
                threads,
                |ops| {
                    on_threads(threads, |t, start| {
                        churn(&tenants[pick(t)], size, ops, start)
                    })
                },
            );
            bench(
                &mut group,
                &format!("tenant_scope_{suffix}"),
                label,
                threads,
                |ops| {
                    on_threads(threads, |t, start| {
                        tenants[pick(t)].scope(|| churn(Global, size, ops, start))
                    })
                },
            );
        }
        bench(&mut group, "routing_no_scope", label, threads, |ops| {
            on_threads(threads, |_, start| churn(Global, size, ops, start))
        });
    }
    group.finish();

    for t in &tenants {
        assert_eq!(t.stats().live_bytes, 0, "every buffer was freed");
    }
}

criterion_group! {
    name = benches;
    config = config();
    targets = single_thread, multi_thread
}
criterion_main!(benches);
