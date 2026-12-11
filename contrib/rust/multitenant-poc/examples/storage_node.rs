//! How to use the PoC: a toy storage node with three tenants.
//!
//! - Two request-handler threads serve writes for overlapping tenants (A serves alice and bob,
//!   B serves bob and carol) and hand the data to a flusher thread.
//! - Write buffers are allocated through a borrowed tenant handle (`Vec<u8, &TenantAlloc>`). That
//!   is a hard cap: a write that would take the tenant over its limit is rejected, not crashed on.
//! - Object keys are plain `String`s made inside `tenant.scope(..)`, so they are charged to the
//!   tenant too (soft cap: the handler checks `is_over_budget()` before admitting a write).
//! - Buffers and keys are freed by the flusher thread, and the memory goes back to the tenant
//!   that allocated it.
//!
//! cargo run --release -p mimalloc-multitenant-poc --example storage_node

use mimalloc_multitenant_poc::{
    untracked, PoolConfig, PoolFullPolicy, RegistryConfig, RegistryError, RoutingAllocator,
    TenantAlloc, TenantConfig, TenantId, TenantRegistry,
};
use std::sync::mpsc::{channel, Receiver, Sender};

// Needed for scopes. Allocations outside any scope go to plain mimalloc, as before.
#[global_allocator]
static GLOBAL: RoutingAllocator = RoutingAllocator;

const MIB: usize = 1 << 20;
const ALICE: TenantId = 1;
const BOB: TenantId = 2;
const CAROL: TenantId = 3;

/// Every write is 256 KiB, and each handler does this many writes for each tenant it serves.
const WRITE_SIZE: usize = 256 << 10;
const WRITES_PER_TENANT: usize = 32;

/// Data charged to one tenant. Borrowing the handle (`&TenantAlloc`) rather than cloning it for
/// every buffer keeps allocation fast when many threads write for the same tenant.
type Buffer<'t> = Vec<u8, &'t TenantAlloc>;

/// A write waiting in the memtable for the next flush.
struct PendingWrite<'t> {
    tenant: &'t TenantAlloc,
    /// Made inside the tenant's scope, so charged to the tenant.
    key: String,
    /// Made through the tenant's handle, so charged to the tenant and hard-capped.
    data: Buffer<'t>,
}

/// Copy `payload` into a buffer charged to `tenant`. Returns `None` if that would take the tenant
/// over its limit. Use fallible calls like `try_reserve_exact`: infallible ones (`push`,
/// `with_capacity_in`) abort the whole process when the allocator says no.
fn copy_into_buffer<'t>(tenant: &'t TenantAlloc, payload: &[u8]) -> Option<Buffer<'t>> {
    let mut buffer = Vec::new_in(tenant);
    buffer.try_reserve_exact(payload.len()).ok()?;
    buffer.extend_from_slice(payload); // fits in the reserved space: no further allocation
    Some(buffer)
}

/// A request-handler thread: does `WRITES_PER_TENANT` writes for each tenant it serves and sends
/// them to the flusher. Returns how many writes it turned away.
fn serve_writes<'t>(serves: &[&'t TenantAlloc], to_flusher: Sender<PendingWrite<'t>>) -> usize {
    // Not inside any scope and not through a tenant handle: plain mimalloc, charged to no one.
    let payload = vec![0xAB_u8; WRITE_SIZE];
    let mut turned_away = 0;
    for n in 0..WRITES_PER_TENANT {
        for &tenant in serves {
            // Admission check. Scope allocations (the keys) have only a soft cap, so they can take
            // the tenant over its limit; stop admitting work once they have.
            if tenant.is_over_budget() {
                turned_away += 1;
                continue;
            }
            let Some(data) = copy_into_buffer(tenant, &payload) else {
                turned_away += 1;
                continue;
            };
            let key = tenant.scope(|| {
                let key = format!("tenant-{}/object-{n}", tenant.id());
                // Anything allocated in a scope is charged to the tenant, logging included.
                // `untracked` opts out, for work done on the node's own behalf.
                untracked(|| debug_log(&format!("buffered {key}")));
                key
            });
            to_flusher.send(PendingWrite { tenant, key, data }).unwrap();
        }
    }
    turned_away
}

/// Stand-in for a real logger, quiet unless `DEBUG_LOG` is set.
fn debug_log(line: &str) {
    if std::env::var_os("DEBUG_LOG").is_some() {
        eprintln!("{line}");
    }
}

/// The flusher thread: keeps every write in a memtable until told to flush, then "writes it to
/// disk" by dropping it. Every buffer and key is freed here, on this thread, and its memory goes
/// back to the tenant that allocated it. Returns how many writes it flushed.
fn flusher<'t>(inbox: Receiver<PendingWrite<'t>>, flush_now: Receiver<()>) -> usize {
    // The memtable's own `Vec` is outside any scope, so it is not charged to a tenant.
    let memtable: Vec<PendingWrite<'t>> = inbox.iter().collect();
    flush_now.recv().unwrap();
    let flushed = memtable.len();
    for write in memtable {
        debug_log(&format!(
            "flushed {} ({} bytes) for tenant {}",
            write.key,
            write.data.len(),
            write.tenant.id()
        ));
    }
    flushed
}

fn print_stats(registry: &TenantRegistry, title: &str) {
    println!("\n{title}");
    println!(
        "  {:<8} {:>9} {:>9} {:>10} {:>11} {:>9}",
        "tenant", "live MiB", "peak MiB", "limit MiB", "allocations", "rejected"
    );
    for (id, stats) in registry.snapshot() {
        let name = match id {
            ALICE => "alice",
            BOB => "bob",
            _ => "carol",
        };
        println!(
            "  {name:<8} {:>9.2} {:>9.2} {:>10} {:>11} {:>9}",
            stats.live_bytes as f64 / MIB as f64,
            stats.peak_bytes as f64 / MIB as f64,
            stats.limit_bytes / MIB,
            stats.allocations,
            stats.rejected,
        );
    }
}

fn main() -> Result<(), RegistryError> {
    // 1. One registry per process. Here every tenant heap lives in a shared 1 GiB pool (reserved
    //    address space, committed as it is used). If the pool fills up, tenants fall back to
    //    regular mimalloc memory ("spill") instead of failing.
    let registry = TenantRegistry::new(RegistryConfig {
        pool: Some(PoolConfig {
            size: 1 << 30,
            commit: false,
            when_full: PoolFullPolicy::Spill,
        }),
    })?;
    let alice = registry.add_tenant(
        ALICE,
        TenantConfig {
            limit_bytes: 4 * MIB,
        },
    )?;
    let bob = registry.add_tenant(
        BOB,
        TenantConfig {
            limit_bytes: 64 * MIB,
        },
    )?;
    let carol = registry.add_tenant(
        CAROL,
        TenantConfig {
            limit_bytes: 64 * MIB,
        },
    )?;

    // 2. Serve writes on two handler threads with overlapping tenants, and flush on a third.
    let (turned_away, flushed) = std::thread::scope(|s| {
        let (to_flusher, inbox) = channel();
        let (flush_tx, flush_now) = channel();
        let flusher = s.spawn(move || flusher(inbox, flush_now));
        let handler_a = s.spawn({
            let to_flusher = to_flusher.clone();
            let serves = [&alice, &bob];
            move || serve_writes(&serves, to_flusher)
        });
        let handler_b = s.spawn({
            let serves = [&bob, &carol];
            move || serve_writes(&serves, to_flusher)
        });
        let turned_away = handler_a.join().unwrap() + handler_b.join().unwrap();

        // 3. All data is still in the memtable. Alice hit her 4 MiB limit, so some of her writes
        //    were rejected; bob's memory came from both handler threads.
        print_stats(
            &registry,
            "before the flush: data is held by the flusher thread",
        );

        flush_tx.send(()).unwrap();
        (turned_away, flusher.join().unwrap())
    });

    // 4. The flusher freed everything on its own thread; every tenant is back to 0 live bytes.
    print_stats(&registry, "after the flush: freed on the flusher thread");
    println!("\n{flushed} writes flushed, {turned_away} turned away");

    // 5. Removing a tenant is refused while anyone still holds a handle to it (or it still has
    //    live memory), so its heap is never deleted from under a live buffer.
    match registry.remove(CAROL) {
        Err(error) => println!("removing carol while `carol` is still in use: {error}"),
        Ok(()) => unreachable!("we still hold a handle"),
    }
    drop(carol);
    registry.remove(CAROL)?;
    println!("removed carol, {} tenants left", registry.len());
    Ok(())
}
