use super::{Table, abi, catch, check};
use crate::rt::registry::CallError;
use spacetimedb_lib::{RawModuleDef, bsatn};

pub struct Context<'call> {
    pub(super) host: &'call abi::Host,
    pub connection: [u8; 16],
    pub claims: &'call [u8],
}

impl Context<'_> {
    pub fn time(&self) -> Result<i64, abi::Status> {
        let mut micros = 0;
        check(unsafe { (self.host.time)(self.host.ctx, &mut micros) })?;
        Ok(micros)
    }

    pub fn sender(&self) -> Result<[u8; 32], abi::Status> {
        let mut identity = [0; 32];
        check(unsafe { (self.host.sender)(self.host.ctx, &mut identity) })?;
        Ok(identity)
    }

    pub fn log(&self, level: u8, message: &str) -> Result<(), abi::Status> {
        check(unsafe { (self.host.log)(self.host.ctx, level, message.as_bytes().into()) })
    }

    pub fn next(&self, table: Table, column: u16) -> Result<i128, abi::Status> {
        let mut bytes = [0; 16];
        check(unsafe { (self.host.sequence)(self.host.ctx, table.0, column, &mut bytes) })?;
        Ok(i128::from_le_bytes(bytes))
    }
}

pub trait Module: Sized + 'static {
    fn describe() -> RawModuleDef;
    fn open(
        identity: [u8; 32],
        tables: &[abi::Binding],
        indexes: &[abi::Binding],
    ) -> Result<Self, abi::Status>;
    fn call(
        &mut self,
        ctx: &mut Context<'_>,
        id: u32,
        args: &[u8],
    ) -> Result<Option<Vec<u8>>, CallError>;
    fn prepare(
        &mut self,
        emit: &mut dyn FnMut(Table, u32, &[u8]) -> Result<(), abi::Status>,
    ) -> Result<(), abi::Status>;
    fn finish(&mut self);
    fn undo(&mut self);
    fn scan(
        &self,
        scan: &abi::Scan,
        visit: &mut dyn FnMut(&[u8]) -> Result<(), abi::Status>,
    ) -> Result<(), abi::Status>;
    fn edit(
        &mut self,
        kind: u32,
        scan: &abi::Scan,
        row: &[u8],
    ) -> Result<(u64, Vec<u8>), abi::Status>;
    fn count(&self, table: Table) -> Result<u64, abi::Status>;
    fn import<'a>(
        &mut self,
        _: Table,
        _: impl ExactSizeIterator<Item = &'a [u8]>,
    ) -> Result<(), abi::Status> {
        Err(abi::FAILURE)
    }
    /// The Host itself wrote to this saved table since the last call.
    fn outside_write(&mut self, _: Table) {}
}

pub const fn rules<M: Module>() -> abi::Rules {
    abi::Rules {
        header: abi::HEADER,
        describe: describe::<M>,
        open: open::<M>,
        call: call::<M>,
        prepare: prepare::<M>,
        finish: finish::<M>,
        undo: undo::<M>,
        close: close::<M>,
        scan: scan::<M>,
        edit: edit::<M>,
        count: count::<M>,
    }
}

unsafe extern "C" fn describe<M: Module>(sink: abi::Sink) -> abi::Status {
    catch(|| match bsatn::to_vec(&M::describe()) {
        Ok(bytes) => unsafe { (sink.write)(sink.ctx, bytes.as_slice().into()) },
        Err(_) => abi::FAILURE,
    })
}

// The optional entry points read only these fields before dispatching to the concrete Module.
#[repr(C)]
#[derive(Clone, Copy)]
struct Entries {
    import: unsafe fn(abi::Handle, Table, &[u8], &[usize]) -> Result<(), abi::Status>,
    outside_write: unsafe fn(abi::Handle, Table),
}

#[repr(C)]
struct Instance<M> {
    entries: Entries,
    module: M,
}

#[unsafe(no_mangle)]
unsafe extern "C" fn lyracore_import_v1(
    world: abi::Handle,
    table: u32,
    bytes: abi::Bytes,
    ends: abi::Slice<usize>,
) -> abi::Status {
    catch(|| {
        let entries = unsafe { *world.cast::<Entries>() };
        unsafe { (entries.import)(world, Table(table), bytes.get(), ends.get()) }
            .err()
            .unwrap_or(abi::OK)
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn lyracore_outside_write_v1(world: abi::Handle, table: u32) -> abi::Status {
    catch(|| {
        let entries = unsafe { *world.cast::<Entries>() };
        unsafe { (entries.outside_write)(world, Table(table)) };
        abi::OK
    })
}

unsafe fn outside_write<M: Module>(world: abi::Handle, table: Table) {
    unsafe { &mut (*world.cast::<Instance<M>>()).module }.outside_write(table);
}

unsafe fn import<M: Module>(
    world: abi::Handle,
    table: Table,
    bytes: &[u8],
    ends: &[usize],
) -> Result<(), abi::Status> {
    let module = unsafe { &mut (*world.cast::<Instance<M>>()).module };
    let mut start = 0;
    let rows = ends.iter().map(|&end| {
        let row = &bytes[start..end];
        start = end;
        row
    });
    module.import(table, rows)
}

unsafe extern "C" fn open<M: Module>(args: *const abi::Open, out: *mut abi::Handle) -> abi::Status {
    catch(|| {
        let open = unsafe { &*args };
        let world = unsafe { M::open(open.identity, open.tables.get(), open.indexes.get()) };
        match world {
            Ok(world) => {
                let instance = Instance {
                    entries: Entries {
                        import: import::<M>,
                        outside_write: outside_write::<M>,
                    },
                    module: world,
                };
                unsafe { out.write(Box::into_raw(Box::new(instance)).cast()) };
                abi::OK
            }
            Err(status) => status,
        }
    })
}

// Only the explicit reducer trap can use the ordinary failure path. The outer ABI guard
// must still see every unexpected unwind, including a panic in a table or a callback.
fn dispatch(
    f: impl FnOnce() -> abi::Status,
    log: impl FnOnce(&str) -> Result<(), abi::Status>,
) -> abi::Status {
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(status) => status,
        Err(payload) => match payload.downcast::<crate::ReducerTrap>() {
            Ok(trap) => log(&trap.0).err().unwrap_or(abi::FAILURE),
            Err(payload) => resume_unwind(payload),
        },
    }
}

unsafe extern "C" fn call<M: Module>(
    world: abi::Handle,
    args: *const abi::Call,
    out: abi::Sink,
) -> abi::Status {
    catch(|| {
        let call = unsafe { &*args };
        let mut ctx = Context {
            host: unsafe { &*call.host },
            connection: call.connection,
            claims: unsafe { call.claims.get() },
        };
        let world = unsafe { &mut (*world.cast::<Instance<M>>()).module };
        let host = ctx.host;
        dispatch(
            || match world.call(&mut ctx, call.reducer, unsafe { call.args.get() }) {
                Ok(None) => abi::OK,
                Ok(Some(value)) => unsafe { (out.write)(out.ctx, value.as_slice().into()) },
                Err(CallError::UnknownReducer(_) | CallError::InvalidArguments(_)) => abi::FAILURE,
                Err(CallError::User(error)) => {
                    match unsafe { (out.write)(out.ctx, error.as_bytes().into()) } {
                        abi::OK => abi::USER,
                        status => status,
                    }
                }
            },
            |message| {
                check(unsafe {
                    (host.log)(
                        host.ctx,
                        crate::sys::LogLevel::Panic as u8,
                        message.as_bytes().into(),
                    )
                })
            },
        )
    })
}

unsafe extern "C" fn prepare<M: Module>(world: abi::Handle, sink: abi::Changes) -> abi::Status {
    catch(|| {
        let world = unsafe { &mut (*world.cast::<Instance<M>>()).module };
        world
            .prepare(&mut |table, kind, row| {
                check(unsafe { (sink.emit)(sink.ctx, table.0, kind, row.into()) })
            })
            .err()
            .unwrap_or(abi::OK)
    })
}

unsafe extern "C" fn finish<M: Module>(world: abi::Handle) -> abi::Status {
    catch(|| {
        unsafe { &mut (*world.cast::<Instance<M>>()).module }.finish();
        abi::OK
    })
}

unsafe extern "C" fn undo<M: Module>(world: abi::Handle) -> abi::Status {
    catch(|| {
        unsafe { &mut (*world.cast::<Instance<M>>()).module }.undo();
        abi::OK
    })
}

unsafe extern "C" fn close<M: Module>(world: abi::Handle) -> abi::Status {
    catch(|| {
        drop(unsafe { Box::from_raw(world.cast::<Instance<M>>()) });
        abi::OK
    })
}

unsafe extern "C" fn scan<M: Module>(
    world: abi::Handle,
    scan: abi::Scan,
    rows: abi::Rows,
) -> abi::Status {
    catch(|| {
        let world = unsafe { &(*world.cast::<Instance<M>>()).module };
        world
            .scan(&scan, &mut |row| {
                check(unsafe { (rows.row)(rows.ctx, row.into(), [].as_slice().into()) })
            })
            .err()
            .unwrap_or(abi::OK)
    })
}

unsafe extern "C" fn edit<M: Module>(
    world: abi::Handle,
    edit: abi::Edit,
    sink: abi::Sink,
    count: *mut u64,
) -> abi::Status {
    catch(|| {
        let world = unsafe { &mut (*world.cast::<Instance<M>>()).module };
        match world.edit(edit.kind, &edit.scan, unsafe { edit.row.get() }) {
            Ok((n, generated)) => {
                unsafe { count.write(n) };
                if matches!(edit.kind, abi::INSERT | abi::UPDATE) {
                    unsafe { (sink.write)(sink.ctx, generated.as_slice().into()) }
                } else {
                    abi::OK
                }
            }
            Err(status) => status,
        }
    })
}

unsafe extern "C" fn count<M: Module>(
    world: abi::Handle,
    table: u32,
    count: *mut u64,
) -> abi::Status {
    catch(
        || match unsafe { &(*world.cast::<Instance<M>>()).module }.count(Table(table)) {
            Ok(n) => {
                unsafe { count.write(n) };
                abi::OK
            }
            Err(status) => status,
        },
    )
}

#[test]
fn only_an_explicit_reducer_trap_rolls_back_without_a_fence() {
    let mut log = String::new();
    let status = catch(|| {
        dispatch(
            || crate::trap("abort this call"),
            |msg| {
                log.push_str(msg);
                Ok(())
            },
        )
    });
    assert_eq!(status, abi::FAILURE);
    assert_eq!(log, "abort this call");
    assert_eq!(
        catch(|| dispatch(|| panic!("fault"), |_| Ok(()))),
        abi::PANIC
    );
    assert_eq!(
        catch(|| dispatch(|| crate::trap("error"), |_| Err(abi::PANIC))),
        abi::PANIC
    );
    assert_eq!(catch(|| crate::trap("outside a reducer")), abi::PANIC);
}
