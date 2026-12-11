//! T5: many threads doing random allocate / grow / shrink / hand-off / free across many tenants,
//! mixing explicit handles (hard caps) and scopes, with a pool that spills.
//!
//! Checks: hard caps are never exceeded (sampled while running), data is never corrupted, and every
//! counter is back to zero at the end.

use mimalloc_multitenant_poc::{
    PoolConfig, PoolFullPolicy, RegistryConfig, RoutingAllocator, TenantAlloc, TenantConfig,
    TenantRegistry,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Barrier;

#[global_allocator]
static GLOBAL: RoutingAllocator = RoutingAllocator;

const MIB: usize = 1 << 20;
const THREADS: usize = 16;
const EXPLICIT_TENANTS: usize = 32;
const SCOPED_TENANTS: usize = 32;
const OPS_PER_THREAD: usize = 20_000;
const HARD_LIMIT: usize = 4 * MIB;

/// A buffer being passed around, filled with one byte value so corruption is easy to spot.
enum Buffer {
    /// Made through an explicit handle; grows with `try_reserve` (hard cap).
    Explicit(Vec<u8, TenantAlloc>, u8),
    /// Made inside a scope as a plain `Vec`; may later be resized inside any scope.
    Scoped(Vec<u8>, u8),
}

impl Buffer {
    fn check(&self) {
        let (bytes, fill): (&[u8], u8) = match self {
            Buffer::Explicit(v, fill) => (v, *fill),
            Buffer::Scoped(v, fill) => (v, *fill),
        };
        assert!(bytes.iter().all(|&b| b == fill), "buffer corrupted");
    }
}

/// A small, fast, seedable random generator (xorshift64).
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    /// Mostly small sizes, sometimes large ones.
    fn size(&mut self) -> usize {
        match self.below(100) {
            0..=79 => 1 + self.below(4096),
            80..=97 => 4096 + self.below(256 * 1024),
            _ => 256 * 1024 + self.below(2 * MIB),
        }
    }
}

struct Shared {
    explicit: Vec<TenantAlloc>,
    scoped: Vec<TenantAlloc>,
    mailboxes: Vec<Sender<Buffer>>,
    done_sending: Barrier,
}

fn worker(index: usize, shared: &Shared, inbox: Receiver<Buffer>) {
    let mut random = Random(0x9E37_79B9 + index as u64 * 7919);
    let mut mine: Vec<Buffer> = Vec::new();

    for _ in 0..OPS_PER_THREAD {
        while let Ok(buffer) = inbox.try_recv() {
            mine.push(buffer);
        }
        let fill = random.below(256) as u8;
        match random.below(10) {
            // Allocate.
            0..=3 => {
                if random.below(2) == 0 {
                    let tenant = &shared.explicit[random.below(EXPLICIT_TENANTS)];
                    let size = random.size();
                    let mut v = Vec::new_in(tenant.clone());
                    if v.try_reserve_exact(size).is_ok() {
                        v.resize(size, fill);
                        mine.push(Buffer::Explicit(v, fill));
                    }
                } else {
                    let tenant = &shared.scoped[random.below(SCOPED_TENANTS)];
                    let size = random.size();
                    let v = tenant.scope(|| vec![fill; size]);
                    mine.push(Buffer::Scoped(v, fill));
                }
            }
            // Grow, possibly inside some other tenant's scope.
            4 | 5 if !mine.is_empty() => {
                let at = random.below(mine.len());
                let extra = random.size();
                let other = &shared.scoped[random.below(SCOPED_TENANTS)];
                match &mut mine[at] {
                    Buffer::Explicit(v, fill) => {
                        if v.try_reserve_exact(extra).is_ok() {
                            v.resize(v.len() + extra, *fill);
                        }
                    }
                    Buffer::Scoped(v, fill) => other.scope(|| v.resize(v.len() + extra, *fill)),
                }
                mine[at].check();
            }
            // Shrink.
            6 if !mine.is_empty() => {
                let at = random.below(mine.len());
                match &mut mine[at] {
                    Buffer::Explicit(v, _) => {
                        v.truncate(v.len() / 2);
                        v.shrink_to_fit();
                    }
                    Buffer::Scoped(v, _) => {
                        v.truncate(v.len() / 2);
                        v.shrink_to_fit();
                    }
                }
                mine[at].check();
            }
            // Hand a buffer to another thread.
            7 | 8 if !mine.is_empty() => {
                let buffer = mine.swap_remove(random.below(mine.len()));
                let _ = shared.mailboxes[random.below(THREADS)].send(buffer);
            }
            // Free.
            _ if !mine.is_empty() => {
                let buffer = mine.swap_remove(random.below(mine.len()));
                buffer.check();
            }
            _ => {}
        }
        // Don't let one thread hoard memory.
        while mine.len() > 64 {
            mine.swap_remove(0).check();
        }
    }

    // Wait until nobody sends any more, then free what is left.
    shared.done_sending.wait();
    for buffer in mine.into_iter().chain(inbox.try_iter()) {
        buffer.check();
    }
}

#[test]
fn random_workload_across_threads_and_tenants() {
    let pool = PoolConfig {
        size: 64 * MIB,
        commit: false,
        when_full: PoolFullPolicy::Spill,
    };
    let registry = TenantRegistry::new(RegistryConfig { pool: Some(pool) }).unwrap();
    let explicit: Vec<_> = (0..EXPLICIT_TENANTS as u64)
        .map(|id| {
            registry
                .add_tenant(
                    id,
                    TenantConfig {
                        limit_bytes: HARD_LIMIT,
                    },
                )
                .unwrap()
        })
        .collect();
    let scoped: Vec<_> = (0..SCOPED_TENANTS as u64)
        .map(|id| {
            registry
                .add_tenant(1000 + id, TenantConfig::UNLIMITED)
                .unwrap()
        })
        .collect();

    let (mailboxes, inboxes): (Vec<_>, Vec<_>) = (0..THREADS).map(|_| channel()).unzip();
    let shared = Shared {
        explicit,
        scoped,
        mailboxes,
        done_sending: Barrier::new(THREADS),
    };
    let running = AtomicBool::new(true);
    let mut most_spilled = 0;

    std::thread::scope(|s| {
        let sampler = s.spawn(|| {
            let mut samples = 0;
            while running.load(Ordering::Relaxed) {
                for t in &shared.explicit {
                    assert!(t.stats().live_bytes <= HARD_LIMIT, "hard cap exceeded");
                }
                most_spilled = most_spilled.max(
                    registry
                        .snapshot()
                        .iter()
                        .map(|(_, s)| s.spilled_bytes)
                        .sum::<usize>(),
                );
                samples += 1;
                std::thread::yield_now();
            }
            samples
        });
        let workers: Vec<_> = inboxes
            .into_iter()
            .enumerate()
            .map(|(i, inbox)| {
                let shared = &shared;
                s.spawn(move || worker(i, shared, inbox))
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        running.store(false, Ordering::Relaxed);
        assert!(sampler.join().unwrap() > 0);
    });

    for (id, stats) in registry.snapshot() {
        assert_eq!(stats.live_bytes, 0, "tenant {id}: {stats:?}");
        assert_eq!(stats.spilled_bytes, 0, "tenant {id}: {stats:?}");
        assert!(stats.allocations > 0, "tenant {id} was never used");
        if id < 1000 {
            assert!(stats.peak_bytes <= HARD_LIMIT, "tenant {id}: {stats:?}");
        }
    }
    let rejected: u64 = shared.explicit.iter().map(|t| t.stats().rejected).sum();
    assert!(
        rejected > 0,
        "the hard caps were never reached; raise the sizes"
    );
    assert!(
        most_spilled > 0,
        "the pool never filled up; raise the sizes"
    );
}
