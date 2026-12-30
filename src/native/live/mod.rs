mod home;
mod index;
mod key;
mod relation;
mod row;

use home::Homed;
pub use home::{Home, HomeTable, NewHome};
pub use key::{Key, Query};
pub(super) use relation::tell;
pub use relation::{Relation, Rows, Watcher};
pub use row::{AnyRow, Kind, Next, typed, typed_ref};
use std::any::{Any, TypeId};
use std::rc::Rc;

use crate::table::SequenceTrigger;
use crate::{DeserializeOwned, Errno, Serialize, Table, bsatn};

/// Generated on the table handle. Index positions follow TableInternal::INDEXES.
pub trait LiveTable: Sized + 'static {
    fn slot() -> usize
    where
        Self: Table,
    {
        super::slot(Self::TABLE_NAME)
    }

    const HOME: Option<NewHome> = None;
    const PAGE: bool = false;
    fn page(_bytes: &[u8], _offsets: &[u16]) -> Option<Self::Row>
    where
        Self: Table,
    {
        None
    }

    fn key(row: &Self::Row, index: usize) -> Key
    where
        Self: Table;
    /// The indexes that can give the two rows different keys, one bit each. A bit also stands for the two
    /// zeros of a float, which are one key.
    fn changed_keys(a: &Self::Row, b: &Self::Row) -> u32
    where
        Self: Table,
    {
        let changed = |&i: &usize| Self::key(a, i) != Self::key(b, i);
        (0..Self::INDEXES.len())
            .filter(changed)
            .map(|i| 1 << i)
            .sum()
    }
    fn copy_row(row: &Self::Row) -> Self::Row
    where
        Self: Table;
    /// Whether both rows have the same BSATN bytes.
    fn same_row(a: &Self::Row, b: &Self::Row) -> bool
    where
        Self: Table,
    {
        bsatn::to_vec(a).unwrap() == bsatn::to_vec(b).unwrap()
    }
    fn generate(
        row: &mut Self::Row,
        next: &mut dyn FnMut(u16) -> Result<i128, Errno>,
    ) -> Result<(), Errno>
    where
        Self: Table;
}

pub fn generate<T: SequenceTrigger + 'static>(
    value: &mut T,
    column: u16,
    next: &mut dyn FnMut(u16) -> Result<i128, Errno>,
) -> Result<(), Errno> {
    if value.is_sequence_trigger() {
        let n = next(column)?;
        let bytes = if TypeId::of::<T>() == TypeId::of::<crate::sats::u256>() {
            crate::sats::u256::from(n as u128).to_le_bytes()
        } else {
            crate::sats::i256::from(n).to_le_bytes()
        };
        *value = T::decode(&mut &bytes[..]).map_err(|_| Errno::AUTO_INC_OVERFLOW)?;
    }
    Ok(())
}

pub struct Field<'a, T>(pub &'a T);

pub trait CopyField<T> {
    fn copy_field(self) -> T;
}

impl<T: Clone> CopyField<T> for &&Field<'_, T> {
    fn copy_field(self) -> T {
        self.0.clone()
    }
}

// A Package may store a field that does not implement Clone.
impl<T: Serialize + DeserializeOwned> CopyField<T> for &Field<'_, T> {
    fn copy_field(self) -> T {
        bsatn::from_slice(&bsatn::to_vec(self.0).unwrap()).unwrap()
    }
}

pub trait SameField<T> {
    fn same_field(self, other: &T) -> bool;
}

/// Types that compare without encoding. Floats compare their bits, as their bytes do.
pub trait Bits {
    fn same_bits(&self, other: &Self) -> bool;
}

macro_rules! bits {
    ($($ty:ty),*; $($float:ty),*) => {
        $(impl Bits for $ty {
            fn same_bits(&self, other: &Self) -> bool {
                self == other
            }
        })*
        $(impl Bits for $float {
            fn same_bits(&self, other: &Self) -> bool {
                self.to_bits() == other.to_bits()
            }
        })*
    };
}
bits!(bool, u8, u16, u32, u64, u128, i8, i16, i32, i64, i128, String, Vec<u8>; f32, f64);

impl<T: Bits> SameField<T> for &&Field<'_, T> {
    fn same_field(self, other: &T) -> bool {
        self.0.same_bits(other)
    }
}

impl<T: Serialize> SameField<T> for &Field<'_, T> {
    fn same_field(self, other: &T) -> bool {
        bsatn::to_vec(self.0).unwrap() == bsatn::to_vec(other).unwrap()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Change {
    Removed,
    Added,
    Event,
}

/// Type-erased writes, for callers that only have a table number and BSATN.
pub enum Mutation<'a> {
    Insert(&'a [u8]),
    Update(usize, &'a [u8]),
    Delete(&'a [u8]),
    DeleteScan(usize, Query),
    Clear,
}

const NO_ROWS: &str = "a table with a home is used through its home";

type Sink<'a> = dyn FnMut(Change, &[u8]) -> Result<(), Errno> + 'a;

pub fn decode<R: DeserializeOwned>(mut bytes: &[u8]) -> Result<R, Errno> {
    let row = bsatn::from_reader(&mut bytes).map_err(|_| Errno::BSATN_DECODE_ERROR)?;
    if !bytes.is_empty() {
        return Err(Errno::BSATN_DECODE_ERROR);
    }
    Ok(row)
}

/// The work of callers that only have BSATN.
impl Relation {
    fn edit(&mut self, op: Mutation<'_>, next: &mut Next<'_>) -> Result<u64, Errno> {
        self.touched = true;
        let kind = self.kind;
        let mut read = |bytes| {
            let mut row = (kind.read)(bytes)?;
            let own = Rc::get_mut(&mut row).expect("a new row");
            (kind.generate)(own, next).map(|()| row)
        };
        match op {
            Mutation::Insert(bytes) => self.insert(read(bytes)?).map(|_| 0),
            Mutation::Update(index, bytes) => self.update(index, read(bytes)?).map(|_| 0),
            Mutation::Delete(bytes) => Ok(u64::from(self.delete(&*(kind.read)(bytes)?))),
            Mutation::DeleteScan(index, query) => self.delete_scan(index, query),
            Mutation::Clear => Ok(self.clear()),
        }
    }

    fn emit(&self, sink: &mut Sink<'_>) -> Result<(), Errno> {
        encoded(self.kind, sink, |send| {
            self.changes(&mut |change, row| send(change, &**row))
        })
    }

    fn send(
        &self,
        filter: Option<(usize, Query)>,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), Errno>,
    ) -> Result<(), Errno> {
        let mut buf = Vec::new();
        let mut visit = |row: &AnyRow| {
            buf.clear();
            (self.kind.write)(&**row, &mut buf);
            sink(&buf)
        };
        let mut scan = match filter {
            Some((index, query)) => self.scan(index, query)?,
            None => return self.values().try_for_each(visit),
        };
        scan.try_for_each(|row| visit(&row))
    }

    fn import(&mut self, bytes: &[u8]) -> Result<(), Errno> {
        if self.kind.event || self.touched {
            return Err(Errno::HOST_CALL_FAILURE);
        }
        let count = self.count();
        self.insert((self.kind.read)(bytes)?)?;
        if self.count() == count {
            return Err(Errno::UNIQUE_ALREADY_EXISTS);
        }
        self.finish(true);
        Ok(())
    }
}

/// Gives the sink the bytes of each row, until it fails.
fn encoded(
    kind: &Kind,
    sink: &mut Sink<'_>,
    changes: impl FnOnce(&mut dyn FnMut(Change, &dyn Any)),
) -> Result<(), Errno> {
    let mut buf = Vec::with_capacity(1_000);
    let mut result = Ok(());
    changes(&mut |change, row| {
        if result.is_ok() {
            buf.clear();
            (kind.write)(row, &mut buf);
            result = sink(change, &buf);
        }
    });
    result
}

enum Stored {
    Rows(Relation),
    Home(Homed),
}

/// The rows of a table: those that the store has, or new ones from its home.
enum Shown<'a> {
    Own(&'a Relation),
    Made(Box<Relation>),
}

impl std::ops::Deref for Shown<'_> {
    type Target = Relation;

    fn deref(&self) -> &Relation {
        match self {
            Self::Own(rows) => rows,
            Self::Made(rows) => rows,
        }
    }
}

/// One writer owns this store. The first write begins a call, finish or undo ends it.
#[derive(Default)]
pub struct Store {
    tables: Vec<Option<Stored>>,
    touched: Vec<usize>,
    /// Tables that a read found empty, saved ones too. A write, a commit and an undo end that.
    pub empty: Vec<bool>,
}

impl Store {
    pub fn mount(&mut self, id: usize, kind: &'static Kind) {
        if id >= self.tables.len() {
            self.tables.resize_with(id + 1, || None);
            self.empty.resize(id + 1, false);
        }
        assert!(self.tables[id].is_none(), "duplicate live table number");
        self.tables[id] = Some(match &kind.home {
            Some(home) => Stored::Home(Homed::new(kind, home)),
            None => Stored::Rows(Relation::new(kind)),
        });
    }

    fn get(&self, id: usize) -> Result<Shown<'_>, Errno> {
        match self.tables.get(id).and_then(Option::as_ref) {
            Some(Stored::Rows(rows)) => Ok(Shown::Own(rows)),
            Some(Stored::Home(home)) => home.rows(),
            None => Err(Errno::NO_SUCH_TABLE),
        }
    }

    #[inline]
    pub fn table(&self, id: usize) -> &Relation {
        self.rows(id).expect(NO_ROWS)
    }

    /// Nothing for a table with a home.
    #[inline]
    pub fn rows(&self, id: usize) -> Option<&Relation> {
        match &self.tables[id] {
            Some(Stored::Rows(rows)) => Some(rows),
            _ => None,
        }
    }

    pub fn home(&self, id: usize) -> &dyn Any {
        match &self.tables[id] {
            Some(Stored::Home(home)) => home.value(),
            _ => panic!("table {id} has no home"),
        }
    }

    pub fn home_mut(&mut self, id: usize) -> &mut dyn Any {
        self.touch(id);
        match &mut self.tables[id] {
            Some(Stored::Home(home)) => home.value_mut(),
            _ => panic!("table {id} has no home"),
        }
    }

    fn touch(&mut self, id: usize) {
        self.empty[id] = false;
        if !self.touched.contains(&id) {
            self.touched.push(id);
        }
    }

    /// For a write.
    #[inline]
    pub fn table_mut(&mut self, id: usize) -> &mut Relation {
        self.empty[id] = false;
        let Some(Stored::Rows(table)) = &mut self.tables[id] else {
            panic!("{NO_ROWS}");
        };
        if !table.touched {
            self.touched.push(id);
            table.touched = true;
        }
        table
    }

    /// The sum of the revisions of all tables.
    pub fn revision(&self) -> u64 {
        (0..self.tables.len()).map(|id| self.revision_of(id)).sum()
    }

    pub fn revision_of(&self, id: usize) -> u64 {
        match &self.tables[id] {
            Some(Stored::Rows(rows)) => rows.revision(),
            Some(Stored::Home(home)) => home.revision,
            None => 0,
        }
    }

    pub fn watch(&mut self, id: usize, changed: Watcher) {
        let Some(Stored::Rows(rows)) = &mut self.tables[id] else {
            panic!("a table with a home cannot tell a watcher which rows change");
        };
        rows.watch(changed);
    }

    pub(crate) fn unwatch(&mut self) {
        for table in self.tables.iter_mut().flatten() {
            if let Stored::Rows(rows) = table {
                rows.unwatch();
            }
        }
    }

    pub fn count(&self, id: usize) -> Result<u64, Errno> {
        match self.tables.get(id) {
            Some(Some(Stored::Home(home))) => Ok(home.count()),
            _ => Ok(self.get(id)?.count()),
        }
    }

    pub fn distinct(&self, id: usize, index: usize) -> Result<u64, Errno> {
        self.get(id)?.distinct(index)
    }

    pub fn clear(&mut self, id: usize) -> Result<u64, Errno> {
        self.edit(id, Mutation::Clear, &mut |_| unreachable!())
    }

    pub fn edit(&mut self, id: usize, op: Mutation<'_>, next: &mut Next<'_>) -> Result<u64, Errno> {
        if self.tables.get(id).is_none_or(Option::is_none) {
            return Err(Errno::NO_SUCH_TABLE);
        }
        self.touch(id);
        match self.tables[id].as_mut().unwrap() {
            Stored::Rows(rows) => rows.edit(op, next),
            Stored::Home(home) => home.edit(op, next),
        }
    }

    pub fn touched(&self) -> &[usize] {
        &self.touched
    }

    pub fn changes(&self, id: usize, sink: &mut Sink<'_>) -> Result<(), Errno> {
        match self.tables.get(id).and_then(Option::as_ref) {
            Some(Stored::Rows(rows)) => rows.emit(sink),
            Some(Stored::Home(home)) => home.emit(sink),
            None => Err(Errno::NO_SUCH_TABLE),
        }
    }

    pub fn export(
        &self,
        id: usize,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), Errno>,
    ) -> Result<(), Errno> {
        match self.tables.get(id) {
            Some(Some(Stored::Home(home))) => home.export(sink),
            _ => self.get(id)?.send(None, sink),
        }
    }

    pub fn scan(
        &self,
        id: usize,
        index: usize,
        query: Query,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), Errno>,
    ) -> Result<(), Errno> {
        self.get(id)?.send(Some((index, query)), sink)
    }

    /// Load into a fresh generation, skipping sequences and subscription output.
    pub fn import(&mut self, id: usize, bytes: &[u8]) -> Result<(), Errno> {
        if !self.touched.is_empty() {
            return Err(Errno::HOST_CALL_FAILURE);
        }
        let table = self
            .tables
            .get_mut(id)
            .and_then(Option::as_mut)
            .ok_or(Errno::NO_SUCH_TABLE)?;
        self.empty[id] = false;
        match table {
            Stored::Rows(rows) => rows.import(bytes),
            Stored::Home(home) => home.import(bytes),
        }
    }

    fn end(&mut self, commit: bool) {
        for id in self.touched.drain(..) {
            self.empty[id] = false;
            match self.tables[id].as_mut().unwrap() {
                Stored::Rows(rows) => rows.finish(commit),
                Stored::Home(home) => home.finish(commit),
            }
        }
    }

    pub fn finish(&mut self) {
        self.end(true)
    }

    pub fn undo(&mut self) {
        self.end(false)
    }
}
