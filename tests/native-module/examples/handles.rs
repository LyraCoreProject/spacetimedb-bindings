use spacetimedb::{ReducerContext, Table, reducer, table};

#[unsafe(no_mangle)]
pub extern "C" fn lyracore_rules() -> *const spacetimedb::native::abi::Header {
    &spacetimedb::native::RULES.header
}

#[table(accessor = saved, name = "saved", index(accessor = by_area, btree(columns = [area, value])))]
#[derive(Clone, Debug, PartialEq)]
struct Saved {
    #[primary_key]
    #[auto_inc]
    id: u64,
    #[unique]
    value: u32,
    area: i16,
    flag: bool,
}

#[table(accessor = live, name = "volatile_live", index(accessor = by_area, btree(columns = [area, value])))]
#[derive(Clone, Debug, PartialEq)]
struct Live {
    #[primary_key]
    #[auto_inc]
    id: u64,
    #[unique]
    value: u32,
    area: i16,
    flag: bool,
}

thread_local! {
    static REMEMBERED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[unsafe(no_mangle)]
pub extern "C" fn lyracore_forget() {
    REMEMBERED.set(false);
}

#[reducer]
fn exercise(ctx: &ReducerContext) {
    assert_eq!(ctx.sender().to_byte_array(), [9; 32]);
    assert!(ctx.connection_id().is_none());
    assert!(ctx.timestamp.to_micros_since_unix_epoch() > 0);
    macro_rules! check {
        ($table:expr, $row:ident, $name:literal) => {{
            let table = $table;
            let first = table.insert($row {
                id: 0,
                value: 11,
                area: -2,
                flag: true,
            });
            assert_eq!(first.id, 1);
            let second = table.insert($row {
                id: 0,
                value: 12,
                ..first
            });
            assert_eq!(second.id, 2);
            assert_eq!(table.count(), 2);
            assert_eq!(table.iter().count(), 2);
            assert_eq!(table.value().find(11), Some(first.clone()));
            let scan = table.by_area().filter((-2i16, 11u32..=12u32));
            assert!(table.delete(first.clone()));
            assert_eq!(
                scan.collect::<Vec<_>>(),
                vec![first.clone(), second.clone()]
            );
            table.id().insert_or_update(first.clone());
            let changed = table.id().update($row {
                flag: false,
                ..first
            });
            assert_eq!(table.by_area().filter((-2i16, 11u32)).next(), Some(changed));
            let conflict = table
                .id()
                .try_insert_or_update($row { value: 12, ..first })
                .unwrap_err();
            assert_eq!(
                conflict.to_string(),
                concat!(
                    "insertion error on table `",
                    $name,
                    "`:duplicate unique column"
                )
            );
            assert!(table.id().find(1).is_none());
            assert!(table.id().delete(2));
            table.insert(second);
            assert_eq!(table.by_area().delete((-2i16, 12u32..)), 1);
            table.insert(first);
        }};
    }
    check!(ctx.db.saved(), Saved, "saved");
    check!(ctx.db.live(), Live, "live");
    REMEMBERED.set(true);
}

#[reducer]
fn refuse(ctx: &ReducerContext) -> Result<(), String> {
    assert!(REMEMBERED.get());
    // The engine chains two ordered ranges. Pending rows come before the
    // remaining committed rows, even for different keys. The live store goes
    // by the key alone.
    macro_rules! ranges {
        ($table:expr, $row:ident, $order:expr) => {{
            let table = $table;
            for value in [15, 13] {
                table.insert($row {
                    id: value.into(),
                    value,
                    area: -2,
                    flag: false,
                });
            }
            let values = table
                .by_area()
                .filter((-2i16, 10u32..))
                .map(|row| row.value);
            assert_eq!(values.collect::<Vec<_>>(), $order);
            assert_eq!(table.by_area().delete((-2i16, 13u32..)), 2);
        }};
    }
    ranges!(ctx.db.saved(), Saved, [13, 15, 11]);
    ranges!(ctx.db.live(), Live, [11, 13, 15]);
    assert_eq!(ctx.db.saved().clear(), 1);
    assert_eq!(ctx.db.live().clear(), 1);
    Err("both go back".into())
}

#[reducer]
fn verify(ctx: &ReducerContext) {
    assert!(!REMEMBERED.replace(true));
    assert!(ctx.db.saved().id().find(1).unwrap().flag);
    assert!(ctx.db.live().id().find(1).unwrap().flag);
}
