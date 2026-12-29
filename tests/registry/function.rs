#![cfg(not(target_arch = "wasm32"))]

use spacetimedb::{rt, ReducerContext};

#[spacetimedb::reducer]
fn ping(_: &ReducerContext) {}

// Simulate a descriptor without the native function pointer.
spacetimedb::__preinit!("__preinit__30_extra";
    fn orphan() { rt::register_reducer::<_, ping>(ping) }
);

#[test]
fn missing_function() {
    assert_eq!(
        rt::registry::Registry::load().err(),
        Some("missing function for reducer ping")
    );
}
