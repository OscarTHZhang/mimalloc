//! T7: how much does per-tenant accounting cost on the allocation fast path?
//!
//! Every thread repeatedly replaces one of 256 live buffers with a new one of a random small size
//! (16..1024 bytes): one allocation + one free per operation.
//!
//! cargo run --release -p mimalloc-multitenant-poc --example throughput

use mimalloc::{Heap, MiMalloc};
use mimalloc_multitenant_poc::{RegistryConfig, RoutingAllocator, TenantConfig, TenantRegistry};
use std::alloc::{Allocator, Global};
use std::time::Instant;

#[global_allocator]
static GLOBAL: RoutingAllocator = RoutingAllocator;

const OPS_PER_THREAD: usize = 2_000_000;
const LIVE_BUFFERS: usize = 256;

/// The measured loop. Returns a checksum so the work can't be optimized away.
fn churn<A: Allocator + Clone>(alloc: A, seed: u64) -> usize {
    let mut live: Vec<Option<Vec<u8, A>>> = (0..LIVE_BUFFERS).map(|_| None).collect();
    let mut random = seed | 1;
    let mut checksum = 0;
    for i in 0..OPS_PER_THREAD {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let size = 16 + (random % 1008) as usize;
        let mut buffer = Vec::with_capacity_in(size, alloc.clone());
        buffer.push(i as u8);
        checksum += buffer.capacity();
        live[i % LIVE_BUFFERS] = Some(buffer);
    }
    checksum
}

#[derive(Clone, Copy, Debug)]
enum Way {
    /// `Vec::new_in(MiMalloc)`: plain mimalloc, the baseline.
    MiMalloc,
    /// `Vec::new_in(&heap)`: a first-class mimalloc heap, no accounting.
    HeapRef,
    /// `Vec::new_in(tenant.clone())`: explicit handle with accounting and a hard cap.
    TenantAlloc,
    /// `Vec::new_in(&tenant)`: the same, without cloning the handle for every buffer.
    TenantAllocRef,
    /// Plain `Vec` inside `tenant.scope(..)`: routing allocator, accounting, soft cap.
    Scope,
    /// Plain `Vec` with no scope: what every non-tenant allocation pays for the routing allocator.
    RoutingNoScope,
}

/// Million operations per second over all threads.
fn measure(way: Way, threads: usize, distinct_tenants: bool) -> f64 {
    let registry = TenantRegistry::new(RegistryConfig::default()).unwrap();
    let tenants: Vec<_> = (0..threads as u64)
        .map(|id| registry.add_tenant(id, TenantConfig::UNLIMITED).unwrap())
        .collect();
    let heaps: Vec<Heap> = (0..threads).map(|_| Heap::new()).collect();
    let pick = |thread: usize| if distinct_tenants { thread } else { 0 };

    let start = Instant::now();
    let checksum: usize = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|t| {
                let (tenant, heap) = (&tenants[pick(t)], &heaps[pick(t)]);
                s.spawn(move || match way {
                    Way::MiMalloc => churn(MiMalloc, t as u64),
                    Way::HeapRef => churn(heap, t as u64),
                    Way::TenantAlloc => churn(tenant.clone(), t as u64),
                    Way::TenantAllocRef => churn(tenant, t as u64),
                    Way::Scope => tenant.scope(|| churn(Global, t as u64)),
                    Way::RoutingNoScope => churn(Global, t as u64),
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join().unwrap()).sum()
    });
    let elapsed = start.elapsed().as_secs_f64();
    assert!(checksum > 0);
    for t in &tenants {
        assert_eq!(t.stats().live_bytes, 0);
    }
    (threads * OPS_PER_THREAD) as f64 / elapsed / 1e6
}

fn main() {
    let ways = [
        Way::MiMalloc,
        Way::HeapRef,
        Way::TenantAlloc,
        Way::TenantAllocRef,
        Way::Scope,
        Way::RoutingNoScope,
    ];
    println!("million alloc+free per second (higher is better)\n");
    println!(
        "{:<16} {:>10} {:>14} {:>14} {:>14} {:>14}",
        "", "1 thread", "8 thr, 1 ten", "8 thr, 8 ten", "32 thr, 1 ten", "32 thr, 32 ten"
    );
    for way in ways {
        let row = [
            measure(way, 1, true),
            measure(way, 8, false),
            measure(way, 8, true),
            measure(way, 32, false),
            measure(way, 32, true),
        ];
        println!(
            "{:<16} {:>10.1} {:>14.1} {:>14.1} {:>14.1} {:>14.1}",
            format!("{way:?}"),
            row[0],
            row[1],
            row[2],
            row[3],
            row[4]
        );
    }
}
