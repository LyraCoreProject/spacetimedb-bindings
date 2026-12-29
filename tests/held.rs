#![cfg(not(target_arch = "wasm32"))]

//! Rules with two saved tables, on a Host that has a row of the same text for every id.

use spacetimedb::native::{RULES, abi};
use spacetimedb::rt::registry::Registry;
use spacetimedb::{ReducerContext, reducer, table};
use std::cell::RefCell;
use std::ptr;
use std::rc::Rc;

unsafe extern "C" {
    fn lyracore_limit_drops_v1() -> u64;
}

#[table(accessor = label)]
struct Label {
    #[primary_key]
    id: u32,
    text: String,
}

#[table(accessor = note)]
struct Note {
    #[primary_key]
    id: u32,
    text: String,
}

thread_local! {
    static SEEN: RefCell<Vec<Rc<Label>>> = RefCell::default();
}

#[reducer]
fn see_label(ctx: &ReducerContext, id: u32) {
    let label = ctx.db.label().id().find_shared(id).unwrap();
    SEEN.with_borrow_mut(|seen| seen.push(label));
}

#[reducer]
fn read_note(ctx: &ReducerContext, id: u32) {
    assert!(ctx.db.note().id().find(id).is_some());
}

#[reducer]
fn write_note(ctx: &ReducerContext, id: u32) {
    let note = ctx.db.note().id().find(id).unwrap();
    ctx.db.note().id().update(note);
}

unsafe extern "C" fn scan(_: abi::Handle, scan: abi::Scan, rows: abi::Rows) -> abi::Status {
    const TEXT: [u8; 1_900] = [b'x'; 1_900];
    let mut row = unsafe { scan.key.get() }.to_vec();
    row.extend((TEXT.len() as u32).to_le_bytes());
    row.extend(TEXT);
    unsafe { (rows.row)(rows.ctx, row.as_slice().into(), [].as_slice().into()) }
}

unsafe extern "C" fn edit(_: abi::Handle, _: abi::Edit, generated: abi::Sink, count: *mut u64) -> abi::Status {
    unsafe {
        count.write(1);
        (generated.write)(generated.ctx, [].as_slice().into())
    }
}

unsafe extern "C" fn count(_: abi::Handle, _: u32, count: *mut u64) -> abi::Status {
    unsafe { count.write(1) };
    abi::OK
}

unsafe extern "C" fn sequence(_: abi::Handle, _: u32, _: u16, _: *mut [u8; 16]) -> abi::Status {
    abi::FAILURE
}

unsafe extern "C" fn time(_: abi::Handle, micros: *mut i64) -> abi::Status {
    unsafe { micros.write(0) };
    abi::OK
}

unsafe extern "C" fn sender(_: abi::Handle, sender: *mut [u8; 32]) -> abi::Status {
    unsafe { sender.write([0; 32]) };
    abi::OK
}

unsafe extern "C" fn log(_: abi::Handle, _: u8, _: abi::Bytes) -> abi::Status {
    abi::OK
}

unsafe extern "C" fn result(_: abi::Handle, _: abi::Bytes) -> abi::Status {
    abi::OK
}

const HOST: abi::Host = abi::Host {
    ctx: ptr::null_mut(),
    scan,
    edit,
    count,
    sequence,
    time,
    sender,
    log,
};

const NO_RESULT: abi::Sink = abi::Sink {
    ctx: ptr::null_mut(),
    write: result,
};

struct World(abi::Handle);

impl World {
    fn open() -> Self {
        let bind = |names: Vec<&String>| {
            let names = names.into_iter().zip(0..);
            names
                .map(|(name, id)| abi::Binding {
                    name: name.as_bytes().into(),
                    id,
                })
                .collect::<Vec<_>>()
        };
        let tables = Registry::load().unwrap().tables();
        let indexes = bind(tables.iter().flat_map(|table| &table.stored_indexes).collect());
        let tables = bind(tables.iter().map(|table| &table.stored_name).collect());
        let open = abi::Open {
            identity: [0; 32],
            tables: tables.as_slice().into(),
            indexes: indexes.as_slice().into(),
        };
        let mut world = ptr::null_mut();
        assert_eq!(unsafe { (RULES.open)(&open, &mut world) }, abi::OK);
        Self(world)
    }

    fn call(&self, reducer: &str, id: u32) {
        let mut reducers = Registry::load().unwrap().schema().reducers().unwrap().iter();
        let reducer = reducers.position(|known| known.source_name.as_ref() == reducer);
        let call = abi::Call {
            reducer: reducer.unwrap() as u32,
            args: id.to_le_bytes().as_slice().into(),
            connection: [0; 16],
            claims: [].as_slice().into(),
            host: &HOST,
        };
        assert_eq!(unsafe { (RULES.call)(self.0, &call, NO_RESULT) }, abi::OK);
        assert_eq!(unsafe { (RULES.finish)(self.0) }, abi::OK);
    }

    /// Whether the label from the first call is still held.
    fn holds_label(&self) -> bool {
        self.call("see_label", 1);
        SEEN.with_borrow(|seen| Rc::ptr_eq(&seen[0], seen.last().unwrap()))
    }
}

impl Drop for World {
    fn drop(&mut self) {
        unsafe { (RULES.close)(self.0) };
    }
}

#[test]
fn one_row_that_changes_again_and_again_never_reaches_the_limit() {
    let world = World::open();
    world.call("see_label", 1);
    for _ in 0..80_000 {
        world.call("write_note", 1);
    }
    assert!(world.holds_label());
}

#[test]
fn at_the_limit_only_the_largest_table_is_read_again() {
    let world = World::open();
    world.call("see_label", 1);
    for id in 0..80_000 {
        world.call("read_note", id);
    }
    assert!(world.holds_label());
    assert!(unsafe { lyracore_limit_drops_v1() } >= 1);
    assert_eq!(unsafe { lyracore_limit_drops_v1() }, 0);
}
