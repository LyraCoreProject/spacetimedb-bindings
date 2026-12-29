#![cfg(not(target_arch = "wasm32"))]

#[spacetimedb::table(accessor = a, name = "volatile_thing")]
struct First {
    id: u32,
}

#[spacetimedb::table(accessor = b, name = "volatile_thing")]
struct Second {
    id: u32,
}

#[test]
fn duplicate_stored_names() {
    assert_eq!(
        spacetimedb::rt::registry::Registry::load().err(),
        Some("duplicate table volatile_thing")
    );
}
