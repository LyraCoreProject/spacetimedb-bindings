#![cfg(not(target_arch = "wasm32"))]

//! Rules with two saved tables.

mod host;

use host::World;
use spacetimedb::{ReducerContext, reducer, table};
use std::cell::RefCell;
use std::rc::Rc;

unsafe extern "C" {
    fn lyracore_limit_drops_v1() -> u64;
}

#[table(accessor = label)]
struct Label {
    #[primary_key]
    id: u32,
    text: String,
}

#[table(accessor = note)]
struct Note {
    #[primary_key]
    id: u32,
    text: String,
}

thread_local! {
    static SEEN: RefCell<Vec<Rc<Label>>> = RefCell::default();
}

#[reducer]
fn see_label(ctx: &ReducerContext, id: u32) {
    let label = ctx.db.label().id().find_shared(id).unwrap();
    SEEN.with_borrow_mut(|seen| seen.push(label));
}

#[reducer]
fn read_note(ctx: &ReducerContext, id: u32) {
    assert!(ctx.db.note().id().find(id).is_some());
}

#[reducer]
fn write_note(ctx: &ReducerContext, id: u32) {
    let note = ctx.db.note().id().find(id).unwrap();
    ctx.db.note().id().update(note);
}

/// Whether the label from the first call is still held.
fn holds_label(world: &World) -> bool {
    world.call("see_label", 1);
    SEEN.with_borrow(|seen| Rc::ptr_eq(&seen[0], seen.last().unwrap()))
}

#[test]
fn one_row_that_changes_again_and_again_never_reaches_the_limit() {
    let world = World::open();
    world.call("see_label", 1);
    for _ in 0..80_000 {
        world.call("write_note", 1);
    }
    assert!(holds_label(&world));
}

#[test]
fn at_the_limit_only_the_largest_table_is_read_again() {
    let world = World::open();
    world.call("see_label", 1);
    for id in 0..80_000 {
        world.call("read_note", id);
    }
    assert!(holds_label(&world));
    assert!(unsafe { lyracore_limit_drops_v1() } >= 1);
    assert_eq!(unsafe { lyracore_limit_drops_v1() }, 0);
}
