//! Answers of point lookups in saved tables, so that the next lookup needs no engine read.
//!
//! An answer ends when this Module writes a row with its key, at the end of that call, when somebody
//! else writes to the Shard, or with a reload, which starts a new `World`.
use super::live::{AnyRow, Key};
use super::world::{Active, outside_writes};
use rustc_hash::FxHashMap;
use std::any::Any;
use std::rc::Rc;

pub type Answer = Rc<[AnyRow]>;

/// Bounds the memory of all tables together. A Shard with more hot rows than this starts over.
const BYTES: usize = 64 << 20;
/// The key, the map slot and the counts of one answer. Each row adds its own.
const OVERHEAD: usize = 96;
/// Larger encoded rows are blobs. Their readers keep what they decode from them.
const BLOB: usize = 2_048;
/// A call that changes more keys than this drops every answer at its end.
const CHANGED: usize = 1_024;

/// The answers of one table.
pub struct Answers {
    outside: u64,
    rows: FxHashMap<(usize, Key), Answer>,
    /// Keys that this call wrote. A commit can move their rows, and an undo restores them.
    changed: Vec<(usize, Key)>,
    clear_at_end: bool,
}

impl Answers {
    /// `edited` when this call wrote to the table before the first answer.
    fn new(edited: bool) -> Self {
        Self {
            outside: outside_writes(),
            rows: FxHashMap::default(),
            changed: Vec::new(),
            clear_at_end: edited,
        }
    }

    pub fn end_call(&mut self) {
        if std::mem::take(&mut self.clear_at_end) {
            self.rows.clear();
        }
        for key in self.changed.drain(..) {
            self.rows.remove(&key);
        }
    }

    /// `written` for a table that this call emptied: an undo brings its rows back.
    pub fn clear(&mut self, written: bool) {
        self.rows.clear();
        self.clear_at_end |= written;
    }
}

/// The rows with this key. `read` asks the engine, and counts the bytes that the rows hold outside
/// their own size.
pub fn answer(
    a: &mut Active<'_>,
    slot: usize,
    index: usize,
    key: Key,
    read: &dyn Fn(&Active<'_>) -> (Vec<AnyRow>, usize),
) -> Answer {
    let kind = a.world.tables[slot].kind;
    // The Host deletes the row of a finished timer itself.
    if kind.scheduled {
        return read(a).0.into();
    }
    let edited = a.world.edited(slot);
    let held = a.world.tables[slot].held.get_or_insert_with(|| Answers::new(edited));
    if held.outside != outside_writes() {
        held.outside = outside_writes();
        held.rows.clear();
    }
    let key = (index, key);
    if let Some(rows) = held.rows.get(&key).cloned() {
        #[cfg(debug_assertions)]
        {
            let bytes = |rows: &[AnyRow]| rows.iter().map(|row| kind.bytes(&**row)).collect::<Vec<_>>();
            assert!(bytes(&rows) == bytes(&read(a).0), "stale rows of {}", kind.name);
        }
        return rows;
    }
    let (rows, bytes) = read(a);
    let rows = Answer::from(rows);
    if bytes > BLOB {
        return rows;
    }
    // Dropped answers still count, so this is an upper bound.
    a.world.held_bytes += OVERHEAD + bytes + rows.len() * (kind.size + OVERHEAD);
    if a.world.held_bytes > BYTES {
        a.world.held_bytes = 0;
        for held in a.world.tables.iter_mut().filter_map(|table| table.held.as_mut()) {
            held.clear(false);
        }
    }
    if let Some(held) = &mut a.world.tables[slot].held {
        held.rows.insert(key, rows.clone());
    }
    rows
}

/// Whether a write to this table has to name its rows.
pub fn any(a: &Active<'_>, slot: usize) -> bool {
    a.world.tables[slot].held.is_some()
}

/// Call before a write with each row that it removes, and after it with the row that it added.
pub fn changed(a: &mut Active<'_>, slot: usize, row: &dyn Any) {
    let bound = &mut a.world.tables[slot];
    let Some(held) = &mut bound.held else {
        return;
    };
    if held.clear_at_end && held.rows.is_empty() {
        return;
    }
    for index in 0..bound.kind.indexes.len() {
        let key = (index, (bound.kind.key)(row, index));
        held.rows.remove(&key);
        if !held.clear_at_end {
            held.changed.push(key);
        }
    }
    held.clear_at_end |= held.changed.len() > CHANGED;
}
