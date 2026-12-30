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
    static NOTES: RefCell<Vec<(Option<String>, Option<String>)>> = RefCell::default();
}

fn watch(ctx: &ReducerContext) {
    if WATCHES.replace(native::watchers()) != native::watchers() {
        ctx.db.volatile_mark().on_write(|before, after| {
            let counts = (before.map(|mark| mark.count), after.map(|mark| mark.count));
            MARKS.with_borrow_mut(|marks| marks.push(counts));
        });
        ctx.db.note().on_write(|before, after| {
            // The Host of this test starts every text with the same long one.
            let end = |note: &Note| note.text.trim_start_matches('x').to_string();
            NOTES.with_borrow_mut(|notes| notes.push((before.map(end), after.map(end))));
        });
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
    ctx.db.note().id().update(Note {
        text: note.text + "+",
        ..note
    });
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

/// Without a read before the write.
#[reducer]
fn update_note(ctx: &ReducerContext, id: u32) {
    watch(ctx);
    let text = "new".to_string();
    ctx.db.note().id().update(Note { id, text });
}

#[reducer]
fn replace_note(ctx: &ReducerContext, id: u32) {
    watch(ctx);
    ctx.db.note().id().delete(id);
    let text = "new".to_string();
    let note = ctx.db.note().insert(Note { id, text });
    ctx.db.note().delete(note);
}

#[reducer]
fn clear_notes(ctx: &ReducerContext, _id: u32) {
    watch(ctx);
    ctx.db.note().clear();
}

type Heard<T> = Vec<(Option<T>, Option<T>)>;

fn heard(world: &World, reducer: &str) -> (Heard<u32>, usize) {
    MARKS.take();
    NOTES.take();
    world.call(reducer, 1);
    (MARKS.take(), NOTES.take().len())
}

fn notes(run: impl FnOnce()) -> Heard<&'static str> {
    NOTES.take();
    run();
    let known = |text: String| {
        *["", "+", "new"]
            .iter()
            .find(|known| **known == text)
            .unwrap()
    };
    let notes = NOTES.take().into_iter();
    notes
        .map(|(before, after)| (before.map(known), after.map(known)))
        .collect()
}

#[test]
fn a_saved_table_names_the_row_before_and_after_each_write() {
    let world = World::open();
    let update = notes(|| world.call("update_note", 1));
    assert_eq!(update, [(Some(""), Some("new"))]);
    let write = notes(|| world.call("only_write", 2));
    assert_eq!(write, [(Some(""), Some("+"))]);
    let replace = notes(|| world.call("replace_note", 1));
    assert_eq!(
        replace,
        [(Some(""), None), (None, Some("new")), (Some("new"), None)]
    );
}

#[test]
fn a_saved_table_names_no_row_when_any_can_be_another() {
    let world = World::open();
    let undone = notes(|| world.call_and_undo("update_note", 1));
    assert_eq!(undone, [(Some(""), Some("new")), (None, None)]);
    assert_eq!(notes(|| world.outside_write("note")), [(None, None)]);
    assert!(notes(|| world.outside_write("volatile_mark")).is_empty());
    assert_eq!(notes(|| world.call("clear_notes", 1)), [(None, None)]);
}

#[test]
fn each_write_is_heard_once() {
    let world = World::open();
    assert_eq!(heard(&world, "watch_and_write"), (vec![(None, Some(0))], 1));
    assert_eq!(
        heard(&world, "watch_and_write"),
        (vec![(Some(0), Some(1))], 1)
    );
    assert_eq!(heard(&world, "only_write"), (vec![(Some(1), Some(2))], 1));
}

#[test]
fn a_write_from_outside_keeps_the_watchers() {
    let world = World::open();
    heard(&world, "watch_and_write");
    native::outside_write();
    assert_eq!(
        heard(&world, "watch_and_write"),
        (vec![(Some(0), Some(1))], 1)
    );
}

#[test]
fn a_patch_drops_the_old_watchers_and_the_rules_register_again() {
    let world = World::open();
    heard(&world, "watch_and_write");
    native::drop_watchers();
    assert_eq!(heard(&world, "only_write"), (vec![], 0));
    assert_eq!(
        heard(&world, "watch_and_write"),
        (vec![(Some(1), Some(2))], 1)
    );
}

#[test]
fn another_world_on_the_same_thread_gets_its_own_watchers() {
    let first = World::open();
    heard(&first, "watch_and_write");
    let second = World::open();
    assert_eq!(
        heard(&second, "watch_and_write"),
        (vec![(None, Some(0))], 1)
    );
    assert_eq!(
        heard(&first, "watch_and_write"),
        (vec![(Some(0), Some(1))], 1)
    );
    assert_eq!(
        heard(&second, "watch_and_write"),
        (vec![(Some(0), Some(1))], 1)
    );
}
