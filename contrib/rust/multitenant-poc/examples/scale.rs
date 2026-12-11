//! T6: what do many tenants cost? Creation time, memory per tenant, and memory and time for the
//! first use of every tenant on every thread (the worst case: any thread may serve any tenant).
//!
//! cargo run --release -p mimalloc-multitenant-poc --example scale -- <tenants> <threads> <pool GiB, 0 = none>
//!
//! Linux only (reads RSS from /proc).

use mimalloc_multitenant_poc::{
    PoolConfig, PoolFullPolicy, RegistryConfig, RoutingAllocator, TenantAlloc, TenantConfig,
    TenantRegistry,
};
use std::alloc::{Allocator, Layout};
use std::ptr::NonNull;
use std::time::Instant;

#[global_allocator]
static GLOBAL: RoutingAllocator = RoutingAllocator;

const MIB: f64 = (1 << 20) as f64;
/// Each (thread, tenant) pair allocates one block of each size: four different size classes.
const SIZES: [usize; 4] = [32, 256, 2048, 16384];

/// Resident memory of this process in MiB.
fn rss_mib() -> f64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
    let pages: f64 = statm.split_whitespace().nth(1).unwrap().parse().unwrap();
    pages * 4096.0 / MIB
}

fn main() {
    let arg = |i: usize, default: usize| {
        std::env::args()
            .nth(i)
            .map_or(default, |a| a.parse().expect("arguments are numbers"))
    };
    let (tenant_count, thread_count, pool_gib) = (arg(1, 1000), arg(2, 32), arg(3, 0));

    let pool = (pool_gib > 0).then_some(PoolConfig {
        size: pool_gib << 30,
        commit: false,
        when_full: PoolFullPolicy::Spill,
    });
    let registry = TenantRegistry::new(RegistryConfig { pool }).unwrap();
    let base = rss_mib();

    let start = Instant::now();
    let tenants: Vec<TenantAlloc> = (0..tenant_count as u64)
        .map(|id| registry.add_tenant(id, TenantConfig::UNLIMITED).unwrap())
        .collect();
    let create_time = start.elapsed();
    let after_create = rss_mib();

    let start = Instant::now();
    let blocks: Vec<Vec<(usize, usize, Layout)>> = std::thread::scope(|s| {
        let threads: Vec<_> = (0..thread_count)
            .map(|_| {
                s.spawn(|| {
                    let mut mine = Vec::with_capacity(tenant_count * SIZES.len());
                    for (index, tenant) in tenants.iter().enumerate() {
                        for size in SIZES {
                            let layout = Layout::from_size_align(size, 8).unwrap();
                            let block = tenant.allocate(layout).expect("allocation failed");
                            mine.push((index, block.as_ptr() as *mut u8 as usize, layout));
                        }
                    }
                    mine
                })
            })
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let first_use_time = start.elapsed();
    let after_first_use = rss_mib();
    let live_mib = (thread_count * tenant_count * SIZES.iter().sum::<usize>()) as f64 / MIB;
    let spilled_mib = registry
        .snapshot()
        .iter()
        .map(|(_, s)| s.spilled_bytes)
        .sum::<usize>() as f64
        / MIB;

    let start = Instant::now();
    for (index, block, layout) in blocks.into_iter().flatten() {
        let block = NonNull::new(block as *mut u8).unwrap();
        unsafe { tenants[index].deallocate(block, layout) };
    }
    let free_time = start.elapsed();
    for tenant in &tenants {
        tenant.collect();
    }
    let after_free = rss_mib();

    let start = Instant::now();
    drop(tenants);
    for id in 0..tenant_count as u64 {
        registry.remove(id).unwrap();
    }
    let remove_time = start.elapsed();
    mimalloc::collect(true);
    let after_remove = rss_mib();

    let pairs = (tenant_count * thread_count) as f64;
    println!(
        "pool {pool:>6} | {tenant_count:>5} tenants x {thread_count:>2} threads\n\
         \x20 create tenants     {create:>8.1} ms   {per_tenant:>6.1} KiB RSS per tenant\n\
         \x20 first use          {first_use:>8.0} ms   {per_start_us:>6.0} us for one thread to start using one tenant\n\
         \x20 RSS after use     +{grow:>8.1} MiB for {live_mib:.1} MiB live = {per_pair:.1} KiB overhead per (thread, tenant)\n\
         \x20 spilled            {spilled_mib:>8.1} MiB\n\
         \x20 free everything    {free:>8.0} ms   RSS after free + collect: +{after:.1} MiB\n\
         \x20 remove tenants     {remove:>8.1} ms   RSS after remove: +{after_remove:.1} MiB",
        pool = if pool_gib > 0 { format!("{pool_gib}GiB") } else { "none".into() },
        create = create_time.as_secs_f64() * 1e3,
        per_tenant = (after_create - base) * 1024.0 / tenant_count as f64,
        first_use = first_use_time.as_secs_f64() * 1e3,
        // Each thread starts using every tenant, one after the other.
        per_start_us = first_use_time.as_secs_f64() * 1e6 / tenant_count as f64,
        grow = after_first_use - after_create,
        per_pair = (after_first_use - after_create - live_mib) * 1024.0 / pairs,
        free = free_time.as_secs_f64() * 1e3,
        after = after_free - base,
        remove = remove_time.as_secs_f64() * 1e3,
        after_remove = after_remove - base,
    );
}
