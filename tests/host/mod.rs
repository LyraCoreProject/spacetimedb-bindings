//! Opens the rules of a test on a Host that has a row of the same text for every id, until a call clears a
//! table.

use spacetimedb::native::{self, RULES, abi};
use spacetimedb::rt::registry::Registry;
use std::cell::Cell;
use std::ptr;

thread_local! {
    /// This call cleared the saved tables.
    static CLEARED: Cell<bool> = const { Cell::new(false) };
    /// The last number that a sequence gave.
    static NUMBER: Cell<i128> = const { Cell::new(0) };
}

unsafe extern "C" fn scan(_: abi::Handle, scan: abi::Scan, rows: abi::Rows) -> abi::Status {
    const TEXT: [u8; 1_900] = [b'x'; 1_900];
    if CLEARED.get() {
        return abi::OK;
    }
    let mut row = unsafe { scan.key.get() }.to_vec();
    row.extend((TEXT.len() as u32).to_le_bytes());
    row.extend(TEXT);
    unsafe { (rows.row)(rows.ctx, row.as_slice().into(), [].as_slice().into()) }
}

unsafe extern "C" fn edit(_: abi::Handle, edit: abi::Edit, generated: abi::Sink, count: *mut u64) -> abi::Status {
    if edit.kind == abi::CLEAR {
        CLEARED.set(true);
    }
    unsafe {
        count.write(1);
        (generated.write)(generated.ctx, [].as_slice().into())
    }
}

unsafe extern "C" fn count(_: abi::Handle, _: u32, count: *mut u64) -> abi::Status {
    unsafe { count.write(1) };
    abi::OK
}

/// The next number of the one sequence of this Host.
pub fn next_number() -> i128 {
    NUMBER.set(NUMBER.get() + 1);
    NUMBER.get()
}

unsafe extern "C" fn sequence(_: abi::Handle, _: u32, _: u16, next: *mut [u8; 16]) -> abi::Status {
    unsafe { next.write(next_number().to_le_bytes()) };
    abi::OK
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

fn all(table: &str) -> abi::Scan {
    let nothing = || [].as_slice().into();
    abi::Scan {
        table: native::slot(table) as u32,
        index: 0,
        kind: abi::ALL,
        page: 0,
        prefix_len: 0,
        key: nothing(),
        lower: nothing(),
        upper: nothing(),
    }
}

/// What the Host gets at the end of a call.
#[allow(dead_code)]
pub struct Changes {
    read: u32,
    /// Name, rows after the call, added and removed ones.
    pub tables: Vec<(&'static str, u64, u64, u64)>,
    pub rows: Vec<(u32, Vec<u8>)>,
}

pub struct World(abi::Handle);

impl World {
    pub fn open() -> Self {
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

    /// The changes of the call that the Host gets when it reads only the table with this name.
    #[allow(dead_code)]
    pub fn changes(&self, reducer: &str, id: u32, read: &str) -> Changes {
        unsafe extern "C" fn table(ctx: abi::Handle, changed: abi::Changed, read: *mut bool) -> abi::Status {
            let changes = unsafe { &mut *ctx.cast::<Changes>() };
            unsafe { read.write(changes.read == changed.table) };
            let abi::Changed { table, rows, added, removed } = changed;
            changes.tables.push((Registry::load().unwrap().tables()[table as usize].source_name, rows, added, removed));
            abi::OK
        }
        unsafe extern "C" fn emit(ctx: abi::Handle, table: u32, kind: u32, row: abi::Bytes) -> abi::Status {
            let changes = unsafe { &mut *ctx.cast::<Changes>() };
            assert_eq!(changes.read, table);
            changes.rows.push((kind, unsafe { row.get() }.to_vec()));
            abi::OK
        }
        assert_eq!(self.run(reducer, id), abi::OK);
        let mut changes = Changes {
            read: native::slot(read) as u32,
            tables: Vec::new(),
            rows: Vec::new(),
        };
        let sink = abi::Changes {
            ctx: ptr::from_mut(&mut changes).cast(),
            table,
            emit,
        };
        assert_eq!(unsafe { (RULES.prepare)(self.0, sink) }, abi::OK);
        assert_eq!(unsafe { (RULES.finish)(self.0) }, abi::OK);
        changes
    }

    pub fn call(&self, reducer: &str, id: u32) {
        assert_eq!(self.run(reducer, id), abi::OK);
        assert_eq!(unsafe { (RULES.finish)(self.0) }, abi::OK);
    }

    /// The Host undoes the call, as when it cannot commit.
    #[allow(dead_code)]
    pub fn call_and_undo(&self, reducer: &str, id: u32) {
        assert_eq!(self.run(reducer, id), abi::OK);
        assert_eq!(unsafe { (RULES.undo)(self.0) }, abi::OK);
    }

    #[allow(dead_code)]
    pub fn call_that_traps(&self, reducer: &str, id: u32) {
        assert_eq!(self.run(reducer, id), abi::FAILURE);
        assert_eq!(unsafe { (RULES.undo)(self.0) }, abi::OK);
    }

    #[allow(dead_code)]
    pub fn call_that_panics(&self, reducer: &str, id: u32) {
        assert_eq!(self.run(reducer, id), abi::PANIC);
    }

    /// The rows of a live table, as SQL reads them.
    #[allow(dead_code)]
    pub fn rows(&self, table: &str) -> Vec<Vec<u8>> {
        unsafe extern "C" fn row(ctx: abi::Handle, row: abi::Bytes, _: abi::Slice<u16>) -> abi::Status {
            unsafe { (*ctx.cast::<Vec<Vec<u8>>>()).push(row.get().to_vec()) };
            abi::OK
        }
        let mut found = Vec::new();
        let rows = abi::Rows {
            ctx: ptr::from_mut(&mut found).cast(),
            row,
        };
        assert_eq!(unsafe { (RULES.scan)(self.0, all(table), rows) }, abi::OK);
        found
    }

    #[allow(dead_code)]
    pub fn count(&self, table: &str) -> u64 {
        let mut count = 0;
        assert_eq!(unsafe { (RULES.count)(self.0, all(table).table, &mut count) }, abi::OK);
        count
    }

    /// The answer to a reader that fails at its first row, and how many rows it got.
    #[allow(dead_code)]
    pub fn rows_for_a_reader_that_fails(&self, table: &str) -> (abi::Status, u32) {
        unsafe extern "C" fn row(ctx: abi::Handle, _: abi::Bytes, _: abi::Slice<u16>) -> abi::Status {
            unsafe { *ctx.cast::<u32>() += 1 };
            abi::FAILURE
        }
        let mut found = 0;
        let rows = abi::Rows {
            ctx: ptr::from_mut(&mut found).cast(),
            row,
        };
        (unsafe { (RULES.scan)(self.0, all(table), rows) }, found)
    }

    /// A write to a live table from SQL. It is undone when it fails.
    #[allow(dead_code)]
    pub fn sql(&self, table: &str, kind: u32, row: &[u8]) -> Result<u64, abi::Status> {
        self.statement(table, kind, &[row.to_vec()])
    }

    /// One SQL statement with an edit for each row.
    #[allow(dead_code)]
    pub fn statement(&self, table: &str, kind: u32, rows: &[Vec<u8>]) -> Result<u64, abi::Status> {
        let mut sum = 0;
        for row in rows {
            let edit = abi::Edit {
                kind,
                scan: all(table),
                row: row.as_slice().into(),
            };
            let mut count = 0;
            let status = unsafe { (RULES.edit)(self.0, edit, NO_RESULT, &mut count) };
            if status != abi::OK {
                assert_eq!(unsafe { (RULES.undo)(self.0) }, abi::OK);
                return Err(status);
            }
            sum += count;
        }
        assert_eq!(unsafe { (RULES.finish)(self.0) }, abi::OK);
        Ok(sum)
    }

    /// Gives a new world the rows of a live table, as a whole reload does.
    #[allow(dead_code)]
    pub fn import(&self, table: &str, rows: &[Vec<u8>]) {
        unsafe extern "C" {
            fn lyracore_import_v1(world: abi::Handle, table: u32, rows: abi::Bytes, ends: abi::Slice<usize>)
            -> abi::Status;
        }
        let ends = rows.iter().scan(0, |end, row| {
            *end += row.len();
            Some(*end)
        });
        let (ends, rows) = (Vec::from_iter(ends), rows.concat());
        let table = native::slot(table) as u32;
        let status = unsafe { lyracore_import_v1(self.0, table, rows.as_slice().into(), ends.as_slice().into()) };
        assert_eq!(status, abi::OK);
    }

    /// The Host names a write to this table that no reducer made.
    #[allow(dead_code)]
    pub fn outside_write(&self, table: &str) {
        unsafe extern "C" {
            fn lyracore_outside_write_v1(world: abi::Handle, table: u32) -> abi::Status;
        }
        let table = native::slot(table) as u32;
        assert_eq!(unsafe { lyracore_outside_write_v1(self.0, table) }, abi::OK);
    }

    fn run(&self, reducer: &str, id: u32) -> abi::Status {
        let mut reducers = Registry::load().unwrap().schema().reducers().unwrap().iter();
        let reducer = reducers.position(|known| known.source_name.as_ref() == reducer);
        let args = id.to_le_bytes();
        let call = abi::Call {
            reducer: reducer.unwrap() as u32,
            args: args.as_slice().into(),
            connection: [0; 16],
            claims: [].as_slice().into(),
            host: &HOST,
        };
        CLEARED.set(false);
        unsafe { (RULES.call)(self.0, &call, NO_RESULT) }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        unsafe { (RULES.close)(self.0) };
    }
}
