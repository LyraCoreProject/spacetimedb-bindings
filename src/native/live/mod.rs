mod index;
mod key;
mod order;
mod relation;
mod row;

pub(crate) use index::Entries;
pub use index::Scan;
pub use key::{Key, Query};
pub use relation::Relation;
use row::{AnyRow, HasKind, Next, typed, typed_ref};
use std::any::TypeId;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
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
    fn generate(row: &mut Self::Row, next: &mut dyn FnMut(u16) -> Result<i128, Errno>) -> Result<(), Errno>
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
        let read = self.kind.read;
        match op {
            Mutation::Insert(bytes) => self.write(read(bytes, Some(next))?, None).map(|_| 0),
            Mutation::Update(index, bytes) => {
                self.update(index, read(bytes, Some(next))?).map(|_| 0)
            }
            Mutation::Delete(bytes) => Ok(u64::from(self.delete(&*read(bytes, None)?))),
            Mutation::DeleteScan(index, query) => self.delete_scan(index, query),
            Mutation::Clear => Ok(self.clear()),
        }
    }

    fn emit(&self, sink: &mut Sink<'_>) -> Result<(), Errno> {
        let mut buf = Vec::with_capacity(1_000);
        let mut result = Ok(());
        self.changes(&mut |kind, row| {
            if result.is_ok() {
                buf.clear();
                (self.kind.write)(&**row, &mut buf);
                result = sink(kind, &buf);
            }
        });
        result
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
            None if self.touched => self.iter(),
            None => return self.values().try_for_each(visit),
        };
        scan.try_for_each(|row| visit(&row))
    }

    fn import(&mut self, bytes: &[u8]) -> Result<(), Errno> {
        if self.kind.event || self.touched {
            return Err(Errno::HOST_CALL_FAILURE);
        }
        let count = self.count();
        self.write((self.kind.read)(bytes, None)?, None)?;
        if self.count() == count {
            return Err(Errno::UNIQUE_ALREADY_EXISTS);
        }
        self.finish(true);
        Ok(())
    }
}

/// A [`Relation`] with the type of its rows, which [`Store`] checked. Nothing else reads typed rows.
pub struct Typed<S, T> {
    relation: S,
    table: PhantomData<T>,
}

impl<S: Deref<Target = Relation>, T: Table> Typed<S, T> {
    fn new(relation: S) -> Self {
        assert!((relation.kind.table)() == TypeId::of::<T>(), "wrong table handle");
        let table = PhantomData;
        Self { relation, table }
    }

    #[inline]
    pub fn find(&self, index: usize, key: &Key) -> Result<Option<Rc<T::Row>>, Errno> {
        Ok(self.relation.find(index, key)?.map(|row| typed(row.clone())))
    }

    pub fn scan(&self, index: usize, query: Query) -> Result<Scan<T::Row>, Errno> {
        self.relation.scan(index, query).map(Scan::new)
    }

    pub fn iter(&self) -> Scan<T::Row> {
        Scan::new(self.relation.iter())
    }
}

impl<S: Deref<Target = Relation>, T> Deref for Typed<S, T> {
    type Target = Relation;

    fn deref(&self) -> &Relation {
        &self.relation
    }
}

impl<S: DerefMut<Target = Relation>, T: Table> Typed<S, T> {
    pub fn insert(&mut self, mut row: T::Row, next: &mut Next<'_>) -> Result<Rc<T::Row>, Errno> {
        T::generate(&mut row, next)?;
        self.relation.write(Rc::new(row), None).map(typed)
    }

    pub fn update(
        &mut self,
        index: usize,
        mut row: T::Row,
        next: &mut Next<'_>,
    ) -> Result<Rc<T::Row>, Errno> {
        T::generate(&mut row, next)?;
        self.relation.update(index, Rc::new(row)).map(typed)
    }

    pub fn upsert(
        &mut self,
        index: usize,
        mut row: T::Row,
        next: &mut Next<'_>,
    ) -> Result<Rc<T::Row>, Errno> {
        T::generate(&mut row, next)?;
        self.relation.upsert(index, Rc::new(row)).map(typed)
    }

    pub fn delete(&mut self, row: &T::Row) -> bool {
        self.relation.delete(row)
    }

    pub fn delete_unique(&mut self, index: usize, key: &Key) -> Result<bool, Errno> {
        self.relation.delete_unique(index, key)
    }

    pub fn delete_scan(&mut self, index: usize, query: Query) -> Result<u64, Errno> {
        self.relation.delete_scan(index, query)
    }

    /// Deletes what a scan found, before any other write.
    pub fn delete_found(&mut self, rows: &Scan<T::Row>) -> u64 {
        self.relation.delete_found(&rows.entries)
    }
}

/// One writer owns this store. The first write begins a call, finish or undo ends it.
#[derive(Default)]
pub struct Store {
    tables: Vec<Option<Relation>>,
    touched: Vec<usize>,
    /// Tables that a read found empty, saved ones too. A write, a commit and an undo end that.
    pub empty: Vec<bool>,
}

impl Store {
    pub fn mount<T: Table>(&mut self, id: usize) {
        if id >= self.tables.len() {
            self.tables.resize_with(id + 1, || None);
            self.empty.resize(id + 1, false);
        }
        assert!(self.tables[id].is_none(), "duplicate live table number");
        self.tables[id] = Some(Relation::new(T::KIND));
    }

    fn get(&self, id: usize) -> Result<&Relation, Errno> {
        let table = self.tables.get(id).and_then(Option::as_ref);
        table.ok_or(Errno::NO_SUCH_TABLE)
    }

    #[inline]
    pub fn table<T: Table>(&self, id: usize) -> Typed<&Relation, T> {
        Typed::new(self.get(id).expect("unbound table handle"))
    }

    #[inline]
    pub fn table_mut<T: Table>(&mut self, id: usize) -> Typed<&mut Relation, T> {
        self.empty[id] = false;
        let table = self.tables[id].as_mut().expect("unbound table handle");
        if !table.touched {
            self.touched.push(id);
            table.touched = true;
        }
        Typed::new(table)
    }

    /// The sum of the revisions of all tables.
    pub fn revision(&self) -> u64 {
        self.tables.iter().flatten().map(|table| table.revision()).sum()
    }

    pub fn watch<T: Table>(&mut self, id: usize, changed: fn(Option<&T::Row>)) {
        let table = self.tables[id].as_mut().expect("unbound table handle");
        table.watch(Box::new(move |row| changed(Some(typed_ref(row)))));
    }

    pub fn count(&self, id: usize) -> Result<u64, Errno> {
        Ok(self.get(id)?.count())
    }

    pub fn distinct(&self, id: usize, index: usize) -> Result<u64, Errno> {
        self.get(id)?.distinct(index)
    }

    pub fn clear(&mut self, id: usize) -> Result<u64, Errno> {
        self.edit(id, Mutation::Clear, &mut |_| unreachable!())
    }

    pub fn edit(
        &mut self,
        id: usize,
        op: Mutation<'_>,
        next: &mut Next<'_>,
    ) -> Result<u64, Errno> {
        let table = self
            .tables
            .get_mut(id)
            .and_then(Option::as_mut)
            .ok_or(Errno::NO_SUCH_TABLE)?;
        self.empty[id] = false;
        if !self.touched.contains(&id) {
            self.touched.push(id);
        }
        table.edit(op, next)
    }

    pub fn touched(&self) -> &[usize] {
        &self.touched
    }

    pub fn changes(&self, id: usize, sink: &mut Sink<'_>) -> Result<(), Errno> {
        self.get(id)?.emit(sink)
    }

    pub fn export(
        &self,
        id: usize,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), Errno>,
    ) -> Result<(), Errno> {
        self.get(id)?.send(None, sink)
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
        table.import(bytes)
    }

    fn end(&mut self, commit: bool) {
        for id in self.touched.drain(..) {
            self.empty[id] = false;
            self.tables[id].as_mut().unwrap().finish(commit);
        }
    }

    pub fn finish(&mut self) {
        self.end(true)
    }

    pub fn undo(&mut self) {
        self.end(false)
    }
}
