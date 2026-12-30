//! Answers of point lookups in saved tables, so that the next lookup needs no engine read.
//!
//! An answer ends when this Module writes a row with its key, at the end of that call, when somebody
//! else writes to the Shard, or with a reload, which starts a new `World`.
use super::live::{AnyRow, Key};
use super::world::{Active, Bound};
use rustc_hash::FxHashMap;
use std::any::Any;
use std::cell::Cell;
use std::ops::Deref;
use std::rc::Rc;

/// The rows of one lookup. A single row, the common case, needs no list.
#[derive(Clone)]
pub enum Answer {
    One(AnyRow),
    Rows(Rc<[AnyRow]>),
}

impl From<Vec<AnyRow>> for Answer {
    fn from(mut rows: Vec<AnyRow>) -> Self {
        match rows.len() {
            1 => Self::One(rows.remove(0)),
            _ => Self::Rows(rows.into()),
        }
    }
}

impl Deref for Answer {
    type Target = [AnyRow];

    #[inline]
    fn deref(&self) -> &[AnyRow] {
        match self {
            Self::One(row) => std::slice::from_ref(row),
            Self::Rows(rows) => rows,
        }
    }
}

/// Bounds the memory of all tables together.
const BYTES: usize = 64 << 20;
/// The key, the map slot and the counts of one answer. Each row adds its own.
const OVERHEAD: usize = 96;
/// Larger encoded rows are blobs. Their readers keep what they decode from them.
const BLOB: usize = 2_048;
/// A call that changes more keys than this drops every answer at its end.
const CHANGED: usize = 1_024;

thread_local! {
    static LIMIT_DROPS: Cell<u64> = const { Cell::new(0) };
}

/// How many tables lost their answers to the limit since the Host last asked.
#[unsafe(no_mangle)]
extern "C" fn lyracore_limit_drops_v1() -> u64 {
    LIMIT_DROPS.take()
}

/// The position of an index and a key in it.
pub enum AnswerKey {
    Number((usize, u64)),
    Other((usize, Key)),
}

impl AnswerKey {
    pub fn new(index: usize, key: Key) -> Self {
        match key.number() {
            Some(number) => Self::Number((index, number)),
            None => Self::Other((index, key)),
        }
    }
}

/// Answers, and the memory of each one and of all. Most keys are a number, and a map with small keys
/// takes fewer cache lines for each lookup.
#[derive(Default)]
struct Kept {
    numbers: FxHashMap<(usize, u64), (Answer, usize)>,
    others: FxHashMap<(usize, Key), (Answer, usize)>,
    bytes: usize,
}

impl Kept {
    fn get(&self, key: &AnswerKey) -> Option<&Answer> {
        let found = match key {
            AnswerKey::Number(key) => self.numbers.get(key),
            AnswerKey::Other(key) => self.others.get(key),
        };
        found.map(|(rows, _)| rows)
    }

    fn insert(&mut self, key: AnswerKey, rows: Answer, bytes: usize) {
        self.bytes += bytes;
        let old = match key {
            AnswerKey::Number(key) => self.numbers.insert(key, (rows, bytes)),
            AnswerKey::Other(key) => self.others.insert(key, (rows, bytes)),
        };
        self.bytes -= old.map_or(0, |(_, bytes)| bytes);
    }

    fn remove(&mut self, key: &AnswerKey) {
        let old = match key {
            AnswerKey::Number(key) => self.numbers.remove(key),
            AnswerKey::Other(key) => self.others.remove(key),
        };
        self.bytes -= old.map_or(0, |(_, bytes)| bytes);
    }

    fn is_empty(&self) -> bool {
        self.numbers.is_empty() && self.others.is_empty()
    }

    fn clear(&mut self) {
        self.numbers.clear();
        self.others.clear();
        self.bytes = 0;
    }
}

/// The answers of one table.
pub struct Answers {
    outside: u64,
    kept: Kept,
    /// Keys that this call wrote. A commit can move their rows, and an undo restores them.
    changed: Vec<AnswerKey>,
    clear_at_end: bool,
}

impl Answers {
    /// `edited` when this call wrote to the table before the first answer.
    fn new(outside: u64, edited: bool) -> Self {
        Self {
            outside,
            kept: Kept::default(),
            changed: Vec::new(),
            clear_at_end: edited,
        }
    }

    pub fn end_call(&mut self) {
        if std::mem::take(&mut self.clear_at_end) {
            self.kept.clear();
        }
        for key in self.changed.drain(..) {
            self.kept.remove(&key);
        }
    }

    /// `written` for a table that this call emptied: an undo brings its rows back.
    pub fn clear(&mut self, written: bool) {
        self.kept.clear();
        self.clear_at_end |= written;
    }

    /// This call writes the rows with these keys.
    fn change(&mut self, keys: impl Iterator<Item = AnswerKey>) {
        for key in keys {
            self.kept.remove(&key);
            if !self.clear_at_end {
                self.changed.push(key);
            }
        }
        self.clear_at_end |= self.changed.len() > CHANGED;
    }
}

/// Drops the answers of the largest tables until the rest fits. Returns what the rest holds.
fn make_room(tables: &mut [Bound]) -> usize {
    let bytes = |table: &Bound| table.held.as_ref().map_or(0, |held| held.kept.bytes);
    loop {
        let total: usize = tables.iter().map(bytes).sum();
        if total <= BYTES {
            return total;
        }
        // A table that starts again in this call drops what it reads now at the end.
        let largest = tables.iter_mut().max_by_key(|table| bytes(table));
        largest.expect("some table holds this").held = None;
        LIMIT_DROPS.set(LIMIT_DROPS.get() + 1);
    }
}

/// The rows with this key. `read` asks the engine, and counts the bytes that the rows hold outside
/// their own size.
pub fn answer(
    a: &mut Active<'_>,
    slot: usize,
    key: AnswerKey,
    read: &dyn Fn(&Active<'_>) -> (Vec<AnyRow>, usize),
) -> Answer {
    let kind = a.world.tables[slot].kind;
    // The Host deletes the row of a finished timer itself.
    if kind.scheduled {
        return read(a).0.into();
    }
    let edited = a.world.edited(slot);
    let outside = a.world.outside;
    let held = (a.world.tables[slot].held).get_or_insert_with(|| Answers::new(outside, edited));
    if held.outside != outside {
        held.outside = outside;
        held.kept.clear();
    }
    if let Some(rows) = held.kept.get(&key).cloned() {
        #[cfg(debug_assertions)]
        {
            let bytes = |rows: &[AnyRow]| {
                rows.iter()
                    .map(|row| kind.bytes(&**row))
                    .collect::<Vec<_>>()
            };
            assert!(
                bytes(&rows) == bytes(&read(a).0),
                "stale rows of {}",
                kind.name
            );
        }
        return rows;
    }
    let (rows, bytes) = read(a);
    let rows = Answer::from(rows);
    if bytes > BLOB {
        return rows;
    }
    let bytes = OVERHEAD + bytes + rows.len() * (kind.size + OVERHEAD);
    if let Some(held) = &mut a.world.tables[slot].held {
        held.kept.insert(key, rows.clone(), bytes);
    }
    // Counts no answer that went away, so the tables count again before one of them is dropped.
    a.world.held_bytes += bytes;
    if a.world.held_bytes > BYTES {
        a.world.held_bytes = make_room(&mut a.world.tables);
    }
    rows
}

/// Whether the table has answers that a write can end.
pub fn any(a: &Active<'_>, slot: usize) -> bool {
    a.world.tables[slot].held.is_some()
}

/// Call before a write with each row that it removes, and after it with the row that it added.
pub fn changed(a: &mut Active<'_>, slot: usize, row: &dyn Any) {
    let bound = &mut a.world.tables[slot];
    let Some(held) = &mut bound.held else {
        return;
    };
    if held.clear_at_end && held.kept.is_empty() {
        return;
    }
    let kind = bound.kind;
    held.change((0..kind.indexes.len()).map(|index| AnswerKey::new(index, (kind.key)(row, index))));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> AnswerKey {
        AnswerKey::new(0, Key::from(&n))
    }

    fn read(held: &mut Answers, n: u8) {
        held.kept
            .insert(key(n), Answer::One(Rc::new(n)), 100 + usize::from(n));
    }

    #[test]
    fn the_count_holds_no_answer_that_went_away() {
        let mut held = Answers::new(0, false);
        read(&mut held, 1);
        read(&mut held, 2);
        assert_eq!(held.kept.bytes, 203);
        for _ in 0..3 {
            held.change([key(1)].into_iter());
            assert_eq!(held.kept.bytes, 102);
            // The call reads its own row, twice.
            read(&mut held, 1);
            read(&mut held, 1);
            assert_eq!(held.kept.bytes, 203);
            // A commit and an undo end the call alike.
            held.end_call();
            assert_eq!(held.kept.bytes, 102);
            read(&mut held, 1);
            assert_eq!(held.kept.bytes, 203);
        }
        held.clear(true);
        assert_eq!(held.kept.bytes, 0);
        read(&mut held, 1);
        held.end_call();
        assert_eq!(held.kept.bytes, 0);
    }
}
