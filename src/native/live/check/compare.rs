mod fixture;
mod outcomes;
type Events = fixture::Handle<true>;
use fixture::*;
use spacetimedb::Errno;
use spacetimedb::native::live::{Key, Kind, Query, Store, typed_ref};
use spacetimedb_datastore::{
    execution_context::Workload,
    locking_tx_datastore::{
        IndexScanPointOrRange, MutTxId, datastore::Locking, state_view::StateView,
    },
    traits::{IsolationLevel, MutTx, MutTxDatastore},
};
use spacetimedb_lib::Identity;
use spacetimedb_primitives::{TableId, col_list};
use spacetimedb_sats::{AlgebraicType, ProductType, bsatn::ToBsatn};
use spacetimedb_schema::{
    def::BTreeAlgorithm,
    schema::{ConstraintSchema, IndexSchema, TableSchema},
    table_name::TableName,
};
use spacetimedb_table::page_pool::PagePool;

fn begin(db: &Locking) -> MutTxId {
    db.begin_mut_tx(IsolationLevel::Serializable, Workload::Sql)
}

fn mount(tx: &mut MutTxId, event: bool) -> TableId {
    use AlgebraicType::*;
    let name = if event {
        "volatile_events"
    } else {
        "volatile_rows"
    };
    let mut s = TableSchema::from_product_type(ProductType::from_iter([U64, U32, U8, I32, U64]));
    s.table_name = TableName::for_test(name);
    s.primary_key = Some(0.into());
    s.is_event = event;
    for (i, cols) in [col_list![0], col_list![1], col_list![2, 3], col_list![2]]
        .into_iter()
        .enumerate()
    {
        s.indexes.push(IndexSchema::for_test(
            format!("{name}_i{i}"),
            BTreeAlgorithm::from(cols),
        ));
        if i < 2 {
            s.constraints.push(ConstraintSchema::unique_for_test(
                format!("{name}_c{i}"),
                i as u16,
            ));
        }
    }
    tx.create_table(s).unwrap()
}

use spacetimedb::native::live::{Change, decode};
use spacetimedb::sats::bsatn;
use spacetimedb_datastore::error::{DatastoreError, IndexError};
use spacetimedb_primitives::IndexId;
use spacetimedb_table::table::RowRef;
use std::ops::Bound::{self, Excluded, Included, Unbounded};

fn error(e: DatastoreError) -> Errno {
    match e {
        DatastoreError::Index(IndexError::UniqueConstraintViolation(_)) => {
            Errno::UNIQUE_ALREADY_EXISTS
        }
        DatastoreError::Index(IndexError::KeyNotFound(..)) => Errno::NO_SUCH_ROW,
        other => panic!("{other:?}"),
    }
}

fn read(row: RowRef<'_>) -> Row {
    decode(&row.to_bsatn_vec().unwrap()).unwrap()
}

/// The store has an order of its own.
fn sorted<T: Ord>(rows: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut rows = Vec::from_iter(rows);
    rows.sort_unstable();
    rows
}

fn rows(rows: impl Iterator<Item = std::rc::Rc<Row>>) -> Vec<Row> {
    sorted(rows.map(|row| (*row).clone()))
}

/// The order of events is the order in which clients get them.
fn in_order(event: bool, rows: Vec<Row>) -> Vec<Row> {
    if event { rows } else { sorted(rows) }
}

fn verify(tx: &MutTxId, store: &Store, ids: Ids) {
    let live = Typed(store.table(ids.slot));
    assert_eq!(tx.table_row_count(ids.table).unwrap(), live.0.count());
    assert_eq!(store.count(ids.slot).unwrap(), live.0.count());
    let expected = in_order(ids.event, tx.iter(ids.table).unwrap().map(read).collect());
    let actual = live.iter().map(|row| (*row).clone()).collect();
    assert_eq!(expected, in_order(ids.event, actual));
    let positions = expected
        .iter()
        .map(|r| (r.area, r.cell))
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(store.distinct(ids.slot, 2).unwrap(), positions.len() as u64);
    for area in 0..3u8 {
        let expected = tx.index_scan_point(ids.area, &[area]).unwrap().2.map(read);
        let actual = live.scan(3, Query::Point(Key::from(&area))).unwrap();
        let actual = actual.map(|row| (*row).clone()).collect();
        let expected = in_order(ids.event, expected.collect());
        assert_eq!(expected, in_order(ids.event, actual));
    }
    for row in expected {
        assert_eq!(*live.find(0, &Key::from(&row.guid)).unwrap().unwrap(), row);
        assert_eq!(
            *live.find(1, &Key::from(&row.alias)).unwrap().unwrap(),
            row
        );
    }
}

fn range<'a>(
    tx: &'a MutTxId,
    index: IndexId,
    area: u8,
    lo: Bound<i32>,
    hi: Bound<i32>,
) -> Vec<RowRef<'a>> {
    let (lo, hi) = (bsatn::to_vec(&lo).unwrap(), bsatn::to_vec(&hi).unwrap());
    let prefix = [area];
    let (_, iter) = tx
        .index_scan_range(index, &prefix, 1.into(), &lo, &hi)
        .unwrap();
    match iter {
        IndexScanPointOrRange::Point(_, i) => i.collect(),
        IndexScanPointOrRange::Range(i) => i.collect(),
    }
}

#[derive(Clone, Copy)]
struct Ids {
    slot: usize,
    event: bool,
    table: TableId,
    guid: IndexId,
    alias: IndexId,
    position: IndexId,
    area: IndexId,
}

struct Random(u64);
impl Random {
    fn draw(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn row(&mut self) -> Row {
        Row {
            guid: 1 + self.draw(12),
            alias: self.draw(12) as u32,
            area: self.draw(3) as u8,
            cell: self.draw(9) as i32 - 4,
            payload: self.draw(4),
        }
    }
}

fn step(db: &Locking, tx: &mut MutTxId, ids: Ids, store: &mut Store, rng: &mut Random) {
    let mut row = rng.row();
    let op = rng.draw(15);
    let mut live = Typed(store.table_mut(ids.slot));
    let key = Key::from(&row.guid);
    let lookup = |tx: &MutTxId| {
        tx.index_scan_point(ids.guid, &row.guid.to_le_bytes())
            .unwrap()
            .2
            .next()
            .map(read)
    };
    let old = lookup(tx);
    assert_eq!(
        old.as_ref(),
        live.find(0, &key).unwrap().as_deref()
    );
    if matches!(op, 1 | 4 | 7 | 11)
        && let Some(old) = old.clone()
    {
        row = old;
    }
    let arg = bsatn::to_vec(&row).unwrap();
    match op {
        0..=3 | 5 | 6 | 11 => {
            let upsert = matches!(op, 5 | 6 | 11);
            if upsert && let Some(old) = old {
                let relation = tx
                    .index_scan_point(ids.guid, &old.guid.to_le_bytes())
                    .unwrap()
                    .2
                    .next()
                    .unwrap()
                    .to_product_value();
                assert_eq!(db.delete_by_rel_mut_tx(tx, ids.table, [relation]), 1);
            }
            let engine = db
                .insert_mut_tx(tx, ids.table, &arg)
                .map(|(_, r, _)| read(r))
                .map_err(error);
            let native = if upsert {
                live.upsert(0, row, &mut explicit)
            } else {
                live.insert(row, &mut explicit)
            };
            assert_eq!(engine.as_ref(), native.as_deref());
        }
        4 | 8 => {
            row.payload += 7;
            let arg = bsatn::to_vec(&row).unwrap();
            let by = rng.draw(2) as usize;
            let engine = db
                .update_mut_tx(tx, ids.table, [ids.guid, ids.alias][by], &arg)
                .map(|(_, r, _)| read(r))
                .map_err(error);
            let native = live.update(by, row, &mut explicit);
            assert_eq!(engine.as_ref(), native.as_deref());
        }
        7 => {
            let rel =
                spacetimedb_sats::product![row.guid, row.alias, row.area, row.cell, row.payload];
            assert_eq!(
                db.delete_by_rel_mut_tx(tx, ids.table, [rel]) > 0,
                live.0.delete(&row)
            );
        }
        9 => {
            let hit = tx
                .index_scan_point(ids.guid, &row.guid.to_le_bytes())
                .unwrap()
                .2
                .next()
                .map(|r| r.pointer());
            assert_eq!(
                db.delete_mut_tx(tx, ids.table, hit) > 0,
                live.0.delete_unique(0, &key).unwrap()
            );
        }
        10 => {
            let engine = tx
                .index_scan_point(ids.position, &arg[12..17])
                .unwrap()
                .2
                .map(read);
            let point = Key::tuple([Key::from(&row.area), Key::from(&row.cell)]);
            let native = live.scan(2, Query::Point(point)).unwrap();
            assert_eq!(sorted(engine), rows(native));
        }
        12 | 13 => {
            let lo = match rng.draw(3) {
                0 => Unbounded,
                1 => Excluded(-2),
                _ => Included(-2),
            };
            let hi = match rng.draw(3) {
                0 => Unbounded,
                1 => Excluded(3),
                _ => Included(3),
            };
            let query = Query::range(
                2,
                &[Key::from(&row.area)],
                lo.map(|x| Key::from(&x)),
                hi.map(|x| Key::from(&x)),
            );
            let engine = range(tx, ids.position, row.area, lo, hi);
            let snapshot = live.scan(2, query.clone()).unwrap();
            let expected = engine.iter().copied().map(read).collect::<Vec<_>>();
            if op == 13 {
                let pointers = engine.into_iter().map(|r| r.pointer()).collect::<Vec<_>>();
                assert_eq!(
                    db.delete_mut_tx(tx, ids.table, pointers) as u64,
                    live.0.delete_scan(2, query).unwrap()
                );
            }
            let actual = snapshot.collect::<Vec<_>>();
            assert!(actual.is_sorted_by_key(|row| row.cell));
            assert_eq!(sorted(expected), rows(actual.into_iter()));
        }
        14 => {
            let engine = tx.clear_table(ids.table).unwrap();
            assert_eq!(engine, store.clear(ids.slot).unwrap());
        }
        _ => unreachable!(),
    }
}

/// The rows by each index, and then without one.
fn snapshot(store: &Store) -> Vec<Vec<Row>> {
    let table = Typed(store.table(0));
    let by_index = |index| {
        let range = Query::Range(Unbounded, Unbounded);
        table.scan(index, range).unwrap()
    };
    (0..=3)
        .map(by_index)
        .chain([table.iter()])
        .map(|rows| rows.map(|r| (*r).clone()).collect())
        .collect()
}

thread_local!(static COPIES: std::cell::RefCell<[Vec<Row>; 2]> = const { std::cell::RefCell::new([Vec::new(), Vec::new()]) });

/// Keeps a copy of the table from what a watcher gets.
fn follow(copy: usize, before: Option<&Row>, after: Option<&Row>) {
    COPIES.with_borrow_mut(|copies| {
        let copy = &mut copies[copy];
        let at = before.map(|row| copy.iter().position(|r| r == row).expect("no such row before"));
        match (at, after) {
            (Some(at), Some(row)) => {
                assert_eq!(copy[at].guid, row.guid, "the key of a row changed");
                copy[at] = row.clone();
            }
            (Some(at), None) => drop(copy.swap_remove(at)),
            (None, Some(row)) => copy.push(row.clone()),
            (None, None) => panic!("a watcher got no row"),
        }
    })
}

fn followed(store: &Store, what: &str) {
    let mut now: Vec<Row> = Typed(store.table(0)).iter().map(|r| (*r).clone()).collect();
    now.sort_by_key(|row| row.guid);
    COPIES.with_borrow_mut(|copies| {
        for copy in copies {
            copy.sort_by_key(|row| row.guid);
            assert_eq!(*copy, now, "the copy after {what}");
        }
    });
}

fn main() {
    let db = Locking::bootstrap(Identity::ZERO, PagePool::new_for_test()).unwrap();
    let mut tx = begin(&db);
    let table = mount(&mut tx, false);
    let events = mount(&mut tx, true);
    let sequence = tx
        .create_sequence(spacetimedb_schema::schema::SequenceSchema {
            sequence_id: spacetimedb_primitives::SequenceId::SENTINEL,
            table_id: table,
            col_pos: 0.into(),
            sequence_name: "rows_seq".into(),
            start: 1,
        })
        .unwrap();
    db.commit_mut_tx(tx).unwrap();
    outcomes::sequence(&db, sequence);
    outcomes::snapshots();
    outcomes::trapping_watcher();
    outcomes::new_primary_key();
    outcomes::revisions();
    outcomes::failed_call();
    outcomes::missing_row();
    outcomes::cleared_rows();
    outcomes::events();
    outcomes::events_after_a_failed_update();
    outcomes::places();
    outcomes::bounds();
    outcomes::bsatn_edits();
    let tx = begin(&db);
    let ids = |slot, event, name, table| {
        let index = |i| tx.index_id_from_name_or_alias(&format!("{name}_i{i}"));
        let index = |i| index(i).unwrap().unwrap();
        Ids {
            slot,
            event,
            table,
            guid: index(0),
            alias: index(1),
            position: index(2),
            area: index(3),
        }
    };
    let ids = [
        ids(0, false, "volatile_rows", table),
        ids(1, true, "volatile_events", events),
    ];
    let _ = db.rollback_mut_tx(tx);
    let mut store = Store::default();
    store.mount(0, Kind::of::<Rows>());
    store.mount(1, Kind::of::<Events>());
    for copy in 0..2 {
        store.watch(0, Box::new(move |before, after| follow(copy, before.map(typed_ref), after.map(typed_ref))));
    }
    let seeds = std::env::args()
        .nth(1)
        .map_or(2048, |n| n.parse::<u64>().unwrap());
    for seed in 1..=seeds {
        let mut rng = Random(seed);
        for call in 0..4 {
            let mut tx = begin(&db);
            let before = snapshot(&store);
            ids.iter().for_each(|&ids| verify(&tx, &store, ids));
            for _ in 0..24 {
                let ids = ids[usize::from(rng.draw(4) == 0)];
                step(&db, &mut tx, ids, &mut store, &mut rng);
                followed(&store, "a write");
                verify(&tx, &store, ids);
            }
            if call == 1 || call == 2 {
                if call == 2 {
                    let aborted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        store.clear(0).unwrap();
                        std::panic::resume_unwind(Box::new(()));
                    }));
                    assert!(aborted.is_err());
                }
                let _ = db.rollback_mut_tx(tx);
                store.undo();
                store.undo();
                assert_eq!(before, snapshot(&store), "undo at seed {seed}");
                followed(&store, "an undo");
            } else {
                let (_, delta, _, _) = db.commit_mut_tx(tx).unwrap().unwrap();
                for (id, table) in [(0, table), (1, events)] {
                    let mut adds = Vec::new();
                    let mut removes = Vec::new();
                    store
                        .changes(id, &mut |kind, bytes| {
                            if kind == Change::Removed {
                                removes.push(bytes.to_vec());
                            } else {
                                assert_eq!(kind == Change::Event, id == 1);
                                adds.push(bytes.to_vec());
                            }
                            Ok(())
                        })
                        .unwrap();
                    let expected = delta
                        .inserts_for_table(table)
                        .unwrap_or_default()
                        .iter()
                        .map(|r| r.to_bsatn_vec().unwrap())
                        .collect::<Vec<_>>();
                    let deleted = delta
                        .deletes_for_table(table)
                        .unwrap_or_default()
                        .iter()
                        .map(|r| r.to_bsatn_vec().unwrap())
                        .collect::<Vec<_>>();
                    let kept = if id == 0 { store.count(0).unwrap() } else { 0 };
                    let counts = (kept, adds.len() as u64, removes.len() as u64);
                    assert_eq!(store.table(id).changed(), counts, "counts at seed {seed}");
                    if id == 1 {
                        assert_eq!(expected, adds, "events at seed {seed}");
                    }
                    assert_eq!(sorted(expected), sorted(adds), "inserts at seed {seed}");
                    assert_eq!(sorted(deleted), sorted(removes), "deletes at seed {seed}");
                }
                store.finish();
            }
        }
    }
    println!(
        "{seeds} seeds, {} transactions, {} operations",
        seeds * 4,
        seeds * 96
    );
}
