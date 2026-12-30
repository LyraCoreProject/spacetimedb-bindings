#![cfg(not(target_arch = "wasm32"))]

//! Rules that watch a live table and a saved one, and register again when [`native::watchers`] changes.

mod host;

use host::World;
use spacetimedb::{ReducerContext, Table, native, reducer, table};
use std::cell::{Cell, RefCell};

#[table(accessor = volatile_mark)]
struct Mark {
    #[primary_key]
    id: u32,
    count: u32,
}

#[table(accessor = note)]
struct Note {
    #[primary_key]
    id: u32,
    text: String,
}

thread_local! {
    static WATCHES: Cell<u64> = const { Cell::new(0) };
    static MARKS: RefCell<Vec<(Option<u32>, Option<u32>)>> = RefCell::default();
    static NOTES: Cell<u32> = const { Cell::new(0) };
}

fn watch(ctx: &ReducerContext) {
    if WATCHES.replace(native::watchers()) != native::watchers() {
        ctx.db.volatile_mark().on_write(|before, after| {
            let counts = (before.map(|mark| mark.count), after.map(|mark| mark.count));
            MARKS.with_borrow_mut(|marks| marks.push(counts));
        });
        ctx.db.note().on_write(|_, _| NOTES.set(NOTES.get() + 1));
    }
}

fn write(ctx: &ReducerContext, id: u32) {
    let marks = ctx.db.volatile_mark().id();
    match marks.find(id) {
        Some(mark) => drop(marks.update(Mark {
            count: mark.count + 1,
            ..mark
        })),
        None => drop(ctx.db.volatile_mark().insert(Mark { id, count: 0 })),
    }
    let note = ctx.db.note().id().find(id).unwrap();
    ctx.db.note().id().update(note);
}

#[reducer]
fn watch_and_write(ctx: &ReducerContext, id: u32) {
    watch(ctx);
    write(ctx, id);
}

#[reducer]
fn only_write(ctx: &ReducerContext, id: u32) {
    write(ctx, id);
}

/// What the watchers heard in one call. A saved table tells of the write and of the end of the call.
fn heard(world: &World, reducer: &str) -> (Vec<(Option<u32>, Option<u32>)>, u32) {
    MARKS.take();
    NOTES.set(0);
    world.call(reducer, 1);
    (MARKS.take(), NOTES.get())
}

#[test]
fn each_write_is_heard_once() {
    let world = World::open();
    assert_eq!(heard(&world, "watch_and_write"), (vec![(None, Some(0))], 2));
    assert_eq!(heard(&world, "watch_and_write"), (vec![(Some(0), Some(1))], 2));
    assert_eq!(heard(&world, "only_write"), (vec![(Some(1), Some(2))], 2));
}

#[test]
fn a_write_from_outside_keeps_the_watchers() {
    let world = World::open();
    heard(&world, "watch_and_write");
    native::outside_write();
    assert_eq!(heard(&world, "watch_and_write"), (vec![(Some(0), Some(1))], 2));
}

#[test]
fn a_patch_drops_the_old_watchers_and_the_rules_register_again() {
    let world = World::open();
    heard(&world, "watch_and_write");
    native::drop_watchers();
    assert_eq!(heard(&world, "only_write"), (vec![], 0));
    assert_eq!(heard(&world, "watch_and_write"), (vec![(Some(1), Some(2))], 2));
}

#[test]
fn another_world_on_the_same_thread_gets_its_own_watchers() {
    let first = World::open();
    heard(&first, "watch_and_write");
    let second = World::open();
    assert_eq!(heard(&second, "watch_and_write"), (vec![(None, Some(0))], 2));
    assert_eq!(heard(&first, "watch_and_write"), (vec![(Some(0), Some(1))], 2));
    assert_eq!(heard(&second, "watch_and_write"), (vec![(Some(0), Some(1))], 2));
}
