//! Per-tenant byte accounting that stays fast when many threads use the same tenant.
//!
//! The simple approach (one shared atomic "live bytes" counter per tenant) is exact, but every
//! allocation and free on every thread writes the same cache line. With one busy tenant served by
//! all threads, that capped throughput at a few million operations per second for the whole machine.
//!
//! Instead, the tenant's budget is handed out in chunks:
//!
//! - `reserved` is the tenant-wide total: bytes in use plus bytes handed out but not used yet.
//!   For a hard cap it never goes above the limit, so usage can't either.
//! - Each of a few shards (threads are spread over them) keeps the unused part of its chunks as
//!   `credit`. Most allocations just take from the shard's credit and most frees give back to it,
//!   so threads on different shards don't touch the same memory.
//! - A shard takes a new chunk from `reserved` when its credit runs out, and returns credit to
//!   `reserved` when it holds too much.
//! - Before refusing an allocation, all unused credit is pulled back, so a hard cap only refuses
//!   when the tenant is really full.
//!
//! In use = `reserved` - sum of all credits.

use std::cell::Cell;
use std::sync::atomic::{
    AtomicU64, AtomicUsize, Ordering::Acquire, Ordering::Relaxed, Ordering::Release,
};

/// How many shards a tenant's budget is split into. Threads are assigned round-robin.
const SHARD_COUNT: usize = 32;
/// How much budget a shard takes from the tenant at once.
const CHUNK: usize = 64 * 1024;
/// A shard holding more unused credit than this gives the extra back to the tenant.
const MAX_CREDIT: usize = 4 * CHUNK;

/// One shard of a tenant's budget, alone on its cache lines.
#[repr(align(128))]
#[derive(Default)]
struct Shard {
    /// Budget taken from `reserved` that no allocation uses yet.
    credit: AtomicUsize,
    /// Successful allocations made through this shard.
    allocations: AtomicU64,
}

/// The tenant-wide total, alone on its cache lines.
#[repr(align(128))]
#[derive(Default)]
struct Total {
    reserved: AtomicUsize,
    peak: AtomicUsize,
}

/// A tenant's memory budget and usage counters.
pub(crate) struct Budget {
    limit: usize,
    total: Total,
    shards: [Shard; SHARD_COUNT],
}

thread_local! {
    /// The shard this thread uses; assigned on first use. `const` without a destructor, so using
    /// it never allocates (it runs inside the global allocator).
    static SHARD_OF_THREAD: Cell<usize> = const { Cell::new(usize::MAX) };
}

fn shard_of_this_thread() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    SHARD_OF_THREAD
        .try_with(|shard| {
            if shard.get() == usize::MAX {
                shard.set(NEXT.fetch_add(1, Relaxed) % SHARD_COUNT);
            }
            shard.get()
        })
        .unwrap_or(0)
}

/// Take `bytes` from `counter` if it holds at least that much.
fn take(counter: &AtomicUsize, bytes: usize) -> bool {
    counter
        .try_update(Relaxed, Relaxed, |have| have.checked_sub(bytes))
        .is_ok()
}

impl Budget {
    pub(crate) fn new(limit: usize) -> Self {
        Budget {
            limit,
            total: Total::default(),
            shards: Default::default(),
        }
    }

    pub(crate) fn limit(&self) -> usize {
        self.limit
    }

    /// Record `bytes` more in use. With `enforce_limit`, fails (changing nothing) if that would
    /// go over the limit; otherwise always succeeds.
    pub(crate) fn charge(&self, bytes: usize, enforce_limit: bool) -> bool {
        let shard = &self.shards[shard_of_this_thread()];
        if take(&shard.credit, bytes) {
            return true;
        }
        // Not enough credit: take what is needed plus a chunk for the next allocations, or, close
        // to the limit, just what is needed, or, as a last try, first pull back all unused credit.
        let charged = if self.reserve(bytes + CHUNK, enforce_limit) {
            shard.credit.fetch_add(CHUNK, Relaxed);
            true
        } else if self.reserve(bytes, true) {
            true
        } else {
            self.reclaim_all_credit();
            self.reserve(bytes, true)
        };
        if charged {
            self.update_peak();
        }
        charged
    }

    /// Record `bytes` no longer in use.
    pub(crate) fn refund(&self, bytes: usize) {
        let shard = &self.shards[shard_of_this_thread()];
        let credit = shard.credit.fetch_add(bytes, Relaxed) + bytes;
        if credit > MAX_CREDIT {
            // Keep one chunk; give the rest back so other shards (and the limit check) can use it.
            if let Ok(had) = shard
                .credit
                .try_update(Relaxed, Relaxed, |c| (c > MAX_CREDIT).then_some(CHUNK))
            {
                // Release: whoever sees the smaller `reserved` also sees the smaller credit.
                self.total.reserved.fetch_sub(had - CHUNK, Release);
            }
        }
    }

    /// Count one successful allocation.
    pub(crate) fn count_allocation(&self) {
        self.shards[shard_of_this_thread()]
            .allocations
            .fetch_add(1, Relaxed);
    }

    /// Add `bytes` to `reserved`, keeping it within the limit if asked to.
    fn reserve(&self, bytes: usize, enforce_limit: bool) -> bool {
        let reserved = &self.total.reserved;
        if !enforce_limit {
            reserved.fetch_add(bytes, Relaxed);
            return true;
        }
        reserved
            .try_update(Relaxed, Relaxed, |r| {
                r.checked_add(bytes).filter(|&n| n <= self.limit)
            })
            .is_ok()
    }

    fn reclaim_all_credit(&self) {
        for shard in &self.shards {
            let credit = shard.credit.swap(0, Relaxed);
            self.total.reserved.fetch_sub(credit, Release);
        }
    }

    fn update_peak(&self) {
        let in_use = self.in_use();
        if in_use > self.total.peak.load(Relaxed) {
            self.total.peak.fetch_max(in_use, Relaxed);
        }
    }

    /// Bytes in use. Exact when no allocation or free is running at the same time.
    ///
    /// While other threads free memory, this may over-count but never under-counts the blocks
    /// that still exist: `reserved` is read first, and credit only moves to `reserved` after it
    /// left a shard. Dropping a tenant relies on that (see `Tenant::drop`).
    pub(crate) fn in_use(&self) -> usize {
        let reserved = self.total.reserved.load(Acquire);
        let credit: usize = self.shards.iter().map(|s| s.credit.load(Relaxed)).sum();
        reserved.saturating_sub(credit)
    }

    /// The highest use seen. Sampled whenever a shard takes more budget (at least every 64 KiB of
    /// allocations per shard), so short spikes smaller than that can be missed.
    pub(crate) fn peak(&self) -> usize {
        self.total.peak.load(Relaxed).max(self.in_use())
    }

    pub(crate) fn allocations(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| s.allocations.load(Relaxed))
            .sum()
    }
}
