#![cfg(not(target_arch = "wasm32"))]

use spacetimedb::{ReducerContext, reducer};

mod another {
    #[spacetimedb::reducer]
    fn same(_: &spacetimedb::ReducerContext) {}
}

#[reducer]
fn same(_: &ReducerContext) {}

#[test]
fn duplicate_function() {
    let error = spacetimedb::rt::registry::Registry::load().err().unwrap();
    assert!(
        error.contains("duplicate registration") && error.ends_with("_same"),
        "{error}"
    );
}
