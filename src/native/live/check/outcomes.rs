use crate::fixture::*;
use crate::{Events, begin, snapshot};
use spacetimedb::Errno;
use spacetimedb::native::live::{Change, Key, Kind, Query, Store, generate, typed_ref};
use spacetimedb_datastore::locking_tx_datastore::datastore::Locking;
use spacetimedb_datastore::traits::MutTx;
use spacetimedb_primitives::SequenceId;
use std::cell::{Cell, RefCell};
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::rc::Rc;

fn row(guid: u64) -> Row {
    Row {
        guid,
        alias: guid as u32,
        area: 1,
        cell: -1,
        payload: guid,
    }
}

fn world() -> Store {
    let mut store = Store::default();
    store.mount(0, Kind::of::<Rows>());
    store.mount(1, Kind::of::<Events>());
    store
}

pub fn sequence(db: &Locking, sequence: SequenceId) {
    let mut store = world();
    for _ in 0..3 {
        let mut tx = begin(db);
        let mut issued = None;
        let next = &mut |column| {
            assert_eq!(column, 0);
            let id = tx.get_next_sequence_value(sequence).unwrap();
            assert!(issued.replace(id).is_none());
            Ok(id)
        };
        let r = Typed(store.table_mut(0)).insert(row(0), next).unwrap();
        assert_eq!(Some(i128::from(r.guid)), issued);
        store.undo();
        let _ = db.rollback_mut_tx(tx);
    }
    let fail = &mut |_| Err(Errno::AUTO_INC_OVERFLOW);
    let mut table = Typed(store.table_mut(0));
    assert_eq!(
        table.insert(row(0), fail).unwrap_err(),
        Errno::AUTO_INC_OVERFLOW
    );
    assert_eq!(table.0.count(), 0);
    let mut byte = 0u8;
    generate(&mut byte, 1, &mut |_| Ok(257)).unwrap();
    assert_eq!(byte, 1);
    let mut wide = spacetimedb::sats::u256::ZERO;
    generate(&mut wide, 1, &mut |_| Ok(-1)).unwrap();
    assert_eq!(wide, spacetimedb::sats::u256::from(u128::MAX));
}

pub fn snapshots() {
    let mut store = world();
    for i in 1..=20 {
        Typed(store.table_mut(0))
            .insert(row(i), &mut explicit)
            .unwrap();
    }
    store.finish();
    let before = snapshot(&store);
    let mut table = Typed(store.table_mut(0));
    let query = Query::Point(Key::from(&1u8));
    let mut old = table.scan(3, query.clone()).unwrap();
    let mut all = table.iter();
    assert_eq!(old.next().unwrap().guid, 1);
    let mut changed = row(2);
    changed.alias = 1;
    assert_eq!(
        table.upsert(0, changed, &mut explicit).unwrap_err(),
        Errno::UNIQUE_ALREADY_EXISTS
    );
    assert!(table.find(0, &Key::from(&2u64)).unwrap().is_none());
    let mut pending = table.scan(3, query.clone()).unwrap();
    assert_eq!(store.count(0), Ok(19), "the failed write already took row 2");
    store.clear(0).unwrap();
    store.undo();
    assert_eq!(before, snapshot(&store));

    // A deletion and an update in one group, and their undo.
    let mut table = Typed(store.table_mut(0));
    table.0.delete(&row(1));
    table
        .update(
            0,
            Row {
                payload: 42,
                ..row(17)
            },
            &mut explicit,
        )
        .unwrap();
    // The last row took the place of the deleted one, and row 17 kept its own.
    let rows: Vec<_> = table.scan(3, query.clone()).unwrap().collect();
    assert_eq!((rows[0].guid, rows[16].payload), (20, 42));
    store.undo();
    assert_eq!(before, snapshot(&store));

    // Undo must vacate both new keys before either original key is restored.
    let mut table = Typed(store.table_mut(0));
    for (guid, alias) in [(1, 21), (2, 1), (1, 2)] {
        table
            .update(0, Row { alias, ..row(guid) }, &mut explicit)
            .unwrap();
    }
    assert_eq!(table.find(1, &Key::from(&1u32)).unwrap().unwrap().guid, 2);
    store.undo();
    assert_eq!(before, snapshot(&store));

    store.clear(0).unwrap();
    store.finish();
    for i in 21..=40 {
        Typed(store.table_mut(0))
            .insert(row(i), &mut explicit)
            .unwrap();
    }
    store.finish();
    assert!(old.by_ref().map(|r| r.guid).eq(2..=20));
    assert!(all.by_ref().map(|r| r.guid).eq(1..=20));
    let last = std::iter::once(20);
    assert!(
        pending
            .by_ref()
            .map(|r| r.guid)
            .eq(std::iter::once(1).chain(last).chain(3..20))
    );
    let table = Typed(store.table_mut(0));
    assert_eq!(table.0.distinct(2).unwrap(), 1);
    assert_eq!(table.0.delete_scan(3, query).unwrap(), 20);
    store.undo();
    assert_eq!(store.count(0).unwrap(), 20);

    let mut copy = world();
    store.export(0, &mut |bytes| copy.import(0, bytes)).unwrap();
    assert!(copy.touched().is_empty());
    // Import rebuilds equal-key groups in the order of the export.
    let rows = Typed(store.table(0))
        .iter()
        .map(|r| (*r).clone())
        .collect::<Vec<_>>();
    assert!(
        Typed(copy.table(0))
            .iter()
            .map(|r| (*r).clone())
            .eq(rows.iter().cloned())
    );
    let mut rebuilt = snapshot(&store);
    rebuilt[2] = rows.clone();
    rebuilt[3] = rows;
    assert_eq!(rebuilt, snapshot(&copy));
    assert!(copy.import(0, &[]).is_err());
    let mut malformed = spacetimedb::sats::bsatn::to_vec(&row(42)).unwrap();
    malformed.push(0);
    assert_eq!(copy.import(0, &malformed), Err(Errno::BSATN_DECODE_ERROR));
    let mut rows = Typed(copy.table_mut(0));
    rows.upsert(0, row(21), &mut explicit).unwrap();
    rows.0
        .changes(&mut |_, _| panic!("identical reinsertion should cancel"));
    rows.0.delete(&row(21));
    let mut deleted = Vec::new();
    rows.0
        .changes(&mut |kind, r| deleted.push((kind, typed_ref::<Row>(&**r).guid)));
    assert_eq!(deleted, [(Change::Removed, 21)]);
    copy.finish();
    assert_eq!(copy.count(0).unwrap(), 19);
    assert_eq!(store.count(0).unwrap(), 20);
}

/// An update with the same keys keeps the place of a row, and only a scan after it shows it.
pub fn places() {
    let mut store = world();
    for i in 1..=5 {
        Typed(store.table_mut(0))
            .insert(row(i), &mut explicit)
            .unwrap();
    }
    store.finish();
    let before = snapshot(&store);
    let area = Query::Point(Key::from(&1u8));
    let guids = |scans: &[Vec<Row>]| {
        let of = |rows: &Vec<Row>| rows.iter().map(|r| r.guid).collect::<Vec<_>>();
        scans.iter().map(of).collect::<Vec<_>>()
    };
    let changed = |payload| Row { payload, ..row(2) };
    let elsewhere = |payload| Row {
        cell: 7,
        ..changed(payload)
    };

    let mut table = Typed(store.table_mut(0));
    let open = table.scan(3, area.clone()).unwrap();
    table.update(0, changed(20), &mut explicit).unwrap();
    assert!(open.map(|r| r.payload).eq(1..=5));
    let now = snapshot(&store);
    assert_eq!(guids(&now), guids(&before));
    assert!(now.iter().all(|rows| rows[1] == changed(20)));

    // The same keys, new keys, the same new keys and the old keys again. Then the call fails.
    let mut table = Typed(store.table_mut(0));
    for next in [elsewhere(21), elsewhere(22), changed(23), changed(24)] {
        table.update(0, next, &mut explicit).unwrap();
    }
    assert_eq!(
        guids(&snapshot(&store))[2],
        [1, 5, 3, 4, 2],
        "the last row takes the place that a row left"
    );
    store.undo();
    assert_eq!(before, snapshot(&store));

    // Without a first write that keeps the keys.
    let mut table = Typed(store.table_mut(0));
    table.0.delete(&row(4));
    table.update(0, elsewhere(25), &mut explicit).unwrap();
    table.insert(row(6), &mut explicit).unwrap();
    table.insert(row(4), &mut explicit).unwrap();
    store.undo();
    assert_eq!(before, snapshot(&store));
}

/// The undo of a write that ended in its watcher names the old row again.
pub fn trapping_watcher() {
    let heard = Rc::new(RefCell::new(Vec::new()));
    let mut store = world();
    Typed(store.table_mut(0))
        .insert(row(1), &mut explicit)
        .unwrap();
    store.finish();
    let after = heard.clone();
    store.watch(
        0,
        Box::new(move |_, row| {
            after
                .borrow_mut()
                .push(row.map(|r| typed_ref::<Row>(r).cell))
        }),
    );
    let trap = Rc::new(Cell::new(false));
    let on = trap.clone();
    store.watch(
        0,
        Box::new(move |_, _| assert!(!on.get(), "a trapping watcher")),
    );
    let before = snapshot(&store);
    for (delete, told) in [(false, Some(5)), (true, None)] {
        trap.set(true);
        let write = std::panic::AssertUnwindSafe(|| {
            let mut table = Typed(store.table_mut(0));
            if delete {
                table.0.delete(&row(1));
            } else {
                table
                    .update(0, Row { cell: 5, ..row(1) }, &mut explicit)
                    .unwrap();
            }
        });
        assert!(std::panic::catch_unwind(write).is_err());
        trap.set(false);
        store.undo();
        assert_eq!(heard.take(), [told, Some(-1)]);
        assert_eq!(before, snapshot(&store));
    }
}

/// An update by another unique index can give a row a new primary key.
pub fn new_primary_key() {
    let heard = Rc::new(RefCell::new(Vec::new()));
    let mut store = world();
    Typed(store.table_mut(0))
        .insert(row(1), &mut explicit)
        .unwrap();
    let told = heard.clone();
    let guid = |row: Option<&dyn std::any::Any>| row.map(|r| typed_ref::<Row>(r).guid);
    store.watch(
        0,
        Box::new(move |before, after| told.borrow_mut().push((guid(before), guid(after)))),
    );
    Typed(store.table_mut(0))
        .update(1, Row { guid: 5, ..row(1) }, &mut explicit)
        .unwrap();
    assert_eq!(
        heard.take(),
        [(Some(1), None), (None, Some(5))],
        "a watcher gets two rows only if they have the same key"
    );
}

pub fn revisions() {
    let mut store = world();
    let mut write = |table, commit| {
        Typed(store.table_mut(table))
            .insert(row(1), &mut explicit)
            .unwrap();
        let during = store.table(table).revision();
        if commit {
            store.finish();
        } else {
            store.undo();
        }
        during != store.table(table).revision()
    };
    assert!(write(0, false), "an undo takes rows back");
    assert!(write(1, true), "a commit empties an event table");
}

/// The rows of later calls stand as if the failed call had not run.
pub fn failed_call() {
    let (mut store, mut other) = (world(), world());
    let insert = |store: &mut Store, guids: std::ops::RangeInclusive<u64>| {
        for guid in guids {
            Typed(store.table_mut(0))
                .insert(row(guid), &mut explicit)
                .unwrap();
        }
    };
    for store in [&mut store, &mut other] {
        insert(store, 1..=6);
        store.finish();
        for guid in [2, 4] {
            assert!(store.table_mut(0).delete(&row(guid)));
        }
        store.finish();
    }
    insert(&mut store, 7..=9);
    store.undo();
    for store in [&mut store, &mut other] {
        insert(store, 10..=12);
    }
    assert_eq!(snapshot(&store), snapshot(&other));
}

/// An update of a missing row names a key that is taken, but not by a row of the same call.
pub fn missing_row() {
    let mut store = world();
    let mut table = Typed(store.table_mut(0));
    table.insert(row(1), &mut explicit).unwrap();
    let update = Row { alias: 1, ..row(2) };
    let error = table.update(0, update.clone(), &mut explicit);
    assert_eq!(error, Err(Errno::NO_SUCH_ROW));
    store.finish();
    let mut table = Typed(store.table_mut(0));
    let error = table.update(0, update.clone(), &mut explicit);
    assert_eq!(error, Err(Errno::UNIQUE_ALREADY_EXISTS));
    table.0.delete(&row(1));
    table.insert(row(1), &mut explicit).unwrap();
    let error = table.update(0, update, &mut explicit);
    assert_eq!(error, Err(Errno::UNIQUE_ALREADY_EXISTS));
}

/// The engine counts a committed row at each clear of a call, also when it is gone.
pub fn cleared_rows() {
    let mut store = world();
    let mut table = Typed(store.table_mut(0));
    table.insert(row(1), &mut explicit).unwrap();
    store.finish();
    assert_eq!([store.clear(0), store.clear(0)], [Ok(1), Ok(1)]);
    store.undo();
    let mut table = Typed(store.table_mut(0));
    let update = Row { payload: 7, ..row(1) };
    table.update(0, update, &mut explicit).unwrap();
    assert_eq!([store.clear(0), store.clear(0)], [Ok(2), Ok(1)]);
}

/// An updated event takes a new place, and no watcher hears that events leave.
pub fn events() {
    let heard = Rc::new(Cell::new(0));
    let told = heard.clone();
    let mut store = world();
    store.watch(1, Box::new(move |_, _| told.set(told.get() + 1)));
    for commit in [false, true] {
        let mut table = Typed(store.table_mut(1));
        for guid in 1..=3 {
            table.insert(row(guid), &mut explicit).unwrap();
        }
        let update = Row { payload: 7, ..row(1) };
        table.update(0, update, &mut explicit).unwrap();
        let mut guids = Vec::new();
        table
            .0
            .changes(&mut |kind, r| guids.push((kind, typed_ref::<Row>(&**r).guid)));
        assert_eq!(guids, [2, 3, 1].map(|guid| (Change::Event, guid)));
        heard.set(0);
        if commit {
            store.finish();
        } else {
            store.undo();
        }
        assert_eq!((heard.get(), store.count(1)), (0, Ok(0)));
    }
}

/// The engine gives new events the places of deleted ones, so the order of the deletes counts.
pub fn events_after_a_failed_update() {
    let mut store = world();
    let mut table = Typed(store.table_mut(1));
    for guid in 1..=3 {
        table.insert(row(guid), &mut explicit).unwrap();
    }
    let update = Row { alias: 2, ..row(1) };
    let revision = table.0.revision();
    let error = table.update(0, update, &mut explicit);
    assert_eq!(error, Err(Errno::UNIQUE_ALREADY_EXISTS));
    assert_ne!(revision, table.0.revision(), "the order changed");
    let area = Query::Point(Key::from(&1u8));
    assert_eq!(table.0.delete_scan(3, area), Ok(3));
    for guid in 4..=6 {
        table.insert(row(guid), &mut explicit).unwrap();
    }
    assert!(table.iter().map(|event| event.guid).eq(4..=6));
}

pub fn bounds() {
    let mut store = world();
    let mut table = Typed(store.table_mut(0));
    for (i, cell) in [i32::MIN, -1, 0, i32::MAX].into_iter().enumerate() {
        for area in 0..3 {
            let guid = 1 + 3 * i as u64 + area as u64;
            table
                .insert(
                    Row {
                        area,
                        cell,
                        ..row(guid)
                    },
                    &mut explicit,
                )
                .unwrap();
        }
    }
    let key = Key::from(&1u8);
    for (lo, hi, expected) in [
        (Included(key.clone()), Included(key.clone()), 4),
        (Excluded(key.clone()), Excluded(key.clone()), 0),
        (Unbounded, Excluded(key.clone()), 4),
        (Excluded(key.clone()), Unbounded, 4),
    ] {
        let rows = table.scan(2, Query::range(2, &[], lo, hi)).unwrap();
        assert_eq!(rows.len(), expected);
    }
    let cells = table
        .scan(2, Query::range(2, &[key], Unbounded, Unbounded))
        .unwrap();
    assert!(cells.map(|r| r.cell).eq([i32::MIN, -1, 0, i32::MAX]));
}

pub fn bsatn_edits() {
    use spacetimedb::native::live::Mutation;
    use spacetimedb::sats::{AlgebraicType, bsatn::to_vec};
    let mut store = world();
    let original = to_vec(&row(1)).unwrap();
    store
        .edit(0, Mutation::Insert(&original), &mut explicit)
        .unwrap();
    store.finish();
    let mut table = Typed(store.table_mut(0));
    table
        .update(1, Row { guid: 2, ..row(1) }, &mut explicit)
        .unwrap();
    table.update(0, row(2), &mut explicit).unwrap();
    table.insert(row(1), &mut explicit).unwrap();
    let mut net = Vec::new();
    table
        .0
        .changes(&mut |kind, row| net.push((kind, typed_ref::<Row>(&**row).guid)));
    assert_eq!(net, [(Change::Added, 2)]);
    store.undo();

    let changed = to_vec(&Row { cell: 5, ..row(1) }).unwrap();
    store
        .edit(0, Mutation::Update(0, &changed), &mut explicit)
        .unwrap();

    let types = [AlgebraicType::U8, AlgebraicType::I32];
    let point = Query::point_bsatn(&types, &changed[12..17]).unwrap();
    let lo = to_vec(&Excluded(4i32)).unwrap();
    let hi = to_vec(&Included(5i32)).unwrap();
    let range = Query::range_bsatn(&types, 1, &[1], &lo, &hi).unwrap();
    for query in [point, range.clone()] {
        let mut actual = Vec::new();
        store
            .scan(0, 2, query, &mut |bytes| {
                actual.extend_from_slice(bytes);
                Ok(())
            })
            .unwrap();
        assert_eq!(changed, actual);
    }
    assert!(Query::point_bsatn(&types, &[1]).is_err());
    assert!(Query::range_bsatn(&types, 1, &[1, 2], &lo, &hi).is_err());
    assert!(Query::range_bsatn(&types, 1, &[1], &lo, &[]).is_err());
    assert_eq!(
        store.edit(0, Mutation::DeleteScan(2, range), &mut explicit),
        Ok(1)
    );
    store.undo();
    assert_eq!(
        store.edit(0, Mutation::Delete(&original), &mut explicit),
        Ok(1)
    );
    store.finish();
    assert_eq!(store.count(0), Ok(0));
    assert_eq!(store.count(4), Err(Errno::NO_SUCH_TABLE));
}
