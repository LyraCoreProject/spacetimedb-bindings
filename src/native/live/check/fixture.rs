use spacetimedb::native::live::{Key, LiveTable, generate};
use spacetimedb::table::{ColumnDefault, IndexAlgo, IndexDesc, TableHandleBackend, TableInternal};
use spacetimedb::{
    AutoIncOverflow, Errno, SpacetimeType, Table, TableId, UniqueConstraintViolation,
};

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
