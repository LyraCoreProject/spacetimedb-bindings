#![cfg(not(target_arch = "wasm32"))]

//! A live table whose facts live in a type of the rules.

mod host;

use host::World;
use std::cell::Cell;
use spacetimedb::native::abi::{ADDED, DELETE, FAILURE, INSERT, OVERFLOW, REMOVED, UNIQUE};
use spacetimedb::native::live::{Home, HomeTable};
use spacetimedb::{Errno, ReducerContext, Table, reducer, table};

#[table(accessor = volatile_dot, home = Dots, index(accessor = by_x, btree(columns = [x])))]
struct Dot {
    #[primary_key]
    #[auto_inc]
    id: u32,
    x: u32,
}

#[table(accessor = volatile_line)]
struct Line {
    #[primary_key]
    id: u32,
}

thread_local! {
    /// How often something asked for all rows.
    static ASKED: Cell<u32> = const { Cell::new(0) };
    /// The home gives its first row twice, with another x.
    static TWICE: Cell<bool> = const { Cell::new(false) };
}

/// The x of each id, and what this call changed: the id and its x before.
#[derive(Default)]
struct Dots {
    x: Vec<Option<u32>>,
    journal: Vec<(usize, Option<u32>)>,
}

impl Dots {
    fn set(&mut self, id: u32, x: Option<u32>) {
        let id = id as usize;
        if id >= self.x.len() {
            self.x.resize(id + 1, None);
        }
        self.journal.push((id, self.x[id]));
        self.x[id] = x;
    }
}

impl Home for Dots {
    type Row = Dot;

    fn all(&self, each: &mut dyn FnMut(&Dot)) {
        ASKED.set(ASKED.get() + 1);
        if TWICE.get() {
            each(&Dot { id: 0, x: 1 });
        }
        for (id, x) in self.x.iter().enumerate() {
            if let Some(x) = *x {
                each(&Dot { id: id as u32, x });
            }
        }
    }

    fn write(&mut self, before: Option<&Dot>, after: Option<&Dot>) -> Result<(), Errno> {
        if let Some(dot) = before {
            self.set(dot.id, None);
        }
        if let Some(dot) = after {
            if dot.id > 1_000 {
                return Err(Errno::AUTO_INC_OVERFLOW);
            }
            if self.x.get(dot.id as usize).is_some_and(Option::is_some) {
                return Err(Errno::UNIQUE_ALREADY_EXISTS);
            }
            self.set(dot.id, Some(dot.x));
        }
        Ok(())
    }

    fn changes(&self, each: &mut dyn FnMut(Option<&Dot>, Option<&Dot>)) {
        let row = |id, x: Option<u32>| x.map(|x| Dot { id, x });
        for (i, &(id, before)) in self.journal.iter().enumerate() {
            let first = self.journal[..i].iter().all(|earlier| earlier.0 != id);
            if first && before != self.x[id] {
                each(row(id as u32, before).as_ref(), row(id as u32, self.x[id]).as_ref());
            }
        }
    }

    fn end(&mut self, commit: bool) {
        while let Some((id, x)) = self.journal.pop() {
            if !commit {
                self.x[id] = x;
            }
        }
    }
}

#[reducer]
fn fill(ctx: &ReducerContext, count: u32) {
    let dots = ctx.db.volatile_dot();
    let revision = dots.revision();
    dots.home_mut(|dots| (0..count).for_each(|id| dots.set(id, Some(10 * id))));
    assert_ne!(revision, dots.revision());
    assert_eq!(dots.count(), u64::from(count));
}

/// The rows that `clear` made must not outlive the next change.
#[reducer]
fn clear_and_set(ctx: &ReducerContext, id: u32) {
    let dots = ctx.db.volatile_dot();
    assert_eq!(dots.clear(), 3);
    dots.home_mut(|dots| dots.set(id, Some(7)));
    assert_eq!(dots.count(), 1);
}

#[reducer]
fn clear(ctx: &ReducerContext, count: u32) {
    assert_eq!(ctx.db.volatile_dot().clear(), u64::from(count));
}

#[reducer]
fn watch(ctx: &ReducerContext, _id: u32) {
    ctx.db.volatile_dot().on_write(|_, _| ());
}

#[reducer]
fn change(ctx: &ReducerContext, id: u32) {
    let dots = ctx.db.volatile_dot();
    dots.home_mut(|dots| dots.set(id, Some(7)));
    dots.home_mut(|dots| dots.set(id, None));
}

/// Moves one dot, deletes the next one, and ends as it began for the third.
#[reducer]
fn change_three(ctx: &ReducerContext, id: u32) {
    ctx.db.volatile_dot().home_mut(|dots| {
        dots.set(id, None);
        dots.set(id, Some(7));
        dots.set(id + 1, None);
        dots.set(id + 2, None);
        dots.set(id + 2, Some(10 * (id + 2)));
    });
}

#[reducer]
fn panic_in_a_change(ctx: &ReducerContext, id: u32) {
    ctx.db.volatile_dot().home_mut(|dots| {
        dots.set(id, None);
        spacetimedb::trap("in the middle of a change");
    });
}

#[reducer]
fn expect_x(ctx: &ReducerContext, id: u32) {
    let x = ctx.db.volatile_dot().home(|dots| dots.x[id as usize]);
    assert_eq!(x, Some(10 * id));
}

#[reducer]
fn add_two(ctx: &ReducerContext, x: u32) {
    let dots = ctx.db.volatile_dot();
    for _ in 0..2 {
        let new = dots.numbered(Dot { id: 0, x });
        dots.home_mut(|dots| dots.set(new.id, Some(new.x)));
    }
}

fn row(id: u32, x: u32) -> Vec<u8> {
    [id.to_le_bytes(), x.to_le_bytes()].concat()
}

fn filled() -> World {
    let world = World::open();
    world.call("fill", 3);
    world
}

const FILLED: [(u32, u32); 3] = [(0, 0), (1, 10), (2, 20)];

fn assert_rows(world: &World, expected: &[(u32, u32)]) {
    let expected = Vec::from_iter(expected.iter().map(|&(id, x)| row(id, x)));
    assert_eq!(world.rows("volatile_dot"), expected);
    assert_eq!(world.count("volatile_dot"), expected.len() as u64);
}

#[test]
fn sql_reads_and_writes_the_facts_as_rows() {
    let world = filled();
    assert_rows(&world, &FILLED);

    assert_eq!(world.sql("volatile_dot", INSERT, &row(5, 50)), Ok(0));
    assert_eq!(world.sql("volatile_dot", DELETE, &row(0, 0)), Ok(1));
    assert_eq!(world.sql("volatile_dot", DELETE, &row(1, 11)), Ok(0));
    assert_rows(&world, &[(1, 10), (2, 20), (5, 50)]);

    assert_eq!(world.sql("volatile_dot", INSERT, &row(1, 11)), Err(UNIQUE));
    assert_eq!(world.sql("volatile_dot", INSERT, &row(1_001, 11)), Err(OVERFLOW));
    assert_rows(&world, &[(1, 10), (2, 20), (5, 50)]);
    world.call("expect_x", 5);
}

#[test]
fn a_reader_that_fails_gets_no_more_rows() {
    assert_eq!(filled().rows_for_a_reader_that_fails("volatile_dot"), (FAILURE, 1));
}

#[test]
fn one_statement_makes_the_rows_once() {
    let world = World::open();
    world.call("fill", 50);
    let before = ASKED.get();
    let rows = Vec::from_iter((0..50).map(|id| row(id, 10 * id)));
    assert_eq!(world.statement("volatile_dot", DELETE, &rows), Ok(50));
    assert_eq!(ASKED.get(), before + 1);
    assert_rows(&world, &[]);
    assert_eq!(world.statement("volatile_dot", INSERT, &rows[1..4]), Ok(0));
    assert_rows(&world, &[(1, 10), (2, 20), (3, 30)]);
}

#[test]
fn rows_for_sql_do_not_outlive_a_change_or_an_undo() {
    let world = filled();
    for reducer in ["clear", "clear_and_set"] {
        world.call_and_undo(reducer, 3);
        assert_rows(&world, &FILLED);
    }
    assert_eq!(world.statement("volatile_dot", INSERT, &[row(5, 50), row(1, 11)]), Err(UNIQUE));
    assert_rows(&world, &FILLED);
    world.call("clear_and_set", 1);
    assert_rows(&world, &[(1, 7)]);
}

#[test]
fn two_rows_with_one_key_are_an_error_for_sql() {
    let world = filled();
    TWICE.set(true);
    assert_eq!(world.sql("volatile_dot", INSERT, &row(5, 50)), Err(UNIQUE));
    TWICE.set(false);
    assert_eq!(world.sql("volatile_dot", INSERT, &row(5, 50)), Ok(0));
    assert_rows(&world, &[(0, 0), (1, 10), (2, 20), (5, 50)]);
}

#[test]
fn nobody_can_watch_the_rows_of_a_home() {
    World::open().call_that_panics("watch", 0);
}

#[test]
fn a_rule_and_sql_number_new_rows_from_one_sequence() {
    let world = World::open();
    world.call("add_two", 7);
    // The Host takes the number of an SQL insert before it calls the rules.
    let id = host::next_number() as u32;
    assert_eq!(world.sql("volatile_dot", INSERT, &row(id, 9)), Ok(0));
    world.call("add_two", 8);
    assert_rows(&world, &[(1, 7), (2, 7), (3, 9), (4, 8), (5, 8)]);
}

#[test]
fn a_call_that_fails_leaves_the_facts_as_they_were() {
    let world = filled();
    world.call_and_undo("change", 1);
    world.call("expect_x", 1);
    world.call_that_traps("panic_in_a_change", 1);
    world.call("expect_x", 1);
    assert_rows(&world, &FILLED);
}

#[test]
fn the_host_gets_the_changes_of_a_table_that_it_reads() {
    let world = filled();
    let changes = world.changes("change_three", 0, "volatile_dot");
    assert_eq!(changes.tables, [("volatile_dot", 0, 0, 0)]);
    let expected = [(REMOVED, row(0, 0)), (ADDED, row(0, 7)), (REMOVED, row(1, 10))];
    assert_eq!(changes.rows, expected);

    let unread = world.changes("fill", 3, "volatile_line");
    assert_eq!(unread.tables, [("volatile_dot", 0, 0, 0)]);
    assert_eq!(unread.rows, []);
}

#[test]
fn a_new_world_takes_the_rows_over() {
    let (old, new) = (filled(), World::open());
    new.import("volatile_dot", &old.rows("volatile_dot"));
    assert_rows(&new, &FILLED);
    new.call("expect_x", 2);
    new.call("change", 2);
    assert_rows(&new, &FILLED[..2]);
}
