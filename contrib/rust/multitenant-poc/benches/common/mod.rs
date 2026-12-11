//! The workload shared by both benchmark binaries.
//!
//! A Rust program has a single `#[global_allocator]`, so the baseline (plain mimalloc as the global
//! allocator, `global_mimalloc.rs`) and the PoC (`RoutingAllocator`, `tenant_alloc.rs`) are separate
//! binaries. They run this same workload under the same benchmark names, so their results line up.
//!
//! The workload: each thread keeps a ring of `LIVE_BUFFERS` buffers and keeps replacing the oldest
//! one with a new buffer of a fixed size. One benchmark iteration = one allocation + one free.

use criterion::measurement::WallTime;
use criterion::{BenchmarkGroup, BenchmarkId, Criterion, Throughput};
use std::alloc::Allocator;
use std::hint::black_box;
use std::sync::Barrier;
use std::time::Duration;
use std::time::Instant;

/// Buffer sizes for the single-thread benchmarks: small metadata up to large storage buffers.
pub const SIZES: [(usize, &str); 5] = [
    (64, "64B"),
    (1 << 10, "1KiB"),
    (4 << 10, "4KiB"),
    (64 << 10, "64KiB"),
    (1 << 20, "1MiB"),
];

/// Buffer sizes for the multi-thread benchmarks.
pub const THREADED_SIZES: [(usize, &str); 2] = [(4 << 10, "4KiB"), (64 << 10, "64KiB")];

/// How many buffers each thread keeps alive, so frees don't just hand back the block that was
/// allocated a moment ago.
const LIVE_BUFFERS: usize = 64;

/// Short runs: there are many benchmarks, and the results are stable within a few percent.
pub fn config() -> Criterion {
    Criterion::default()
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(2))
        .sample_size(20)
}

/// Use every core, as a busy storage node would.
pub fn thread_count() -> usize {
    std::thread::available_parallelism().map_or(8, |n| n.get())
}

/// Allocate one buffer and write to it, so the allocation can't be optimized away.
fn new_buffer<A: Allocator>(alloc: A, size: usize) -> Vec<u8, A> {
    let mut buffer = Vec::with_capacity_in(size, alloc);
    buffer.push(1);
    black_box(buffer)
}

/// Do `ops` allocate+free pairs of `size` bytes through `alloc`, and return how long they took.
/// All threads of a run fill their ring first, then start timing together at `start_line`.
pub fn churn<A: Allocator + Copy>(
    alloc: A,
    size: usize,
    ops: u64,
    start_line: &Barrier,
) -> Duration {
    let mut ring: Vec<Vec<u8, A>> = (0..LIVE_BUFFERS).map(|_| new_buffer(alloc, size)).collect();
    start_line.wait();
    let start = Instant::now();
    for i in 0..ops as usize {
        ring[i % LIVE_BUFFERS] = new_buffer(alloc, size);
    }
    let elapsed = start.elapsed();
    drop(black_box(ring));
    elapsed
}

/// Run `work(thread_index, start_line)` on `threads` threads at once. Returns the time of the
/// slowest thread, i.e. the wall-clock time of the whole run.
pub fn on_threads(threads: usize, work: impl Fn(usize, &Barrier) -> Duration + Sync) -> Duration {
    let start_line = Barrier::new(threads);
    std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|t| {
                let (work, start_line) = (&work, &start_line);
                s.spawn(move || work(t, start_line))
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .max()
            .unwrap()
    })
}

/// Benchmark one way of allocating. `run(ops)` does `ops` allocate+free pairs on each of `threads`
/// threads and returns the wall-clock time, so the reported throughput is for the whole process.
pub fn bench(
    group: &mut BenchmarkGroup<'_, WallTime>,
    way: &str,
    size_label: &str,
    threads: usize,
    run: impl Fn(u64) -> Duration,
) {
    group.throughput(Throughput::Elements(threads as u64));
    group.bench_function(BenchmarkId::new(way, size_label), |b| b.iter_custom(&run));
}
