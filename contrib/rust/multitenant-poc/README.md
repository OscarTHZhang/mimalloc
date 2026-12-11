# Multi-tenant memory on mimalloc (proof of concept)

Can a multi-tenant storage node give every tenant its own memory, track it, and cap it, using
mimalloc heaps and Rust's stable `Allocator` trait (Rust 1.100+)? This crate tries it out for
1000+ tenants per node. Goals and test plan are in [REQUIREMENTS.md](REQUIREMENTS.md).

**Short answer: yes, it works.** The costs and the rules to follow are listed under
[Conclusion](#conclusion).

## How it works

Each tenant gets its own mimalloc heap, plus a byte budget. A block of memory belongs to the
tenant that allocated it until it is freed, whichever thread moves, grows, or frees it.

```text
  thread A (tenant X, Y)      thread B (tenant Y, Z)
        |                            |
        |  Vec::new_in(&x)           |  y.scope(|| vec![..])
        v                            v
  +--------------+          +--------------------+
  |  TenantAlloc | <------- |  RoutingAllocator  |  #[global_allocator]: sends allocations to
  |  (hard cap)  |          |  (soft cap)        |  the current scope's tenant, or to MiMalloc
  +------+-------+          +---------+----------+
         |  charge budget, then allocate
         v
  +------------+ +------------+ +------------+
  | heap X     | | heap Y     | | heap Z     |   one mimalloc heap per tenant, taken from the
  | budget X   | | budget Y   | | budget Z   |   shared pool (arena) when one is set up;
  +------------+ +------------+ +------------+   when the pool is full: spill to normal memory, or fail
         ^
         |  free / grow from any thread: mi_heap_of(block) -> heap index -> owning tenant
```

Two ways to charge memory to a tenant. They can be mixed freely, even on the same thread:

| | Explicit handle | Scope |
|---|---|---|
| How | `Vec::new_in(&tenant)`, `try_box_in(v, &tenant)` | `tenant.scope(\|\| ...)` around normal code |
| Needs | nothing | `RoutingAllocator` as `#[global_allocator]` |
| Cap | **hard**: over the limit returns `AllocError` | **soft**: check `is_over_budget()` before admitting work |
| Good for | data buffers you control | third-party code, `HashMap`, `String`, ... |

Main pieces:

- `budget.rs`: the byte budget per tenant. Each thread draws 64 KiB chunks of credit from the
  tenant's total, so threads that share a tenant don't all hit the same atomic counter. The hard
  cap stays exact: when it gets close, threads take back the unused credit before refusing.
- `heap_index.rs`: a fixed, lock-free table that maps a heap to its tenant. A free looks up the block's
  heap here, so the allocator never has to allocate memory to find the owner.
- `tenant.rs`: allocate, free, and grow or shrink. Grow and shrink always happen in the heap that
  owns the block. If that fails, the code allocates elsewhere, copies, and frees the old block.
- `registry.rs`: creates and removes tenants, plus the optional shared pool and what to do when it is full.
- `scope.rs`: `RoutingAllocator`, `TenantAlloc::scope`, and `untracked`.

## Usage

```rust
use mimalloc_multitenant_poc::*;

#[global_allocator] // only needed for scopes
static GLOBAL: RoutingAllocator = RoutingAllocator;

let registry = TenantRegistry::new(RegistryConfig {
    pool: Some(PoolConfig { size: 64 << 30, commit: false, when_full: PoolFullPolicy::Spill }),
})?;
let tenant = registry.add_tenant(42, TenantConfig { limit_bytes: 1 << 30 })?;

// Explicit handle, hard cap. Pass `&tenant` rather than a clone (see the throughput numbers below).
let mut buf: Vec<u8, _> = Vec::new_in(&tenant);
buf.try_reserve_exact(4096)?; // Err when over the cap; `reserve` would abort the process

// Scope, soft cap. Everything allocated inside is charged to tenant 42.
if !tenant.is_over_budget() {
    let index = tenant.scope(|| build_index(&request)); // HashMap, String, ... all charged
}

let stats = tenant.stats(); // live, peak, spilled, limit, allocations, rejected, failed
registry.remove(42)?;      // refused while handles or live blocks remain
```

## Running

From `contrib/rust` (`source ~/.cargo/env` first):

```sh
cargo test -p mimalloc-multitenant-poc                              # tests T1-T5, T8
cargo test -p mimalloc-multitenant-poc --features mimalloc_debug    # with mimalloc's internal checks
cargo run --release -p mimalloc-multitenant-poc --example throughput          # T7
cargo run --release -p mimalloc-multitenant-poc --example scale -- 1000 32 64 # T6: tenants threads pool-GiB (0 = no pool)
```

The `no_thp` feature (on by default) turns off transparent huge pages. To compare with THP allowed, pass
`--no-default-features`.

| Test | File | What it checks |
|---|---|---|
| T1, T2 | `tests/scope.rs` | Mixed tenants per thread, frees on other threads, growing X's buffer in Z's scope |
| T3 | `tests/explicit.rs` | Hard cap returns an error and leaves other tenants alone; credit held by other threads is reclaimed |
| T4 | `tests/explicit.rs`, `tests/scope.rs` | Pool fills, spills, then is reused after frees; `Fail` policy |
| T5 | `tests/stress.rs` | 16 threads, 64 tenants, random allocate, grow, shrink, hand off to another thread, free. Caps are never exceeded and every counter is 0 at the end |
| T8 | `tests/explicit.rs`, `tests/heap_limit.rs` | Removal rules; about 64,500 heaps can be created, and the next one fails with a clean error |

## Results

Machine: 32 cores, 62 GiB RAM, rustc 1.100.1, release build, THP off unless noted.

### Throughput (T7): million alloc+free pairs per second, 16-1024 byte blocks

| Way | 1 thread | 8 thr, 1 tenant | 8 thr, 8 tenants | 32 thr, 1 tenant | 32 thr, 32 tenants |
|---|---:|---:|---:|---:|---:|
| `MiMalloc` (baseline) | 118 | 884 | 915 | 1412 | 1358 |
| raw `HeapRef` | 121 | 906 | 910 | 1126 | 1429 |
| `&TenantAlloc` (borrowed) | 30 | 234 | 234 | 452 | 488 |
| `tenant.scope(..)` | 27 | 200 | 200 | 397 | 419 |
| `TenantAlloc` cloned per buffer | 21 | 17 | 159 | 15.5 | 312 |
| no scope, through `RoutingAllocator` | 89 | 565 | 558 | 1049 | 1043 |

- Tenant accounting costs about **25 ns per alloc+free**: a few atomics plus a thread-local lookup.
  That is tiny next to the work done on KiB-to-MiB storage buffers.
- It scales with threads, even when all threads share one tenant, thanks to the chunked budget.
  Before it, a shared tenant capped out at ~9 M/s.
- **Don't clone `TenantAlloc` for every buffer.** All threads then fight over one `Arc` counter.
  Use `&TenantAlloc` (`Vec<u8, &TenantAlloc>`), or clone once per long-lived structure.
- With `RoutingAllocator` installed, allocations that don't belong to any tenant pay ~25% (the
  free has to look up the owner).

### Scale (T6): every one of 32 threads touches every tenant (`examples/scale.rs`)

| | 1000 tenants | 1000 + 64 GiB pool | 4000 tenants | 4000 + 256 GiB pool |
|---|---:|---:|---:|---:|
| Create all tenants | 13 ms | 16 ms | 35 ms | 38 ms |
| RSS per idle tenant | 13 KiB | 19 KiB | 12 KiB | 18 KiB |
| First use of a tenant by a thread | 0.5 ms | 4.4 ms | 0.7 ms | 4.7 ms |
| RSS per active (thread, tenant) pair | 23 KiB | 25 KiB | 24 KiB | 26 KiB |
| RSS left after free + `collect()` | 155 MiB | 153 MiB | 697 MiB | 751 MiB |
| RSS left after removing all tenants | 59 MiB | 66 MiB | 236 MiB | 260 MiB |
| Spilled | 0 | 0 | 0 | 0 |

With THP allowed (1000 tenants, no pool), RSS for the same 571 MiB of live data was **22 GiB instead of
1.3 GiB** (685 KiB per active pair).

## Findings

1. **mimalloc can't realloc across heaps.** In mimalloc v3, `mi_heap_realloc(h, p, ..)` fails
   (`EINVAL`) when `p` belongs to another heap. The PoC always grows a block in the heap that owns it.
   The wrapper's `Heap::realloc` doc says the pointer "can be from any mimalloc heap", which is wrong.
2. **Heap limit: about 64,500 live heaps per process.** The limit comes from a 16-bit thread-local
   index. With the `Spill` policy each tenant uses 2 heaps, so ~32,000 tenants. In a mimalloc debug
   build, running out trips an internal assert (`key!=0`, `threadlocal.c`) instead of returning NULL,
   so `tests/heap_limit.rs` is skipped under `mimalloc_debug`.
3. **THP must be off.** It inflates RSS ~17x for this pattern, and mimalloc decides at startup, so it
   can't be changed at runtime. That's why `no_thp` is on by default. Note: with Cargo's resolver 2,
   `cargo test --workspace` also turns on `no_thp` for the wrapper crate's own tests.
4. **Pools cost address space and warm-up time.** A heap bound to an exclusive arena puts each
   per-thread part inside the arena, so plan for ~2 MiB of pool address space per active
   (thread, tenant) pair. Starting to use a tenant on a thread was ~6-9x slower with a pool. Arenas are
   never released and need at least 32 MiB, so one arena per tenant is not an option.
5. **Infallible std APIs abort on a hard cap.** `push`, `reserve`, and `Box::new_in` abort the process
   on `AllocError`. Use `try_reserve*` and `try_box_in`. `Box::try_new_in` and
   `Vec::try_with_capacity_in` are still unstable.
6. **A global allocator can't fail politely.** So scopes only get a soft cap. Scopes with
   `PoolFullPolicy::Fail` abort when the pool is full, so use `Spill` with scopes.
7. **Anything allocated inside a scope is charged to that tenant**, including logging and the panic
   hook's output. Wrap such code in `untracked(|| ..)` when it shouldn't be charged.
8. **Tenants with live blocks are leaked, not freed.** If the last handle drops while blocks are
   still alive (for example data allocated in a scope and kept around), the tenant and its heaps are
   kept so later frees stay safe. `registry.remove` refuses in that case.
9. **Async tasks** that move between threads must re-enter the scope on every poll. Explicit handles
   don't have this problem.
10. `peak_bytes` is only checked when a thread draws a new chunk, so it can be off by up to
    ~64 KiB per thread.

## Conclusion

Per-tenant memory with tracking and caps is **feasible for 1000-4000 tenants per node** using
mimalloc heaps and the stable `Allocator` trait, with no changes to mimalloc or the wrappers.

- Cost: ~25 ns per alloc+free, ~12-19 KiB per idle tenant, ~23-27 KiB per active (thread, tenant) pair.
- Cross-thread handoff, mixed tenants per thread, and grow or shrink from any thread are all
  accounted to the right tenant.
- Rules: turn THP off; use borrowed `&TenantAlloc` with `try_*` APIs for hard-capped buffers; use
  scopes plus `is_over_budget()` for everything else; use `Spill` if a pool is used with scopes.
- Limits to keep in mind: ~64,500 heaps per process, ~2 MiB of pool address space per active pair, and
  pool-bound heaps warm up slower.
