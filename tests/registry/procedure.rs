#![cfg(not(target_arch = "wasm32"))]

#[spacetimedb::procedure]
fn request(_: &mut spacetimedb::ProcedureContext) -> u32 {
    1
}

#[test]
fn procedure_is_unsupported() {
    assert_eq!(
        spacetimedb::rt::registry::Registry::load().err(),
        Some("unsupported procedure request")
    );
}
