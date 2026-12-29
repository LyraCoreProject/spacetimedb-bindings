//! Answers of point lookups in saved tables, so that the next lookup needs no engine read.
//!
//! An answer ends when this Module writes a row with its key, at the end of that call, when somebody
//! else writes to the Shard, or with a reload, which starts a new `World`.
use super::live::Key;
use super::world::{Active, Bound, outside_writes};
use crate::Table;
use rustc_hash::FxHashMap;
use std::any::Any;
use std::cell::Cell;
use std::rc::Rc;

pub type Answer<R> = Rc<[Rc<R>]>;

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

pub trait Held: Any {
    fn bytes(&self) -> usize;
    fn end_call(&mut self);
    /// `written` for a table that this call emptied: an undo brings its rows back.
    fn clear(&mut self, written: bool);
}

type AnswerKey = (usize, Key);

/// Answers, and the memory of each one and of all.
struct Kept<R> {
    rows: FxHashMap<AnswerKey, (Answer<R>, usize)>,
    bytes: usize,
}

impl<R> Kept<R> {
    fn insert(&mut self, key: AnswerKey, rows: Answer<R>, bytes: usize) {
        self.bytes += bytes;
        if let Some((_, old)) = self.rows.insert(key, (rows, bytes)) {
            self.bytes -= old;
        }
    }

    fn remove(&mut self, key: &AnswerKey) {
        if let Some((_, bytes)) = self.rows.remove(key) {
            self.bytes -= bytes;
        }
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.bytes = 0;
    }
}

struct Answers<R> {
    outside: u64,
    kept: Kept<R>,
    /// Keys that this call wrote. A commit can move their rows, and an undo restores them.
    changed: Vec<AnswerKey>,
    clear_at_end: bool,
}

impl<R: 'static> Held for Answers<R> {
    fn bytes(&self) -> usize {
        self.kept.bytes
    }

    fn end_call(&mut self) {
        if std::mem::take(&mut self.clear_at_end) {
            self.kept.clear();
        }
        for key in self.changed.drain(..) {
            self.kept.remove(&key);
        }
    }

    fn clear(&mut self, written: bool) {
        self.kept.clear();
        self.clear_at_end |= written;
    }
}

impl<R: 'static> Answers<R> {
    fn new(edited: bool) -> Self {
        let kept = Kept {
            rows: FxHashMap::default(),
            bytes: 0,
        };
        Self {
            outside: outside_writes(),
            kept,
            changed: Vec::new(),
            clear_at_end: edited,
        }
    }

    fn of(held: &mut Option<Box<dyn Held>>, edited: bool) -> &mut Self {
        let held = held.get_or_insert_with(|| Box::new(Self::new(edited)));
        let held: &mut dyn Any = &mut **held;
        held.downcast_mut().expect("one row type for each table")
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
    let bytes = |table: &Bound| table.held.as_ref().map_or(0, |held| held.bytes());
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
        held.kept.clear();
    }
    let key = (index, key);
    if let Some((rows, _)) = held.kept.rows.get(&key).cloned() {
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
    let bytes = OVERHEAD + bytes + rows.len() * (size_of::<T::Row>() + OVERHEAD);
    Answers::of(&mut a.world.tables[slot].held, edited)
        .kept
        .insert(key, rows.clone(), bytes);
    // Counts no answer that went away, so the tables count again before one of them is dropped.
    a.world.held_bytes += bytes;
    if a.world.held_bytes > BYTES {
        a.world.held_bytes = make_room(&mut a.world.tables);
    }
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
        if held.clear_at_end && held.kept.rows.is_empty() {
            return;
        }
        held.change((0..T::INDEXES.len()).map(|index| (index, T::key(row, index))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> AnswerKey {
        (0, Key::from(&n))
    }

    fn read(held: &mut Answers<u8>, n: u8) {
        held.kept.insert(key(n), [Rc::new(n)].into(), 100 + usize::from(n));
    }

    #[test]
    fn the_count_holds_no_answer_that_went_away() {
        let mut held = Answers::new(false);
        read(&mut held, 1);
        read(&mut held, 2);
        assert_eq!(held.bytes(), 203);
        for _ in 0..3 {
            held.change([key(1)].into_iter());
            assert_eq!(held.bytes(), 102);
            // The call reads its own row, twice.
            read(&mut held, 1);
            read(&mut held, 1);
            assert_eq!(held.bytes(), 203);
            // A commit and an undo end the call alike.
            held.end_call();
            assert_eq!(held.bytes(), 102);
            read(&mut held, 1);
            assert_eq!(held.bytes(), 203);
        }
        held.clear(true);
        assert_eq!(held.bytes(), 0);
        read(&mut held, 1);
        held.end_call();
        assert_eq!(held.bytes(), 0);
    }
}
