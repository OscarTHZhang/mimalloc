# Multi-tenant memory on mimalloc: PoC requirements

## 1. Goal

Find out whether the mimalloc safe Rust wrappers (`Heap`, `Arena`, `Allocator for &Heap`) can back a
multi-tenant storage node: each tenant gets its own memory, its usage is tracked and can be capped,
and the node can host 1000+ tenants.

The PoC answers "is this feasible, and what does it cost?" It is not a production library.

## 2. How the application allocates (constraints from the system)

- There is no single allocation site. Buffer data is allocated in many places, and the tenant is
  decided at each place by a tenant id.
- Any thread can allocate for any tenant. One thread may serve tenants X and Y; another Y and Z.
- Buffers move between threads (Rust ownership transfer) and can be grown or freed on any thread.
- Target density: 1000+ tenants per node on a large machine (tens of threads).

## 3. Functional requirements

| ID | Requirement |
|----|-------------|
| FR1 | **Tenant registry.** Create, look up, and remove tenants by id. One mimalloc heap per tenant (plus one spill heap when a pool with spill-over is used). Supports at least 4000 tenants. |
| FR2 | **Explicit allocator handle.** `TenantAlloc` implements `core::alloc::Allocator`. It is cheap to clone, `Send + Sync`, and works with the allocator-aware std types that are stable (`Vec<T, A>`, `Box<T, A>`). |
| FR3 | **Current-tenant scope.** `tenant.scope(\|\| ...)` makes ordinary allocations on the current thread (`Vec`, `String`, `HashMap`, ...) go to that tenant's heap, through a routing `#[global_allocator]`. Scopes nest and restore the previous tenant on exit. |
| FR4 | **Accounting.** Per tenant: live bytes, peak bytes, spilled bytes, allocation count, rejected count, failed count. A block is always charged to the tenant that allocated it, no matter which thread later grows, moves, or frees it. Counts requested bytes. |
| FR5 | **Caps.** Explicit handles: hard cap. Going over returns `AllocError` (never aborts) and concurrent allocations can never push usage past the cap. Scope allocations: soft cap only (a global allocator can't fail without aborting), with an admission check (`is_over_budget()`) the application calls before doing work. |
| FR6 | **Shared pool.** Optionally reserve one exclusive arena up front; tenant heaps allocate from it. |
| FR7 | **Spill-over.** When the pool is full, either fail or fall back to regular memory (configurable). Track spilled bytes per tenant. Freed pool space is reused by later allocations. Applies to both explicit and scope allocations. |
| FR8 | **Safe realloc.** Grow/shrink always happens in the heap that owns the block. If that heap can't grow it, allocate elsewhere, copy, and free the old block. Never ask one heap to realloc another heap's block. |
| FR9 | **Tenant removal.** Removal is refused while the tenant still has live blocks or outstanding handles/scopes, rather than silently moving blocks to the main heap. A tenant whose last handle is dropped while it still owns blocks is kept alive (leaked) so later frees stay safe. |
| FR10 | **Observability.** Snapshot of all tenants' counters; per-tenant mimalloc heap stats (JSON). |

## 4. Non-functional requirements

| ID | Requirement |
|----|-------------|
| NFR1 | **Scale.** Measure creation time, RSS per heap, and RSS per active (thread, tenant) pair for 1000 and 4000 tenants x 32 threads, with the pool and without. Earlier baseline (THP off): ~6 KiB per heap, ~24-27 KiB per active pair. |
| NFR2 | **Speed.** Compare alloc/free throughput of: plain `MiMalloc`, explicit `TenantAlloc`, scope routing, and routing with no scope (the cost every non-tenant allocation pays). Also measure first-use (warm-up) cost per (thread, tenant). |
| NFR3 | **Safety.** No undefined behaviour. The allocator path never allocates (fixed-size, lock-free heap lookup table). Tests also pass with mimalloc's internal assertions on (`mimalloc_debug` feature). |
| NFR4 | **THP.** Transparent huge pages disabled by default (the wrapper's `no_thp` feature), with a switch to compare (`--no-default-features`). |
| NFR5 | **Toolchain.** Stable Rust 1.100+, where the `Allocator` trait is stable. No nightly features. |
| NFR6 | **No library changes.** The PoC is a separate, unpublished workspace member that depends on the wrapper crate by path; it does not modify mimalloc or the wrappers. |

### What "stable" covers on Rust 1.100 (checked)

| Stable | Still unstable (`allocator_ext`) |
|--------|----------------------------------|
| `Allocator`, `Global`, `AllocError` | `Box::try_new_in`, `Vec::try_with_capacity_in` |
| `Vec::new_in`, `with_capacity_in`, `try_reserve`, `clone`, `into_boxed_slice` | `VecDeque::new_in` |
| `Box::new_in`, `Box::from_raw_in`, `Box::into_raw_with_allocator` | `BTreeMap::new_in` (also `btreemap_alloc`) |
| | `Rc::new_in`, `Arc::new_in` |

Because `Box::new_in` aborts when the allocator fails, the PoC provides a fallible `try_box_in`
helper (built on `Allocator::allocate` + `Box::from_raw_in`).

## 5. Tests and measurements

| ID | What it checks |
|----|----------------|
| T1 | Thread A serves X and Y, thread B serves Y and Z; data lands in the right heap; freeing on another thread brings all counters back to 0. |
| T2 | Growing X's buffer inside Z's scope on another thread keeps it in X's heap and charged to X. |
| T3 | Over-cap allocation through `try_reserve` / `try_box_in` returns an error; other tenants are unaffected. |
| T4 | Pool fills, then spills; after frees, new allocations return to the pool; spilled counters stay exact. |
| T5 | Stress: many threads doing random allocate / grow / shrink / move-to-another-thread / free across many tenants, with both explicit and scope allocations. Invariants: hard caps are never exceeded; data is never corrupted; all counters are 0 at the end. |
| T6 | Scale benchmark (NFR1). |
| T7 | Throughput benchmark (NFR2). |
| T8 | Tenant removal rules (FR9), and behaviour at the registry and mimalloc heap-count limits (~64,500 live heaps per process). |
| T9 | Allocator benchmarks against plain mimalloc as the global allocator: the same workload, single-thread at 64 B-1 MiB and on every core, for a raw heap, explicit handles, scopes, and non-tenant code. |

## 6. Out of scope

- Changes to mimalloc's C code or the Rust wrappers (findings are reported instead).
- Async runtime integration (noted: scopes must be re-entered on every poll when tasks move threads).
- One arena per tenant (arenas can't be released, and each needs at least 32 MiB).
- A polished, production-ready API.

## 7. Known findings to carry over

1. mimalloc v3 refuses to realloc a block into a different heap (returns NULL, `EINVAL`). The doc on
   `Heap::realloc` in the wrapper says the pointer "can be from any mimalloc heap", which is wrong.
2. A heap bound to an exclusive arena allocates each per-thread part ("theap") inside the arena, using at
   least one 64 KiB slice. The pool needs ~2 MiB of address space per active (thread, tenant) pair.
3. Heaps bound to a pool were ~8x slower to warm up than unbound heaps (20 s vs 2.4 s for 4000 x 32).
4. THP inflated RSS by up to ~17x in the scale tests.
5. Usable pool capacity was ~78-94% of its size with small blocks, ~50% with 16 MiB+ blocks.
6. Over-cap failures abort the process unless fallible APIs (`try_reserve`, `try_box_in`) are used.

## 8. Deliverables

- PoC crate `contrib/rust/multitenant-poc` (workspace member, `publish = false`): library code, tests
  T1-T5 and T8, benchmarks T6-T7 as examples, criterion benchmarks T9 in `benches/`, and a usage
  example (`examples/storage_node.rs`).
- A README with how to run, the measured results, and a feasibility conclusion.
