//! Rows without their type, so that one copy of the store's code serves every table.
use super::{Key, decode};
use crate::table::IndexDesc;
use crate::{Errno, Table, bsatn};
use std::any::{Any, TypeId};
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

/// What the store has to know of a table.
pub struct Kind {
    pub table: fn() -> TypeId,
    pub indexes: &'static [IndexDesc<'static>],
    pub unique: &'static [u16],
    pub primary_key: Option<u16>,
    pub event: bool,
    pub key: fn(&dyn Any, usize) -> Key,
    /// Whether both rows have the same BSATN bytes.
    pub same: fn(&dyn Any, &dyn Any) -> bool,
    pub write: fn(&dyn Any, &mut Vec<u8>),
    /// Decodes a row. `Next` fills its generated columns.
    pub read: fn(&[u8], Option<&mut Next<'_>>) -> Result<AnyRow, Errno>,
}

impl Kind {
    pub fn bytes(&self, row: &dyn Any) -> Vec<u8> {
        let mut bytes = Vec::new();
        (self.write)(row, &mut bytes);
        bytes
    }
}

pub trait HasKind: Table {
    const KIND: &'static Kind = &Kind {
        table: TypeId::of::<Self>,
        indexes: Self::INDEXES,
        unique: Self::UNIQUE_COLUMNS,
        primary_key: Self::PRIMARY_KEY,
        event: Self::IS_EVENT,
        key: |row, index| Self::key(typed_ref(row), index),
        same: |a, b| Self::same_row(typed_ref(a), typed_ref(b)),
        write: |row, bytes| {
            bsatn::to_writer(bytes, typed_ref::<Self::Row>(row)).expect("rows are BSATN encodable")
        },
        read: |bytes, next| {
            let mut row: Self::Row = decode(bytes)?;
            if let Some(next) = next {
                Self::generate(&mut row, next)?;
            }
            Ok(Rc::new(row))
        },
    };
}

impl<T: Table> HasKind for T {}
