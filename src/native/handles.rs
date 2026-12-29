use super::live::{self, Key};
use super::world::{Active, Bound, with};
use super::{Row, Scan, abi};
use crate::rt::registry::Registry;
use crate::table::{IndexId, RowSource, Rows};
use crate::{Errno, IterBuf, Serialize, Table, TableId};
use rustc_hash::FxHashMap;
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
            a.edit(slot, abi::CLEAR, Scan::All, &[]).map(|r| r.0).map_err(errno)
        }
    })
}

pub fn count_table<T: Table>() -> Result<u64, Errno> {
    with(|a| count_slot(a, T::slot()))
}

pub fn revision<T: Table>() -> u64 {
    with(|a| a.world.revision::<T>())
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

fn find_saved<T: Table>(a: &Active<'_>, slot: usize, index: usize, key: &impl Serialize) -> Option<T::Row> {
    let bound = &a.world.tables[slot];
    let bytes = IterBuf::serialize(key).unwrap();
    let scan = Scan::Point {
        index: bound.indexes[index].id,
        key: &bytes,
    };
    // A unique lookup has at most one row. Decode it into the result directly.
    let mut found = None;
    a.ctx
        .visit_rows(bound.id, scan, T::PAGE, |row| {
            found = Some(decode_saved::<T>(row)?);
            Ok(())
        })
        .expect("saved table lookup failed");
    found
}

pub fn find<T: Table>(index: usize, key: &impl Serialize) -> Option<T::Row> {
    with(|a| {
        let slot = T::slot();
        if a.world.tables[slot].live {
            let rows = a.world.store.table::<T>(slot);
            rows.find(index, &Key::from(key)).unwrap().map(|row| T::copy_row(row))
        } else {
            find_saved::<T>(a, slot, index, key)
        }
    })
}

/// Bounds the memory of one table. A Shard with more hot rows than this reads them again.
const HELD_ROWS: usize = 16_384;

/// Rows of a saved table that `find_shared` decoded, by index and key. They end with its revision.
struct Held<R> {
    revision: u64,
    rows: FxHashMap<(usize, u64), Option<Rc<R>>>,
}

pub fn find_shared<T: Table>(index: usize, key: &impl Serialize) -> Option<Rc<T::Row>> {
    with(|a| {
        let slot = T::slot();
        let number = Key::from(key);
        if a.world.tables[slot].live {
            let rows = a.world.store.table::<T>(slot);
            return rows.find(index, &number).unwrap().cloned();
        }
        let Some(number) = number.number() else {
            return find_saved::<T>(a, slot, index, key).map(Rc::new);
        };
        let revision = a.world.revision::<T>();
        let mut held = a.world.tables[slot].held.take();
        let current = held.as_mut().and_then(|h| h.downcast_mut::<Held<T::Row>>());
        let row = match current.filter(|h| h.revision == revision && h.rows.len() < HELD_ROWS) {
            Some(held) => {
                let row = held.rows.entry((index, number));
                row.or_insert_with(|| find_saved::<T>(a, slot, index, key).map(Rc::new))
                    .clone()
            }
            None => {
                let row = find_saved::<T>(a, slot, index, key).map(Rc::new);
                let rows = FxHashMap::from_iter([((index, number), row.clone())]);
                held = Some(Box::new(Held { revision, rows }));
                row
            }
        };
        a.world.tables[slot].held = held;
        #[cfg(debug_assertions)]
        {
            let bytes = |row: Option<&T::Row>| row.map(|row| crate::bsatn::to_vec(row).unwrap());
            let fresh = find_saved::<T>(a, slot, index, key);
            assert!(bytes(row.as_deref()) == bytes(fresh.as_ref()), "stale row of {}", T::TABLE_NAME);
        }
        row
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
        if bound.live {
            let query = index.query(scan).expect("invalid index key");
            Rows(RowSource::Live(a.world.store.table::<T>(slot).scan(n, query).unwrap(), T::copy_row))
        } else {
            Rows(RowSource::Saved(saved::<T>(a, bound, scan).into_iter()))
        }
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
            a.world.store.table_mut::<T>(slot).delete_scan(n, query).unwrap()
        } else {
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
            a.edit(slot, abi::DELETE, Scan::All, &bytes).unwrap().0 != 0
        }
    })
}

pub fn write<T: Table>(mut row: T::Row, index: Option<usize>) -> Result<T::Row, Errno> {
    with(|a| {
        let slot = T::slot();
        let bound = &a.world.tables[slot];
        if bound.live {
            let mut next = |col| a.ctx.next(bound.id, col).map_err(errno);
            let relation = a.world.store.table_mut::<T>(slot);
            let stored = match index {
                Some(n) => relation.update(n, row, &mut next)?,
                None => relation.insert(row, &mut next)?,
            };
            Ok(T::copy_row(&stored))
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
            let (_, generated) = a.edit(slot, kind, scan, &bytes).map_err(errno)?;
            T::integrate_generated_columns(&mut row, &generated);
            Ok(row)
        }
    })
}
