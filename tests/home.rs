#![cfg(not(target_arch = "wasm32"))]

//! A live table whose facts live in a type of the rules.

mod host;

use host::World;
use spacetimedb::native::abi::{ADDED, DELETE, INSERT, OVERFLOW, REMOVED, UNIQUE};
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
    assert!(!dots.on_write(|_, _| ()));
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
