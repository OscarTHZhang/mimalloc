//! Baseline: plain mimalloc as the global allocator, with plain `Vec`s. This is what an
//! application gets today with `#[global_allocator] static GLOBAL: MiMalloc = MiMalloc;`.
//!
//! Compare with `tenant_alloc.rs`, which runs the same workload under the same names.
//!
//! cargo bench -p mimalloc-multitenant-poc --bench global_mimalloc

mod common;

use common::{bench, churn, config, on_threads, thread_count, SIZES, THREADED_SIZES};
use criterion::{criterion_group, criterion_main, Criterion};
use mimalloc::MiMalloc;
use std::alloc::Global;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

fn single_thread(c: &mut Criterion) {
    let mut group = c.benchmark_group("single_thread");
    for (size, label) in SIZES {
        // `Global` is the global allocator: the same as a plain `Vec::with_capacity(size)`.
        bench(&mut group, "global_mimalloc", label, 1, |ops| {
            on_threads(1, |_, start| churn(Global, size, ops, start))
        });
    }
    group.finish();
}

fn multi_thread(c: &mut Criterion) {
    let threads = thread_count();
    let mut group = c.benchmark_group(format!("threads_{threads}"));
    for (size, label) in THREADED_SIZES {
        bench(&mut group, "global_mimalloc", label, threads, |ops| {
            on_threads(threads, |_, start| churn(Global, size, ops, start))
        });
    }
    group.finish();
}

criterion_group! {
    name = benches;
    config = config();
    targets = single_thread, multi_thread
}
criterion_main!(benches);
