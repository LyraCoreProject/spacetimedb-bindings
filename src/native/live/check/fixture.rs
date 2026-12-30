use spacetimedb::native::live::{
    self, AnyRow, Entries, Key, LiveTable, Next, Query, Relation, generate,
};
use spacetimedb::table::{ColumnDefault, IndexAlgo, IndexDesc, TableHandleBackend, TableInternal};
use spacetimedb::{
    AutoIncOverflow, Errno, SpacetimeType, Table, TableId, UniqueConstraintViolation,
};
use std::ops::{Deref, DerefMut};
use std::rc::Rc;

#[derive(SpacetimeType, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Row {
    pub guid: u64,
    pub alias: u32,
    pub area: u8,
    pub cell: i32,
    pub payload: u64,
}

pub struct Handle<const EVENT: bool>;

const fn index(name: &'static str, columns: &'static [u16]) -> IndexDesc<'static> {
    IndexDesc {
        source_name: name,
        accessor_name: name,
        algo: IndexAlgo::BTree { columns },
    }
}

impl<const EVENT: bool> TableInternal for Handle<EVENT> {
    const TABLE_NAME: &'static str = if EVENT {
        "volatile_events"
    } else {
        "volatile_rows"
    };
    const IS_EVENT: bool = EVENT;
    const UNIQUE_COLUMNS: &'static [u16] = &[0, 1];
    const INDEXES: &'static [IndexDesc<'static>] = &[
        index("guid", &[0]),
        index("alias", &[1]),
        index("position", &[2, 3]),
        index("area", &[2]),
    ];
    const PRIMARY_KEY: Option<u16> = Some(0);
    const SEQUENCES: &'static [u16] = &[0];

    fn table_id() -> TableId {
        unreachable!()
    }
    fn __backend(&self) -> &TableHandleBackend {
        unreachable!()
    }
    fn get_default_col_values() -> Vec<ColumnDefault> {
        Vec::new()
    }
}

impl<const EVENT: bool> spacetimedb::rt::ExplicitNames for Handle<EVENT> {}
macro_rules! handle {
    ($event:literal) => {
        impl Table for Handle<$event> {
            type Row = Row;
            type UniqueConstraintViolation = UniqueConstraintViolation;
            type AutoIncOverflow = AutoIncOverflow;

            fn integrate_generated_columns(_: &mut Row, _: &[u8]) {
                unreachable!()
            }
        }

        impl LiveTable for Handle<$event> {
            fn key(row: &Row, index: usize) -> Key {
                match index {
                    0 => Key::from(&row.guid),
                    1 => Key::from(&row.alias),
                    2 => Key::tuple([Key::from(&row.area), Key::from(&row.cell)]),
                    3 => Key::from(&row.area),
                    _ => unreachable!(),
                }
            }

            fn copy_row(row: &Row) -> Row {
                row.clone()
            }

            fn generate(
                row: &mut Row,
                next: &mut dyn FnMut(u16) -> Result<i128, Errno>,
            ) -> Result<(), Errno> {
                generate(&mut row.guid, 0, next)
            }
        }
    };
}

handle!(false);
handle!(true);

pub type Rows = Handle<false>;

pub fn explicit(_: u16) -> Result<i128, Errno> {
    panic!("unexpected sequence request")
}

/// A table of the store with the type of its rows.
pub struct Typed<S>(pub S);

type TypedRows = std::iter::Map<Entries, fn(AnyRow) -> Rc<Row>>;

impl<S: Deref<Target = Relation>> Typed<S> {
    pub fn find(&self, index: usize, key: &Key) -> Result<Option<Rc<Row>>, Errno> {
        Ok(self.0.find(index, key)?.cloned().map(live::typed))
    }

    pub fn scan(&self, index: usize, query: Query) -> Result<TypedRows, Errno> {
        Ok(self.0.scan(index, query)?.map(live::typed))
    }

    pub fn iter(&self) -> TypedRows {
        self.0.iter().map(live::typed)
    }
}

impl<S: DerefMut<Target = Relation>> Typed<S> {
    fn new_row(mut row: Row, next: &mut Next<'_>) -> Result<AnyRow, Errno> {
        Rows::generate(&mut row, next)?;
        Ok(Rc::new(row))
    }

    pub fn insert(&mut self, row: Row, next: &mut Next<'_>) -> Result<Rc<Row>, Errno> {
        let row = Self::new_row(row, next)?;
        self.0.write(row, None).map(live::typed)
    }

    pub fn update(
        &mut self,
        index: usize,
        row: Row,
        next: &mut Next<'_>,
    ) -> Result<Rc<Row>, Errno> {
        let row = Self::new_row(row, next)?;
        self.0.update(index, row).map(live::typed)
    }

    pub fn upsert(
        &mut self,
        index: usize,
        row: Row,
        next: &mut Next<'_>,
    ) -> Result<Rc<Row>, Errno> {
        self.0.delete_unique(index, &Rows::key(&row, index))?;
        self.insert(row, next)
    }
}
