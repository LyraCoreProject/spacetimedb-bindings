use super::held::{self, Answer};
use super::live::{self, Key, Query};
use super::world::{Active, Bound, with};
use super::{Row, Scan, abi};
use crate::rt::registry::Registry;
use crate::table::{IndexId, RowSource, Rows};
use crate::{Errno, IterBuf, Serialize, Table, TableId};
use std::rc::Rc;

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
            let count = a.edit(slot, abi::CLEAR, Scan::All, &[]).map(|r| r.0).map_err(errno);
            if let Some(held) = &mut a.world.tables[slot].held {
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
        note_empty::<T>(a, count);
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
    with(|a| {
        let empty = a.world.known_empty(slot);
        debug_assert!(!empty || count_slot(a, slot) == Ok(0), "table {slot} has rows");
        empty
    })
}

fn note_empty<T: Table>(a: &mut Active<'_>, count: u64) {
    // The Host deletes the row of a finished timer itself, and a failed call brings it back.
    if count == 0 && T::SCHEDULE.is_none() {
        a.world.store.empty[T::slot()] = true;
    }
}

pub fn revision<T: Table>() -> u64 {
    with(|a| a.world.revision::<T>())
}

/// Grows with each write to a table by this Module, for a check that some work wrote nothing.
pub fn writes() -> u64 {
    with(|a| a.world.store.revision() + a.world.tables.iter().map(|bound| bound.edits).sum::<u64>())
}

pub fn on_change<T: Table>(changed: fn(Option<&T::Row>)) {
    with(|a| {
        let bound = &mut a.world.tables[T::slot()];
        if bound.live {
            a.world.store.watch::<T>(T::slot(), changed);
        } else {
            bound.watch = Some(Box::new(move || changed(None)));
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

fn decode_saved<T: Table>(row: Row<'_>) -> Result<T::Row, abi::Status> {
    match row {
        Row::Page { bytes, offsets } => T::page(bytes, offsets).ok_or(abi::FAILURE),
        Row::Bsatn(bytes) => live::decode(bytes).map_err(|_| abi::FAILURE),
    }
}

fn saved<T: Table>(a: &Active<'_>, bound: &Bound, scan: Scan<'_>) -> Vec<T::Row> {
    a.ctx
        .scan(bound.id, scan, T::PAGE, decode_saved::<T>)
        .expect("saved table scan failed")
}

/// Rows of a saved table with this key in full.
fn point<T: Table>(a: &mut Active<'_>, index: usize, key: Key, bytes: &[u8]) -> Answer<T::Row> {
    let read = std::cell::Cell::new(false);
    let rows = held::answer::<T>(a, index, key, |a| {
        read.set(true);
        let bound = &a.world.tables[T::slot()];
        let index = bound.indexes[index].id;
        let size = std::cell::Cell::new(0);
        let decode = |row: Row<'_>| {
            if let Row::Bsatn(bytes) = &row {
                size.set(size.get() + bytes.len());
            }
            decode_saved::<T>(row)
        };
        let scan = Scan::Point { index, key: bytes };
        let rows = a.ctx.scan(bound.id, scan, T::PAGE, decode);
        (rows.expect("saved table lookup failed"), size.get())
    });
    if rows.is_empty() && read.get() {
        let count = count_slot(a, T::slot()).expect("saved table count failed");
        note_empty::<T>(a, count);
    }
    rows
}

pub fn find<T: Table>(index: usize, key: &impl Serialize) -> Option<T::Row> {
    find_shared::<T>(index, key).map(|row| T::copy_row(&row))
}

pub fn find_shared<T: Table>(index: usize, key: &impl Serialize) -> Option<Rc<T::Row>> {
    with(|a| {
        let slot = T::slot();
        let number = Key::from(key);
        if a.world.tables[slot].live {
            let table = a.world.store.table::<T>(slot);
            let row = table.find(index, &number).unwrap();
            if row.is_none() {
                let count = table.count();
                note_empty::<T>(a, count);
            }
            row
        } else {
            let bytes = IterBuf::serialize(key).unwrap();
            point::<T>(a, index, number, &bytes).first().cloned()
        }
    })
}

pub fn all<T: Table>() -> Rows<T::Row> {
    with(|a| {
        let slot = T::slot();
        let bound = &a.world.tables[slot];
        if bound.live {
            Rows(RowSource::Live(a.world.store.table::<T>(slot).iter(), T::copy_row))
        } else {
            Rows(RowSource::Saved(saved::<T>(a, bound, Scan::All).into_iter()))
        }
    })
}

pub fn no_rows<T: Table>() -> Rows<T::Row> {
    Rows(RowSource::Live(live::Scan::new(live::Entries::new()), T::copy_row))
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
    with(|a| {
        let slot = T::slot();
        let bound = &a.world.tables[slot];
        let index = &bound.indexes[n];
        let scan = request(index.id, key, range);
        if !bound.live && range.is_some() {
            return Rows(RowSource::Saved(saved::<T>(a, bound, scan).into_iter()));
        }
        let query = index.query(scan).expect("invalid index key");
        if bound.live {
            let table = a.world.store.table::<T>(slot);
            let rows = table.scan(n, query).unwrap();
            if rows.len() == 0 {
                let count = table.count();
                note_empty::<T>(a, count);
            }
            return Rows(RowSource::Live(rows, T::copy_row));
        }
        let Query::Point(point_key) = query else {
            unreachable!("a point scan")
        };
        Rows(RowSource::Held(point::<T>(a, n, point_key, key), 0, T::copy_row))
    })
}

pub fn remove<T: Table>(n: usize, key: &[u8], range: Bounds<'_>) -> u64 {
    with(|a| {
        let slot = T::slot();
        let bound = &a.world.tables[slot];
        let index = &bound.indexes[n];
        let scan = request(index.id, key, range);
        if bound.live {
            let query = index.query(scan).expect("invalid index key");
            let table = a.world.store.table::<T>(slot);
            let rows = table.scan(n, query).unwrap();
            if rows.len() == 0 {
                let count = table.count();
                note_empty::<T>(a, count);
                return 0;
            }
            a.world.store.table_mut::<T>(slot).delete_found(&rows)
        } else {
            if held::any::<T>(a) {
                let rows = saved::<T>(a, bound, request(index.id, key, range));
                held::changed::<T>(a, &rows);
            }
            a.edit(slot, abi::DELETE_SCAN, scan, &[]).unwrap().0
        }
    })
}

pub fn delete<T: Table>(row: &T::Row) -> bool {
    with(|a| {
        let slot = T::slot();
        let bound = &a.world.tables[slot];
        if bound.live {
            a.world.store.table_mut::<T>(slot).delete(row)
        } else {
            let bytes = IterBuf::serialize(row).unwrap();
            held::changed::<T>(a, [row]);
            a.edit(slot, abi::DELETE, Scan::All, &bytes).unwrap().0 != 0
        }
    })
}

pub fn write<T: Table>(row: T::Row, index: Option<usize>) -> Result<T::Row, Errno> {
    write_as::<T, _>(row, index, |stored| T::copy_row(&stored), |row| row)
}

pub fn write_shared<T: Table>(row: T::Row, index: Option<usize>) -> Result<Rc<T::Row>, Errno> {
    write_as::<T, _>(row, index, |stored| stored, Rc::new)
}

fn write_as<T: Table, R>(
    mut row: T::Row,
    index: Option<usize>,
    live: impl FnOnce(Rc<T::Row>) -> R,
    saved: impl FnOnce(T::Row) -> R,
) -> Result<R, Errno> {
    with(|a| {
        let slot = T::slot();
        let bound = &a.world.tables[slot];
        if bound.live {
            let mut next = |col| a.ctx.next(bound.id, col).map_err(errno);
            let mut relation = a.world.store.table_mut::<T>(slot);
            let stored = match index {
                Some(n) => relation.update(n, row, &mut next)?,
                None => relation.insert(row, &mut next)?,
            };
            Ok(live(stored))
        } else {
            let (kind, scan) = match index {
                Some(n) => (
                    abi::UPDATE,
                    Scan::Point {
                        index: bound.indexes[n].id,
                        key: &[],
                    },
                ),
                None => (abi::INSERT, Scan::All),
            };
            let bytes = IterBuf::serialize(&row).unwrap();
            if let Some(n) = index.filter(|_| held::any::<T>(a)) {
                let key = T::key(&row, n);
                let key_bytes = IterBuf::serialize(&key.scalar()).unwrap();
                let old = point::<T>(a, n, key, &key_bytes);
                held::changed::<T>(a, old.iter().map(|row| &**row));
            }
            let (_, generated) = a.edit(slot, kind, scan, &bytes).map_err(errno)?;
            T::integrate_generated_columns(&mut row, &generated);
            held::changed::<T>(a, [&row]);
            Ok(saved(row))
        }
    })
}
