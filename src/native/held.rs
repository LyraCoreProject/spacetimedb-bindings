//! Answers of point lookups in saved tables, so that the next lookup needs no engine read.
//!
//! An answer ends when this Module writes a row with its key, at the end of that call, when somebody
//! else writes to the Shard, or with a reload, which starts a new `World`.
use super::live::Key;
use super::world::{Active, outside_writes};
use crate::Table;
use rustc_hash::FxHashMap;
use std::any::Any;
use std::rc::Rc;

pub type Answer<R> = Rc<[Rc<R>]>;

/// Bounds the memory of all tables together. A Shard with more hot rows than this starts over.
const BYTES: usize = 64 << 20;
/// The key, the map slot and the counts of one answer. Each row adds its own.
const OVERHEAD: usize = 96;
/// Larger encoded rows are blobs. Their readers keep what they decode from them.
const BLOB: usize = 2_048;
/// A call that changes more keys than this drops every answer at its end.
const CHANGED: usize = 1_024;

pub trait Held: Any {
    fn end_call(&mut self);
    /// `written` for a table that this call emptied: an undo brings its rows back.
    fn clear(&mut self, written: bool);
}

struct Answers<R> {
    outside: u64,
    rows: FxHashMap<(usize, Key), Answer<R>>,
    /// Keys that this call wrote. A commit can move their rows, and an undo restores them.
    changed: Vec<(usize, Key)>,
    clear_at_end: bool,
}

impl<R: 'static> Held for Answers<R> {
    fn end_call(&mut self) {
        if std::mem::take(&mut self.clear_at_end) {
            self.rows.clear();
        }
        for key in self.changed.drain(..) {
            self.rows.remove(&key);
        }
    }

    fn clear(&mut self, written: bool) {
        self.rows.clear();
        self.clear_at_end |= written;
    }
}

impl<R: 'static> Answers<R> {
    fn of(held: &mut Option<Box<dyn Held>>, edited: bool) -> &mut Self {
        let held = held.get_or_insert_with(|| {
            Box::new(Self {
                outside: outside_writes(),
                rows: FxHashMap::default(),
                changed: Vec::new(),
                clear_at_end: edited,
            })
        });
        let held: &mut dyn Any = &mut **held;
        held.downcast_mut().expect("one row type for each table")
    }
}

/// The rows with this key. `read` asks the engine, and counts the bytes that the rows hold outside
/// their own size.
pub fn answer<T: Table>(
    a: &mut Active<'_>,
    index: usize,
    key: Key,
    read: impl Fn(&Active<'_>) -> (Vec<T::Row>, usize),
) -> Answer<T::Row> {
    let read = |a: &Active<'_>| {
        let (rows, bytes) = read(a);
        (rows.into_iter().map(Rc::new).collect::<Answer<_>>(), bytes)
    };
    // The Host deletes the row of a finished timer itself.
    if T::SCHEDULE.is_some() {
        return read(a).0;
    }
    let slot = T::slot();
    let edited = a.world.edited(slot);
    let held = Answers::<T::Row>::of(&mut a.world.tables[slot].held, edited);
    if held.outside != outside_writes() {
        held.outside = outside_writes();
        held.rows.clear();
    }
    let key = (index, key);
    if let Some(rows) = held.rows.get(&key).cloned() {
        #[cfg(debug_assertions)]
        {
            let bytes = |rows: &Answer<T::Row>| {
                rows.iter()
                    .map(|r| crate::bsatn::to_vec(&**r).unwrap())
                    .collect::<Vec<_>>()
            };
            assert!(bytes(&rows) == bytes(&read(a).0), "stale rows of {}", T::TABLE_NAME);
        }
        return rows;
    }
    let (rows, bytes) = read(a);
    if bytes > BLOB {
        return rows;
    }
    // Dropped answers still count, so this is an upper bound.
    a.world.held_bytes += OVERHEAD + bytes + rows.len() * (size_of::<T::Row>() + OVERHEAD);
    if a.world.held_bytes > BYTES {
        a.world.held_bytes = 0;
        for held in a.world.tables.iter_mut().filter_map(|table| table.held.as_mut()) {
            held.clear(false);
        }
    }
    Answers::of(&mut a.world.tables[slot].held, edited)
        .rows
        .insert(key, rows.clone());
    rows
}

/// Whether a write to this table has to name its rows.
pub fn any<T: Table>(a: &Active<'_>) -> bool {
    a.world.tables[T::slot()].held.is_some()
}

/// Call before a write with the rows that it removes, and after it with the row that it added.
pub fn changed<'r, T: Table>(a: &mut Active<'_>, rows: impl IntoIterator<Item = &'r T::Row>)
where
    T::Row: 'r,
{
    if !any::<T>(a) {
        return;
    }
    let held = Answers::<T::Row>::of(&mut a.world.tables[T::slot()].held, true);
    for row in rows {
        if held.clear_at_end && held.rows.is_empty() {
            return;
        }
        for index in 0..T::INDEXES.len() {
            let key = (index, T::key(row, index));
            held.rows.remove(&key);
            if !held.clear_at_end {
                held.changed.push(key);
            }
        }
        held.clear_at_end |= held.changed.len() > CHANGED;
    }
}
