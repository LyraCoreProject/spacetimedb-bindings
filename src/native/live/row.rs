//! Rows without their type, so that one copy of the store's code serves every table.
use super::super::{Row, abi};
use super::{Key, NewHome, decode};
use crate::table::IndexDesc;
use crate::{Errno, Table, bsatn};
use std::any::Any;
use std::rc::Rc;

pub type AnyRow = Rc<dyn Any>;
pub type Next<'a> = dyn FnMut(u16) -> Result<i128, Errno> + 'a;

const WRONG: &str = "one row type for each table";

#[inline]
pub fn typed_ref<R: 'static>(row: &dyn Any) -> &R {
    row.downcast_ref().expect(WRONG)
}

#[inline]
pub fn typed<R: 'static>(row: AnyRow) -> Rc<R> {
    row.downcast().ok().expect(WRONG)
}

/// What the code that serves every table has to know of one.
pub struct Kind {
    pub name: &'static str,
    pub indexes: &'static [IndexDesc<'static>],
    pub unique: &'static [u16],
    pub primary_key: Option<u16>,
    pub event: bool,
    pub scheduled: bool,
    /// Whether `saved` can read a row in its page.
    pub page: bool,
    pub size: usize,
    pub home: Option<NewHome>,
    pub key: fn(&dyn Any, usize) -> Key,
    /// The indexes that give the two rows different keys, one bit each.
    pub changed_keys: fn(&dyn Any, &dyn Any) -> u32,
    /// Whether both rows have the same BSATN bytes.
    pub same: fn(&dyn Any, &dyn Any) -> bool,
    pub write: fn(&dyn Any, &mut Vec<u8>),
    pub read: fn(&[u8]) -> Result<AnyRow, Errno>,
    pub saved: fn(Row<'_>) -> Result<AnyRow, abi::Status>,
    /// Fills the generated columns of a new row.
    pub generate: fn(&mut dyn Any, &mut Next<'_>) -> Result<(), Errno>,
    /// Takes the generated columns from what the engine returned.
    pub integrate: fn(&mut dyn Any, &[u8]),
}

impl Kind {
    pub const fn of<T: Table>() -> &'static Self {
        T::KIND
    }

    pub fn bytes(&self, row: &dyn Any) -> Vec<u8> {
        let mut bytes = Vec::new();
        (self.write)(row, &mut bytes);
        bytes
    }
}

trait HasKind: Table {
    const KIND: &'static Kind = &Kind {
        name: Self::TABLE_NAME,
        indexes: Self::INDEXES,
        unique: Self::UNIQUE_COLUMNS,
        primary_key: Self::PRIMARY_KEY,
        event: Self::IS_EVENT,
        scheduled: Self::SCHEDULE.is_some(),
        page: Self::PAGE,
        size: size_of::<Self::Row>(),
        home: Self::HOME,
        key: |row, index| Self::key(typed_ref(row), index),
        changed_keys: |a, b| Self::changed_keys(typed_ref(a), typed_ref(b)),
        same: |a, b| Self::same_row(typed_ref(a), typed_ref(b)),
        write: |row, bytes| {
            bsatn::to_writer(bytes, typed_ref::<Self::Row>(row)).expect("rows are BSATN encodable")
        },
        read: |bytes| Ok(Rc::new(decode::<Self::Row>(bytes)?)),
        saved: |row| {
            let row = match row {
                Row::Page { bytes, offsets } => Self::page(bytes, offsets).ok_or(abi::FAILURE)?,
                Row::Bsatn(bytes) => decode(bytes).map_err(|_| abi::FAILURE)?,
            };
            Ok(Rc::new(row))
        },
        generate: |row, next| Self::generate(row.downcast_mut().expect(WRONG), next),
        integrate: |row, bytes| {
            Self::integrate_generated_columns(row.downcast_mut().expect(WRONG), bytes)
        },
    };
}

impl<T: Table> HasKind for T {}
