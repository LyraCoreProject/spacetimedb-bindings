//! What the table handles ask of the live and the saved tables. The generic functions only add the
//! type of the rows: one copy of the work serves every table.
use super::held::{self, Answer, AnswerKey};
use super::live::{AnyRow, Entries, Key, Query, typed, typed_ref};
use super::world::{Active, Bound, with};
use super::{Row, Scan, abi};
use crate::rt::registry::Registry;
use crate::table::{IndexId, RowSource, Rows};
use crate::{Errno, IterBuf, Serialize, Table, TableId};
use std::any::Any;
use std::rc::Rc;

thread_local! {
    static NOTES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static READ: std::cell::RefCell<std::collections::BTreeSet<&'static str>> = Default::default();
}

/// TRIAL: also tells which tables `read` asked.
pub fn tables_read<R>(read: impl FnOnce() -> R) -> (R, std::collections::BTreeSet<&'static str>) {
    let (before, outer) = (NOTES.replace(true), READ.take());
    let answer = read();
    let names = READ.replace(outer);
    NOTES.set(before);
    READ.with_borrow_mut(|outer| outer.extend(&names));
    (answer, names)
}

fn note_read(a: &Active<'_>, slot: usize) {
    if NOTES.get() {
        READ.with_borrow_mut(|names| names.insert(a.world.tables[slot].kind.name));
    }
}

/// The rows of one scan, without their type.
pub enum Found {
    Live(Entries),
    Saved(std::vec::IntoIter<AnyRow>),
    Held(Answer, usize),
}

impl Iterator for Found {
    type Item = AnyRow;

    fn next(&mut self) -> Option<AnyRow> {
        match self {
            Self::Live(rows) => rows.next(),
            Self::Saved(rows) => rows.next(),
            Self::Held(rows, next) => {
                *next += 1;
                rows.get(*next - 1).cloned()
            }
        }
    }
}

fn rows<T: Table>(found: Found) -> Rows<T::Row> {
    Rows(RowSource::Native(found, T::copy_row))
}

/// The row itself where nothing else holds it, or else a copy.
pub fn owned<R: 'static>(row: AnyRow, copy: fn(&R) -> R) -> R {
    Rc::try_unwrap(typed(row)).unwrap_or_else(|row| copy(&row))
}

fn errno(status: abi::Status) -> Errno {
    match status {
        abi::UNIQUE => Errno::UNIQUE_ALREADY_EXISTS,
        abi::MISSING => Errno::NO_SUCH_ROW,
        _ => Errno::HOST_CALL_FAILURE,
    }
}

pub fn table_id_from_name(name: &str) -> Result<TableId, Errno> {
    let slot = Registry::load()
        .unwrap()
        .tables()
        .iter()
        .position(|t| t.source_name == name || t.stored_name == name)
        .ok_or(Errno::NO_SUCH_TABLE)?;
    Ok(with(|a| TableId(a.world.tables[slot].id.0)))
}

#[inline]
pub fn table_id<T: Table>() -> TableId {
    with(|a| TableId(a.world.tables[T::slot()].id.0))
}

#[inline]
pub fn index_id<T: Table>(index: usize) -> IndexId {
    with(|a| IndexId(a.world.tables[T::slot()].indexes[index].id))
}

pub fn datastore_clear(id: TableId) -> Result<u64, Errno> {
    with(|a| {
        let slot = *a.world.slots.get(&id.0).ok_or(Errno::NO_SUCH_TABLE)?;
        let bound = &a.world.tables[slot];
        if bound.live {
            a.world.store.clear(slot)
        } else {
            let count = a
                .edit(slot, abi::CLEAR, Scan::All, &[])
                .map(|r| r.0)
                .map_err(errno);
            let bound = &mut a.world.tables[slot];
            bound.tell(None, None);
            if let Some(held) = &mut bound.held {
                held.clear(true);
            }
            count
        }
    })
}

pub fn count_table<T: Table>() -> Result<u64, Errno> {
    if known_empty::<T>() {
        return Ok(0);
    }
    with(|a| {
        let count = count_slot(a, T::slot())?;
        note_empty(a, T::slot(), count);
        Ok(count)
    })
}

/// Whether an earlier read found the table empty, and nothing wrote to it since. Most tables that a
/// call asks have no rows, so the callers ask this before they build a key.
#[inline]
pub fn known_empty<T: Table>() -> bool {
    slot_is_empty(T::slot())
}

/// One copy of this code serves every table.
#[inline(never)]
fn slot_is_empty(slot: usize) -> bool {
    with(|a| is_empty(a, slot))
}

fn is_empty(a: &Active<'_>, slot: usize) -> bool {
    note_read(a, slot);
    let empty = a.world.store.empty[slot];
    debug_assert!(
        !empty || count_slot(a, slot) == Ok(0),
        "table {slot} has rows"
    );
    empty
}

fn note_empty(a: &mut Active<'_>, slot: usize, count: u64) {
    // The Host deletes the row of a finished timer itself, and a failed call brings it back.
    if count == 0 && !a.world.tables[slot].kind.scheduled {
        a.world.store.empty[slot] = true;
    }
}

pub fn revision<T: Table>() -> u64 {
    with(|a| a.world.revision(T::slot()))
}

/// Grows with each write to a table by this Module, for a check that some work wrote nothing.
pub fn writes() -> u64 {
    with(|a| a.world.store.revision() + a.world.tables.iter().map(|bound| bound.edits).sum::<u64>())
}

pub fn on_write<T: Table>(changed: impl Fn(Option<&T::Row>, Option<&T::Row>) + 'static) {
    with(|a| {
        let bound = &mut a.world.tables[T::slot()];
        let typed = move |before: Option<&dyn Any>, after: Option<&dyn Any>| {
            changed(before.map(typed_ref), after.map(typed_ref));
        };
        if bound.live {
            a.world.store.watch(T::slot(), Box::new(typed));
        } else {
            bound.watch.push(Box::new(typed));
        }
    })
}

pub fn count(id: TableId) -> Result<u64, Errno> {
    with(|a| {
        let slot = *a.world.slots.get(&id.0).ok_or(Errno::NO_SUCH_TABLE)?;
        count_slot(a, slot)
    })
}

fn count_slot(a: &Active<'_>, slot: usize) -> Result<u64, Errno> {
    let bound = &a.world.tables[slot];
    if bound.live {
        a.world.store.count(slot)
    } else {
        a.ctx.count(bound.id).map_err(errno)
    }
}

fn saved(a: &Active<'_>, bound: &Bound, scan: Scan<'_>) -> Vec<AnyRow> {
    a.ctx
        .scan(bound.id, scan, bound.kind.page, bound.kind.saved)
        .expect("saved table scan failed")
}

/// Whether someone needs each row that a write to this saved table removes.
fn names_rows(a: &Active<'_>, slot: usize) -> bool {
    held::any(a, slot) || !a.world.tables[slot].watch.is_empty()
}

/// Rows of a saved table with this key in full. The engine takes the key as `bytes`.
fn point(
    a: &mut Active<'_>,
    slot: usize,
    index: usize,
    key: AnswerKey,
    bytes: &dyn Fn() -> IterBuf,
) -> Answer {
    let read = std::cell::Cell::new(false);
    let rows = held::answer(a, slot, key, &|a| {
        read.set(true);
        let bound = &a.world.tables[slot];
        let index = bound.indexes[index].id;
        let size = std::cell::Cell::new(0);
        let decode = |row: Row<'_>| {
            if let Row::Bsatn(bytes) = &row {
                size.set(size.get() + bytes.len());
            }
            (bound.kind.saved)(row)
        };
        let scan = Scan::Point {
            index,
            key: &bytes(),
        };
        let rows = a.ctx.scan(bound.id, scan, bound.kind.page, decode);
        (rows.expect("saved table lookup failed"), size.get())
    });
    if rows.is_empty() && read.get() {
        let count = count_slot(a, slot).expect("saved table count failed");
        note_empty(a, slot, count);
    }
    rows
}

pub fn find<T: Table>(index: usize, key: &impl Serialize) -> Option<T::Row> {
    find_shared::<T>(index, key).map(|row| T::copy_row(&row))
}

pub fn find_shared<T: Table>(index: usize, key: &impl Serialize) -> Option<Rc<T::Row>> {
    // A larger key is no number, and to build one costs time.
    let number = (size_of_val(key) <= 8).then(|| Key::from(key).number());
    let bytes = || IterBuf::serialize(key).unwrap();
    find_row(
        T::slot(),
        index,
        number.flatten(),
        &|| Key::from(key),
        &bytes,
    )
    .map(typed)
}

/// Most keys are a `number`, which goes in registers. Only a read of the engine needs the bytes.
fn find_row(
    slot: usize,
    index: usize,
    number: Option<u64>,
    key: &dyn Fn() -> Key,
    bytes: &dyn Fn() -> IterBuf,
) -> Option<AnyRow> {
    with(|a| {
        if is_empty(a, slot) {
            return None;
        }
        if !a.world.tables[slot].live {
            let key = match number {
                Some(number) => AnswerKey::Number((index, number)),
                None => AnswerKey::new(index, key()),
            };
            return point(a, slot, index, key, bytes).first().cloned();
        }
        let table = a.world.store.table(slot);
        let row = match number {
            Some(number) => table.find_number(index, number),
            None => table.find(index, &key()).unwrap(),
        };
        let row = row.cloned();
        if row.is_none() {
            let count = table.count();
            note_empty(a, slot, count);
        }
        row
    })
}

pub fn all<T: Table>() -> Rows<T::Row> {
    rows::<T>(all_rows(T::slot()))
}

fn all_rows(slot: usize) -> Found {
    with(|a| {
        note_read(a, slot);
        let bound = &a.world.tables[slot];
        if bound.live {
            Found::Live(a.world.store.table(slot).iter())
        } else {
            Found::Saved(saved(a, bound, Scan::All).into_iter())
        }
    })
}

pub fn no_rows<T: Table>() -> Rows<T::Row> {
    rows::<T>(Found::Live(Entries::new()))
}

pub type Bounds<'a> = Option<(u16, &'a [u8], &'a [u8])>;

fn request<'a>(id: u32, key: &'a [u8], range: Bounds<'a>) -> Scan<'a> {
    match range {
        None => Scan::Point { index: id, key },
        Some((columns, lower, upper)) => Scan::Range {
            index: id,
            prefix: key,
            columns,
            lower,
            upper,
        },
    }
}

pub fn scan<T: Table>(n: usize, key: &[u8], range: Bounds<'_>) -> Rows<T::Row> {
    rows::<T>(scan_rows(T::slot(), n, key, range))
}

fn scan_rows(slot: usize, n: usize, key: &[u8], range: Bounds<'_>) -> Found {
    with(|a| {
        note_read(a, slot);
        let bound = &a.world.tables[slot];
        let index = &bound.indexes[n];
        let scan = request(index.id, key, range);
        if !bound.live && range.is_some() {
            return Found::Saved(saved(a, bound, scan).into_iter());
        }
        let query = index.query(scan).expect("invalid index key");
        if bound.live {
            let table = a.world.store.table(slot);
            let rows = table.scan(n, query).unwrap();
            if rows.len() == 0 {
                let count = table.count();
                note_empty(a, slot, count);
            }
            return Found::Live(rows);
        }
        let Query::Point(point_key) = query else {
            unreachable!("a point scan")
        };
        let bytes = || {
            let mut bytes = IterBuf::take();
            bytes.extend_from_slice(key);
            bytes
        };
        Found::Held(point(a, slot, n, AnswerKey::new(n, point_key), &bytes), 0)
    })
}

pub fn remove<T: Table>(n: usize, key: &[u8], range: Bounds<'_>) -> u64 {
    remove_rows(T::slot(), n, key, range)
}

fn remove_rows(slot: usize, n: usize, key: &[u8], range: Bounds<'_>) -> u64 {
    with(|a| {
        let bound = &a.world.tables[slot];
        let index = &bound.indexes[n];
        let scan = request(index.id, key, range);
        if bound.live {
            let query = index.query(scan).expect("invalid index key");
            let table = a.world.store.table(slot);
            let rows = table.scan(n, query).unwrap();
            if rows.len() == 0 {
                let count = table.count();
                note_empty(a, slot, count);
                return 0;
            }
            a.world.store.table_mut(slot).delete_found(&rows)
        } else {
            let named = if names_rows(a, slot) {
                saved(a, bound, scan)
            } else {
                Vec::new()
            };
            for row in &named {
                held::changed(a, slot, &**row);
            }
            let count = a.edit(slot, abi::DELETE_SCAN, scan, &[]).unwrap().0;
            for row in &named {
                a.world.tables[slot].tell(Some(&**row), None);
            }
            count
        }
    })
}

pub fn delete<T: Table>(row: &T::Row) -> bool {
    delete_row(T::slot(), row)
}

fn delete_row(slot: usize, row: &dyn Any) -> bool {
    with(|a| {
        let bound = &a.world.tables[slot];
        if bound.live {
            a.world.store.table_mut(slot).delete(row)
        } else {
            let mut bytes = IterBuf::take();
            (bound.kind.write)(row, &mut bytes);
            held::changed(a, slot, row);
            let deleted = a.edit(slot, abi::DELETE, Scan::All, &bytes).unwrap().0 != 0;
            if deleted {
                a.world.tables[slot].tell(Some(row), None);
            }
            deleted
        }
    })
}

pub fn write<T: Table>(row: T::Row, index: Option<usize>) -> Result<T::Row, Errno> {
    write_row(T::slot(), Rc::new(row), index).map(|row| owned(row, T::copy_row))
}

pub fn write_shared<T: Table>(row: T::Row, index: Option<usize>) -> Result<Rc<T::Row>, Errno> {
    write_row(T::slot(), Rc::new(row), index).map(typed)
}

/// TRIAL with the letter p: an event row gets no id, no index and no edit entry.
fn plain_events() -> bool {
    thread_local!(static ON: std::cell::Cell<u8> = const { std::cell::Cell::new(2) });
    let mut on = ON.get();
    if on == 2 {
        on = std::env::var("TRIAL").is_ok_and(|text| text.contains('p')) as u8;
        ON.set(on);
    }
    on == 1
}

/// Inserts the row, or updates the one with the same key in the unique index.
fn write_row(slot: usize, mut row: AnyRow, index: Option<usize>) -> Result<AnyRow, Errno> {
    with(|a| {
        let bound = &a.world.tables[slot];
        let kind = bound.kind;
        let own = Rc::get_mut(&mut row).expect("a new row");
        if bound.live {
            if kind.event && index.is_none() && plain_events() {
                a.world.store.table_mut(slot).append(row.clone());
                return Ok(row);
            }
            (kind.generate)(own, &mut |column| {
                a.ctx.next(bound.id, column).map_err(errno)
            })?;
            let table = a.world.store.table_mut(slot);
            return match index {
                Some(n) => table.update(n, row),
                None => table.insert(row),
            };
        }
        let mut bytes = IterBuf::take();
        (kind.write)(own, &mut bytes);
        let mut before = None;
        let (edit, scan) = match index {
            Some(n) => {
                let index = bound.indexes[n].id;
                if names_rows(a, slot) {
                    let key = (kind.key)(own, n);
                    let bytes = || IterBuf::serialize(&key.scalar()).unwrap();
                    let rows = point(a, slot, n, AnswerKey::new(n, key.clone()), &bytes);
                    before = rows.first().cloned();
                }
                if let Some(old) = &before {
                    held::changed(a, slot, &**old);
                }
                (abi::UPDATE, Scan::Point { index, key: &[] })
            }
            None => (abi::INSERT, Scan::All),
        };
        let (_, generated) = a.edit(slot, edit, scan, &bytes).map_err(errno)?;
        (kind.integrate)(own, &generated);
        held::changed(a, slot, own);
        a.world.tables[slot].tell(before.as_deref(), Some(own));
        Ok(row)
    })
}
