#![cfg(not(target_arch = "wasm32"))]

use spacetimedb::native::live::{Key, LiveTable};
use spacetimedb::rt::registry::{CallError, Registry};
use spacetimedb::spacetimedb_lib::db::raw_def::v10::RawModuleDefV10Section;
use spacetimedb::spacetimedb_lib::{RawModuleDef, bsatn};
use spacetimedb::{CaseConversionPolicy, ReducerContext, ScheduleAt, reducer, table};
use std::sync::atomic::{AtomicU32, Ordering};

#[path = "fixtures/idc_receiver/lib.rs"]
mod receiver;

static TOTAL: AtomicU32 = AtomicU32::new(0);

#[reducer(name = "first")]
fn z_add(_: &ReducerContext, amount: u32) -> Result<(), &'static str> {
    if amount == 0 {
        return Err("zero");
    }
    TOTAL.fetch_add(amount, Ordering::Relaxed);
    Ok(())
}

#[reducer(init)]
fn a_setup(_: &ReducerContext) {}

#[test]
fn dispatch_by_schema_id() {
    let registry = Registry::load().unwrap();
    let reducers = registry.schema().reducers().unwrap();
    assert_eq!(reducers[0].source_name.as_ref(), "a_setup");
    assert_eq!(reducers[1].source_name.as_ref(), "z_add");
    let ctx = ReducerContext::__dummy();
    registry.call(0, &ctx, &[]).unwrap();
    registry.call(1, &ctx, &7u32.to_le_bytes()).unwrap();
    for bytes in [&[1, 2][..], &[1, 2, 3, 4, 5][..]] {
        assert!(matches!(
            registry.call(1, &ctx, bytes),
            Err(CallError::InvalidArguments(_))
        ));
    }
    assert_eq!(
        registry.call(1, &ctx, &[0; 4]),
        Err(CallError::User("zero".into()))
    );
    assert_eq!(
        registry.call(reducers.len(), &ctx, &[]),
        Err(CallError::UnknownReducer(reducers.len()))
    );
    assert_eq!(TOTAL.load(Ordering::Relaxed), 7);
}

#[spacetimedb::settings]
const CASE_CONVERSION_POLICY: CaseConversionPolicy = CaseConversionPolicy::None;

#[table(
    accessor = items,
    name = "volatile_items",
    public,
    index(accessor = by_owner, name = "by_owner_key", btree(columns = [owner, serial]))
)]
struct Items {
    #[primary_key]
    #[auto_inc]
    id: u64,
    #[unique]
    name: String,
    owner: i32,
    #[auto_inc]
    serial: u32,
    #[default(2u16)]
    quantity: u16,
}

#[table(accessor = volatile_alarms, name = "saved_alarms", scheduled(zz_alarm))]
struct Alarm {
    #[primary_key]
    #[auto_inc]
    scheduled_id: u64,
    scheduled_at: ScheduleAt,
}

#[reducer]
fn zz_alarm(_: &ReducerContext, _row: Alarm) {}

#[table(accessor = zzz_outbox, outbox(receiver::receive_ping))]
struct Mail {
    #[primary_key]
    #[auto_inc]
    id: u64,
    #[target]
    destination: receiver::Identity,
    body: String,
}

#[reducer(on_result(zzz_outbox))]
fn zz_done(_: &ReducerContext, _row: Mail, _result: Result<(), String>) {}

#[table(accessor = sent, event, public)]
struct Sent {
    body: String,
}

#[test]
fn describe_in_wasm_order_and_link_callbacks() {
    let registry = Registry::load().unwrap();
    let RawModuleDef::V10(schema) = bsatn::from_slice(registry.describe()).unwrap() else {
        panic!("expected V10");
    };
    assert!(matches!(
        schema.sections.first(),
        Some(RawModuleDefV10Section::CaseConversionPolicy(
            CaseConversionPolicy::None
        ))
    ));
    assert_eq!(
        schema.lifecycle_reducers().unwrap()[0]
            .function_name
            .as_ref(),
        "a_setup"
    );
    let schedule = &schema.schedules().unwrap()[0];
    assert_eq!(schedule.table_name.as_ref(), "volatile_alarms");
    assert_eq!(schedule.function_name.as_ref(), "zz_alarm");
    let outbox = &schema.outboxes().unwrap()[0];
    assert_eq!(outbox.remote_reducer.as_ref(), "wire_ping");
    assert_eq!(outbox.on_result_reducer.as_deref(), Some("zz_done"));
    assert_eq!(outbox.arg_columns, [2.into()]);
    assert_eq!(
        registry.tables()[0].stored_indexes,
        [
            "volatile_items_id_idx_btree",
            "volatile_items_name_idx_btree",
            "by_owner_key"
        ]
    );
    let tables: Vec<_> = registry
        .tables()
        .iter()
        .map(|table| (table.source_name, table.stored_name.as_str(), table.live))
        .collect();
    assert_eq!(
        tables,
        [
            ("items", "volatile_items", true),
            ("sent", "sent", true),
            ("volatile_alarms", "saved_alarms", false),
            ("zzz_outbox", "zzz_outbox", false),
        ]
    );
}

#[test]
fn project_by_index_and_generate_in_column_order() {
    type T = items__TableHandle;
    let mut row = Items {
        id: 0,
        name: "ink".into(),
        owner: -3,
        serial: 0,
        quantity: 1,
    };
    let mut columns = vec![];
    T::generate(&mut row, &mut |col| {
        columns.push(col);
        Ok(80 + i128::from(col))
    })
    .unwrap();
    assert_eq!(columns, [0, 3]);
    T::generate(&mut row, &mut |_| panic!("already assigned")).unwrap();
    let copy = T::copy_row(&row);
    assert_eq!(T::key(&copy, 0), Key::from(&80u64));
    assert_eq!(T::key(&copy, 1), Key::from(&String::from("ink")));
    assert_eq!(
        T::key(&copy, 2),
        Key::tuple([Key::from(&-3i32), Key::from(&83u32)])
    );
}

#[test]
fn only_live_tables_mount() {
    let mut store = spacetimedb::native::live::Store::default();
    for (id, table) in Registry::load().unwrap().tables().iter().enumerate() {
        if table.live {
            store.mount(id, table.kind);
        }
    }
    assert_eq!(store.count(0), Ok(0));
    assert_eq!(store.count(1), Ok(0));
    assert_eq!(store.count(2), Err(spacetimedb::Errno::NO_SUCH_TABLE));
    assert_eq!(store.count(3), Err(spacetimedb::Errno::NO_SUCH_TABLE));
}
