#![cfg(not(target_arch = "wasm32"))]

#[spacetimedb::table(accessor = item)]
struct Item {
    id: u32,
}

#[spacetimedb::view(accessor = visible, public)]
fn visible(_: &spacetimedb::ViewContext) -> Vec<Item> {
    vec![]
}

#[test]
fn view_is_unsupported() {
    assert_eq!(
        spacetimedb::rt::registry::Registry::load().err(),
        Some("unsupported view visible")
    );
}
