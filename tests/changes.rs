#![cfg(not(target_arch = "wasm32"))]

//! The Host gets the numbers of every changed live table, and the rows of those that it reads.

mod host;

use host::World;
use spacetimedb::native::abi::{ADDED, EVENT, REMOVED};
use spacetimedb::{ReducerContext, Table, reducer, table};

#[table(accessor = volatile_place)]
struct Place {
    #[primary_key]
    id: u32,
    x: u32,
}

#[table(accessor = shout, event)]
struct Shout {
    id: u32,
}

#[reducer]
fn fill(ctx: &ReducerContext, count: u32) {
    for id in 0..count {
        ctx.db.volatile_place().insert(Place { id, x: 0 });
        ctx.db.shout().insert(Shout { id });
    }
}

#[reducer]
fn change(ctx: &ReducerContext, id: u32) {
    let places = ctx.db.volatile_place().id();
    places.update(Place { id, x: 1 });
    places.update(Place { id, x: 2 });
    places.delete(id + 1);
}

#[reducer]
fn change_nothing(ctx: &ReducerContext, id: u32) {
    let places = ctx.db.volatile_place().id();
    let place = places.find(id).unwrap();
    places.delete(id);
    ctx.db.volatile_place().insert(place);
}

fn row(id: u32, x: u32) -> Vec<u8> {
    [id.to_le_bytes(), x.to_le_bytes()].concat()
}

#[test]
fn a_table_that_nobody_reads_gives_only_numbers() {
    let world = World::open();

    let filled = world.changes("fill", 3, "shout");
    assert_eq!(filled.tables, [("volatile_place", 3, 3, 0), ("shout", 0, 3, 0)]);
    let shouts = (0..3u32).map(|id| (EVENT, id.to_le_bytes().to_vec()));
    assert_eq!(filled.rows, Vec::from_iter(shouts));

    let changed = world.changes("change", 1, "shout");
    assert_eq!(changed.tables, [("volatile_place", 2, 1, 2)]);
    assert_eq!(changed.rows, []);
}

#[test]
fn a_table_that_the_host_reads_gives_its_net_rows() {
    let world = World::open();
    world.call("fill", 3);

    let changed = world.changes("change", 1, "volatile_place");
    assert_eq!(changed.tables, [("volatile_place", 2, 1, 2)]);
    let mut rows = changed.rows;
    rows.sort_unstable();
    let expected = [(ADDED, row(1, 2)), (REMOVED, row(1, 0)), (REMOVED, row(2, 0))];
    assert_eq!(rows, expected);
}

#[test]
fn a_table_without_net_changes_is_not_named() {
    let world = World::open();
    world.call("fill", 3);

    assert_eq!(world.changes("change_nothing", 1, "volatile_place").tables, []);
}
