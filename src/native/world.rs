use super::held::Answers;
use super::live::{self, Change, Kind, Mutation, Query, Store, Watcher};
use super::{Changes, Context, Module, Scan, Table, abi, rules};
use crate::rt::registry::{CallError, Registry};
use crate::{AuthCtx, ConnectionId, Errno, Identity, JwtClaims, Local, ReducerContext, Timestamp};
use smallvec::{SmallVec, smallvec};
use spacetimedb_lib::db::raw_def::v9::RawIndexAlgorithm;
use spacetimedb_lib::{AlgebraicType, RawModuleDef};
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ptr;

pub static RULES: abi::Rules = rules::<World>();

pub(super) struct Index {
    pub id: u32,
    pub types: SmallVec<[AlgebraicType; 3]>,
}

pub(super) struct Bound {
    pub id: Table,
    pub kind: &'static Kind,
    pub live: bool,
    pub indexes: Vec<Index>,
    /// Counts the edits of a saved table by this Module, the end of each call that made one, and the
    /// writes that the Host names.
    pub edits: u64,
    pub held: Option<Answers>,
    /// What [`crate::Table::on_write`] asked for on a saved table.
    pub watch: Vec<Watcher>,
}

pub(super) struct World {
    pub tables: Vec<Bound>,
    pub slots: HashMap<u32, usize>,
    pub store: Store,
    /// No less than what the tables hold.
    pub held_bytes: usize,
    /// The outside writes at the start of this call. They happen only between calls.
    pub outside: u64,
    edited: Vec<usize>,
    /// The number of [`watchers`] under which the tables have their watchers.
    watchers: u64,
    identity: Identity,
}

pub(super) struct Active<'a> {
    pub world: &'a mut World,
    pub ctx: &'a Context<'a>,
}

thread_local! {
    static ACTIVE: RefCell<*mut ()> = const { RefCell::new(ptr::null_mut()) };
    static OUTSIDE_WRITES: Cell<u64> = const { Cell::new(0) };
    static ENDED_CALLS: Cell<u64> = const { Cell::new(0) };
    static WATCHERS: Cell<u64> = const { Cell::new(1) };
}

/// The tables keep a watcher of [`crate::Table::on_write`] while this number stays the same. Keep the
/// number next to what the watchers follow, and register again when it is another one. It is never 0.
/// A patch changes it, another Shard on this thread, and a call that ended inside a watcher. A whole
/// reload starts with new statics.
pub fn watchers() -> u64 {
    WATCHERS.get()
}

/// The next call finds no watchers. For a patch, which must not leave closures of the old code.
/// The number changes at once. The watchers go when a call ends or starts, so a destructor that writes
/// while a call unwinds can still reach them.
pub fn drop_watchers() {
    WATCHERS.set(WATCHERS.get() + 1);
}

/// Moves every table revision. For a write that this Module did not make and that nobody names.
pub fn outside_write() {
    OUTSIDE_WRITES.set(OUTSIDE_WRITES.get() + 1);
}

/// Grows at the end of each call, when it committed and when it was undone.
pub fn ended_calls() -> u64 {
    ENDED_CALLS.get()
}

impl Bound {
    /// Names the row of a write that happened, or no row where only the table is known.
    pub fn tell(&self, before: Option<&dyn Any>, after: Option<&dyn Any>) {
        live::tell(&self.watch, before, after);
    }
}

impl Active<'_> {
    pub fn edit(
        &mut self,
        slot: usize,
        kind: u32,
        scan: Scan<'_>,
        row: &[u8],
    ) -> Result<(u64, Vec<u8>), abi::Status> {
        if !self.world.edited(slot) {
            self.world.edited.push(slot);
        }
        self.world.store.empty[slot] = false;
        let bound = &mut self.world.tables[slot];
        bound.edits += 1;
        self.ctx.edit(bound.id, kind, scan, row)
    }

    fn enter<R>(&mut self, f: impl FnOnce() -> R) -> R {
        struct Exit;
        impl Drop for Exit {
            fn drop(&mut self) {
                ACTIVE.with_borrow_mut(|p| *p = ptr::null_mut());
            }
        }
        assert!(ACTIVE.with_borrow(|p| p.is_null()), "nested native call");
        ACTIVE.with_borrow_mut(|p| *p = ptr::from_mut(self).cast());
        let _exit = Exit;
        f()
    }
}

#[inline]
pub(super) fn with<R>(f: impl FnOnce(&mut Active<'_>) -> R) -> R {
    ACTIVE.with_borrow_mut(|p| {
        // enter keeps the exclusive borrow on this thread until Exit, even on unwind.
        let call = unsafe { p.cast::<Active<'_>>().as_mut() }.expect("table access outside a reducer");
        f(call)
    })
}

pub(crate) fn log(level: u8, message: &str) {
    ACTIVE.with(|active| {
        if let Ok(p) = active.try_borrow_mut() {
            // A log outside a reducer has no Shard to write to.
            if let Some(call) = unsafe { p.cast::<Active<'_>>().as_ref() } {
                let _ = call.ctx.log(level, message);
            }
        }
    });
}

pub fn slot(name: &str) -> usize {
    Registry::load()
        .unwrap()
        .tables()
        .iter()
        .position(|t| t.source_name == name)
        .expect("unregistered table")
}

fn bindings(entries: &[abi::Binding]) -> Result<HashMap<&str, u32>, abi::Status> {
    let mut names = HashMap::new();
    let mut ids = HashSet::new();
    for entry in entries {
        let name = std::str::from_utf8(unsafe { entry.name.get() }).map_err(|_| abi::FAILURE)?;
        if names.insert(name, entry.id).is_some() || !ids.insert(entry.id) {
            return Err(abi::FAILURE);
        }
    }
    Ok(names)
}

fn status(err: Errno) -> abi::Status {
    match err {
        Errno::UNIQUE_ALREADY_EXISTS => abi::UNIQUE,
        Errno::NO_SUCH_ROW => abi::MISSING,
        Errno::AUTO_INC_OVERFLOW => abi::OVERFLOW,
        _ => abi::FAILURE,
    }
}

impl World {
    pub fn revision(&self, slot: usize) -> u64 {
        let bound = &self.tables[slot];
        self.outside
            + if bound.live {
                self.store.revision_of(slot)
            } else {
                bound.edits
            }
    }

    /// Whether this call wrote to a saved table.
    pub fn edited(&self, slot: usize) -> bool {
        self.edited.contains(&slot)
    }

    /// Drops the watchers from before a patch, or from before this thread served another Shard.
    fn check_watchers(&mut self) {
        if self.watchers != watchers() {
            drop_watchers();
            self.watchers = watchers();
            self.store.unwatch();
            self.tables.iter_mut().for_each(|bound| bound.watch.clear());
        }
    }

    /// The engine can change the order of rows at a commit, and an undo restores them.
    fn end_edits(&mut self, undone: bool) {
        ENDED_CALLS.set(ENDED_CALLS.get() + 1);
        for slot in self.edited.drain(..) {
            self.store.empty[slot] = false;
            let bound = &mut self.tables[slot];
            bound.edits += 1;
            if let Some(held) = &mut bound.held {
                held.end_call();
            }
            if undone {
                bound.tell(None, None);
            }
        }
    }

    fn live(&self, id: u32) -> Result<usize, abi::Status> {
        self.slots
            .get(&id)
            .copied()
            .filter(|&slot| self.tables[slot].live)
            .ok_or(abi::FAILURE)
    }

    fn index(&self, slot: usize, id: u32) -> Result<usize, abi::Status> {
        self.tables[slot]
            .indexes
            .iter()
            .position(|i| i.id == id)
            .ok_or(abi::FAILURE)
    }

    fn filter(&self, slot: usize, s: &abi::Scan) -> Result<(usize, Query), abi::Status> {
        let n = self.index(slot, s.index)?;
        let scan = match s.kind {
            abi::POINT => Scan::Point {
                index: s.index,
                key: unsafe { s.key.get() },
            },
            abi::RANGE => Scan::Range {
                index: s.index,
                prefix: unsafe { s.key.get() },
                columns: s.prefix_len,
                lower: unsafe { s.lower.get() },
                upper: unsafe { s.upper.get() },
            },
            _ => return Err(abi::FAILURE),
        };
        Ok((n, self.tables[slot].indexes[n].query(scan).map_err(status)?))
    }
}

impl Index {
    pub fn query(&self, scan: Scan<'_>) -> Result<Query, Errno> {
        match scan {
            Scan::Point { key, .. } => Query::point_bsatn(&self.types, key),
            Scan::Range {
                prefix,
                columns,
                lower,
                upper,
                ..
            } => Query::range_bsatn(&self.types, columns.into(), prefix, lower, upper),
            Scan::All => Err(Errno::NO_SUCH_INDEX),
        }
    }
}

impl Module for World {
    fn describe() -> RawModuleDef {
        RawModuleDef::V10(Registry::load().unwrap().schema().clone())
    }

    fn open(identity: [u8; 32], tables: &[abi::Binding], indexes: &[abi::Binding]) -> Result<Self, abi::Status> {
        let registry = Registry::load().map_err(|_| abi::FAILURE)?;
        let schema = registry.schema();
        let mut types = schema.typespace().cloned().unwrap_or_default();
        let mut names = bindings(tables)?;
        let mut ids = bindings(indexes)?;
        let mut store = Store::default();
        let mut slots = HashMap::new();
        let mut tables = Vec::new();
        for (slot, (table, def)) in registry
            .tables()
            .iter()
            .zip(schema.tables().into_iter().flatten())
            .enumerate()
        {
            let id = Table(names.remove(table.stored_name.as_str()).ok_or(abi::FAILURE)?);
            let mut row = AlgebraicType::Ref(def.product_type_ref);
            types.inline_typerefs_in_type(&mut row).map_err(|_| abi::FAILURE)?;
            let AlgebraicType::Product(row) = row else {
                return Err(abi::FAILURE);
            };
            let mut indexes = Vec::new();
            for (name, index) in table.stored_indexes.iter().zip(&def.indexes) {
                let id = ids.remove(name.as_str()).ok_or(abi::FAILURE)?;
                let ty = |c: spacetimedb_primitives::ColId| row.elements[c.0 as usize].algebraic_type.clone();
                let types = match &index.algorithm {
                    RawIndexAlgorithm::BTree { columns } | RawIndexAlgorithm::Hash { columns } => {
                        columns.iter().map(ty).collect()
                    }
                    RawIndexAlgorithm::Direct { column } => smallvec![ty(*column)],
                    _ => return Err(abi::FAILURE),
                };
                indexes.push(Index { id, types });
            }
            if table.live {
                store.mount(slot, table.kind);
            } else {
                assert!(table.kind.home.is_none(), "{} is saved and cannot have a home", table.kind.name);
            }
            slots.insert(id.0, slot);
            tables.push(Bound {
                id,
                kind: table.kind,
                live: table.live,
                indexes,
                edits: 0,
                held: None,
                watch: Vec::new(),
            });
        }
        if !names.is_empty() || !ids.is_empty() {
            return Err(abi::FAILURE);
        }
        store.empty.resize(tables.len(), false);
        crate::logger::__preinit__15_init_log();
        Ok(Self {
            tables,
            slots,
            store,
            held_bytes: 0,
            outside: OUTSIDE_WRITES.get(),
            edited: Vec::new(),
            watchers: 0,
            identity: Identity::from_byte_array(identity),
        })
    }

    fn call(&mut self, ctx: &mut Context<'_>, id: u32, args: &[u8]) -> Result<Option<Vec<u8>>, CallError> {
        self.check_watchers();
        let sender = Identity::from_byte_array(ctx.sender().expect("Host sender"));
        let connection = ConnectionId::from_le_byte_array(ctx.connection);
        let time = Timestamp::from_micros_since_unix_epoch(ctx.time().expect("Host time"));
        let mut reducer = ReducerContext::new(
            Local::__host(),
            sender,
            (connection != ConnectionId::ZERO).then_some(connection),
            time,
        );
        reducer.module_identity = self.identity;
        let jwt = (!ctx.claims.is_empty()).then(|| String::from_utf8(ctx.claims.to_vec()).expect("Host JWT"));
        reducer.sender_auth = AuthCtx::new(sender == self.identity, move || jwt.map(JwtClaims::new));
        if self.outside != OUTSIDE_WRITES.get() {
            self.outside = OUTSIDE_WRITES.get();
            self.store.empty.fill(false);
        }
        let mut active = Active { world: self, ctx };
        active.enter(|| Registry::load().unwrap().call(id as usize, &reducer, args))?;
        Ok(None)
    }

    fn prepare(&mut self, changes: &Changes) -> Result<(), abi::Status> {
        for &slot in self.store.touched() {
            let id = self.tables[slot].id;
            let numbers = self.store.rows(slot).map(|rows| rows.changed());
            // A home gives no numbers, because it would have to count its rows.
            let (rows, added, removed) = numbers.unwrap_or_default();
            let changed = abi::Changed { table: id.0, rows, added, removed };
            if numbers.is_some_and(|(_, added, removed)| added + removed == 0) || !changes.table(changed)? {
                continue;
            }
            let mut failure = abi::FAILURE;
            self.store
                .changes(slot, &mut |kind, row| {
                    let kind = match kind {
                        Change::Removed => abi::REMOVED,
                        Change::Added => abi::ADDED,
                        Change::Event => abi::EVENT,
                    };
                    changes.emit(id, kind, row).map_err(|s| {
                        failure = s;
                        Errno::HOST_CALL_FAILURE
                    })
                })
                .map_err(|_| failure)?;
        }
        Ok(())
    }

    fn finish(&mut self) {
        self.store.finish();
        self.end_edits(false);
    }
    fn undo(&mut self) {
        // The watcher that ended this call would end the undo as well.
        self.check_watchers();
        self.store.undo();
        self.end_edits(true);
    }

    fn outside_write(&mut self, id: Table) {
        let Some(&slot) = self.slots.get(&id.0) else {
            return;
        };
        self.store.empty[slot] = false;
        let bound = &mut self.tables[slot];
        bound.edits += 1;
        if let Some(held) = &mut bound.held {
            held.clear(false);
        }
        bound.tell(None, None);
    }

    fn import<'a>(&mut self, id: Table, mut rows: impl ExactSizeIterator<Item = &'a [u8]>) -> Result<(), abi::Status> {
        let slot = self.live(id.0)?;
        rows.try_for_each(|row| self.store.import(slot, row).map_err(status))
    }

    fn count(&self, id: Table) -> Result<u64, abi::Status> {
        self.store.count(self.live(id.0)?).map_err(status)
    }

    fn scan(&self, s: &abi::Scan, visit: &mut dyn FnMut(&[u8]) -> Result<(), abi::Status>) -> Result<(), abi::Status> {
        let slot = self.live(s.table)?;
        let mut failure = abi::FAILURE;
        let mut sink = |row: &[u8]| {
            visit(row).map_err(|s| {
                failure = s;
                Errno::HOST_CALL_FAILURE
            })
        };
        if s.kind == abi::ALL {
            self.store.export(slot, &mut sink)
        } else {
            let (index, query) = self.filter(slot, s)?;
            self.store.scan(slot, index, query, &mut sink)
        }
        .map_err(|_| failure)
    }

    fn edit(&mut self, kind: u32, s: &abi::Scan, row: &[u8]) -> Result<(u64, Vec<u8>), abi::Status> {
        let slot = self.live(s.table)?;
        let mutation = match kind {
            abi::INSERT => Mutation::Insert(row),
            abi::UPDATE if s.kind == abi::POINT => Mutation::Update(self.index(slot, s.index)?, row),
            abi::DELETE => Mutation::Delete(row),
            abi::CLEAR => Mutation::Clear,
            abi::DELETE_SCAN if s.kind == abi::ALL => Mutation::Clear,
            abi::DELETE_SCAN => {
                let (index, query) = self.filter(slot, s)?;
                Mutation::DeleteScan(index, query)
            }
            _ => return Err(abi::FAILURE),
        };
        let count = self
            .store
            .edit(slot, mutation, &mut |_| Err(Errno::HOST_CALL_FAILURE))
            .map_err(status)?;
        Ok((count, Vec::new()))
    }
}
