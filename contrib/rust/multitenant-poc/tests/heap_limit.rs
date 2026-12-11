//! T8: what happens at mimalloc's heap limit (about 64,500 live heaps per process).
//!
//! In its own test binary because it uses up every heap of the process.

use mimalloc_multitenant_poc::{RegistryConfig, RegistryError, TenantConfig, TenantRegistry};

#[test]
// mimalloc's debug build asserts (`key!=0` in threadlocal.c) instead of returning NULL when it
// runs out of heap slots, so this test can only run against a release build of mimalloc.
#[cfg_attr(
    feature = "mimalloc_debug",
    ignore = "mimalloc debug build aborts at the heap limit"
)]
fn running_out_of_heaps_is_a_clean_error() {
    let registry = TenantRegistry::new(RegistryConfig::default()).unwrap();
    let mut id = 0;
    let error = loop {
        match registry.add_tenant(id, TenantConfig::UNLIMITED) {
            Ok(_) => id += 1,
            Err(e) => break e,
        }
        assert!(id < 100_000, "no heap limit reached");
    };
    println!("created {id} tenants before: {error:?}");
    assert_eq!(error, RegistryError::HeapCreationFailed);
    assert!(id > 60_000, "only {id} tenants");

    // Tenants that already exist still work, and removing one frees a heap for a new tenant.
    let first = registry.get(0).unwrap();
    let mut v: Vec<u8, _> = Vec::new_in(first.clone());
    v.try_reserve_exact(1000).unwrap();
    drop((v, first));
    registry.remove(0).unwrap();
    registry.add_tenant(id, TenantConfig::UNLIMITED).unwrap();
}
