//! Tables whose facts live in a form of their own.
use super::relation::Relation;
use super::row::{Kind, Next, typed_ref};
use super::{Change, LiveTable, Mutation, Shown, Sink, encoded};
use crate::native::handles;
use crate::{Errno, Table};
use std::any::Any;

/// Holds the facts of a live table in a form of its own, and shows them as rows.
///
/// `#[table(…, home = T)]` gives the table one `T` for each Shard. Rules reach it through [`HomeTable`]
/// and never through the rows. SQL, a whole reload and a subscription use the rows. The Host shows no
/// row count of such a table.
pub trait Home: Default + 'static {
    type Row;
    /// Gives every row, in any order.
    fn all(&self, each: &mut dyn FnMut(&Self::Row));
    /// A write as a row, from SQL or a reload. Fails if another row has the place of
    /// `after`, or with `AUTO_INC_OVERFLOW` if the home cannot keep its id.
    fn write(&mut self, before: Option<&Self::Row>, after: Option<&Self::Row>)
    -> Result<(), Errno>;
    /// Each row that this call left as another one, before and after. Asked before [`Self::end`], and only
    /// while something reads the table.
    fn changes(&self, each: &mut dyn FnMut(Option<&Self::Row>, Option<&Self::Row>));
    /// Ends a call that asked for a change, also one that panicked in the middle of it. A commit must not
    /// allocate, because the engine has committed then.
    fn end(&mut self, commit: bool);
}

/// A table with a [`Home`]. The closures must use no table, and a log line inside them never reaches the
/// Host. After a whole reload the home has only the facts that its rows show.
pub trait HomeTable: Table + LiveTable {
    type Home: Home<Row = Self::Row>;

    fn home<R>(&self, read: impl FnOnce(&Self::Home) -> R) -> R {
        handles::home(Self::slot(), |home| read(typed_ref(home)))
    }

    fn home_mut<R>(&self, change: impl FnOnce(&mut Self::Home) -> R) -> R {
        handles::home_mut(Self::slot(), |home| {
            change(home.downcast_mut().expect("one home for each table"))
        })
    }

    /// Fills the generated columns of a new row, from the same sequences as an SQL insert.
    fn numbered(&self, mut row: Self::Row) -> Self::Row {
        handles::generate(Self::slot(), &mut row).expect("the next number of a sequence");
        row
    }
}

trait AnyHome {
    fn all(&self, each: &mut dyn FnMut(&dyn Any));
    fn write(&mut self, before: Option<&dyn Any>, after: Option<&dyn Any>) -> Result<(), Errno>;
    fn changes(&self, each: &mut dyn FnMut(Option<&dyn Any>, Option<&dyn Any>));
    fn end(&mut self, commit: bool);
    fn value(&self) -> &dyn Any;
    fn value_mut(&mut self) -> &mut dyn Any;
}

impl<H: Home<Row: 'static>> AnyHome for H {
    fn all(&self, each: &mut dyn FnMut(&dyn Any)) {
        Home::all(self, &mut |row| each(row));
    }
    fn write(&mut self, before: Option<&dyn Any>, after: Option<&dyn Any>) -> Result<(), Errno> {
        Home::write(self, before.map(typed_ref), after.map(typed_ref))
    }
    fn changes(&self, each: &mut dyn FnMut(Option<&dyn Any>, Option<&dyn Any>)) {
        Home::changes(self, &mut |before, after| {
            each(before.map(|row| row as _), after.map(|row| row as _))
        });
    }
    fn end(&mut self, commit: bool) {
        Home::end(self, commit);
    }
    fn value(&self) -> &dyn Any {
        self
    }
    fn value_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Makes the home of one table.
pub struct NewHome(fn() -> Box<dyn AnyHome>);

impl NewHome {
    pub const fn of<H: Home<Row: 'static>>() -> Self {
        Self(|| Box::<H>::default())
    }
}

/// The home of one table, with the work that needs rows.
pub(super) struct Homed {
    kind: &'static Kind,
    home: Box<dyn AnyHome>,
    pub(super) revision: u64,
    /// The rows after an edit of the Host, for the next edit of the same statement. A change by a rule
    /// and the end of the call drop them.
    kept: Option<Box<Relation>>,
}

impl Homed {
    pub fn new(kind: &'static Kind, home: &NewHome) -> Self {
        assert!(
            !kind.event && !kind.scheduled,
            "the Host needs the changes of {}",
            kind.name
        );
        Self {
            kind,
            home: (home.0)(),
            revision: 0,
            kept: None,
        }
    }

    pub fn value(&self) -> &dyn Any {
        self.home.value()
    }

    pub fn value_mut(&mut self) -> &mut dyn Any {
        self.kept = None;
        self.revision = self.revision.wrapping_add(1);
        self.home.value_mut()
    }

    /// The rows as they are now, for work that is rare.
    pub fn rows(&self) -> Result<Shown<'_>, Errno> {
        match &self.kept {
            Some(rows) => Ok(Shown::Own(rows)),
            None => self.make().map(Shown::Made),
        }
    }

    /// Counts the rows of a home without a copy of them.
    pub fn count(&self) -> u64 {
        let mut count = 0;
        self.home.all(&mut |_| count += 1);
        count
    }

    /// Sends every row in the order of the home. This needs no index, so it makes no copy.
    pub fn export(&self, sink: &mut dyn FnMut(&[u8]) -> Result<(), Errno>) -> Result<(), Errno> {
        let (mut result, mut bytes) = (Ok(()), Vec::new());
        self.home.all(&mut |row| {
            if result.is_ok() {
                bytes.clear();
                (self.kind.write)(row, &mut bytes);
                result = sink(&bytes);
            }
        });
        result
    }

    /// Fails if the home gives two rows with one key.
    fn make(&self) -> Result<Box<Relation>, Errno> {
        let mut rows = Box::new(Relation::new(self.kind));
        let mut result = Ok(());
        self.home.all(&mut |row| {
            if result.is_ok() {
                let copy = (self.kind.read)(&self.kind.bytes(row));
                result = copy.and_then(|copy| rows.insert(copy)).map(drop);
            }
        });
        result?;
        rows.finish(true);
        Ok(rows)
    }

    pub fn edit(&mut self, op: Mutation<'_>, next: &mut Next<'_>) -> Result<u64, Errno> {
        let mut rows = match self.kept.take() {
            Some(rows) => rows,
            None => self.make()?,
        };
        let count = rows.edit(op, next)?;
        self.revision = self.revision.wrapping_add(1);
        rows.edited(&mut |before, after| {
            self.home
                .write(before.map(|row| &**row), after.map(|row| &**row))
        })?;
        rows.finish(true);
        self.kept = Some(rows);
        Ok(count)
    }

    pub fn emit(&self, sink: &mut Sink<'_>) -> Result<(), Errno> {
        encoded(self.kind, sink, |send| {
            self.home.changes(&mut |before, after| {
                before
                    .into_iter()
                    .for_each(|row| send(Change::Removed, row));
                after.into_iter().for_each(|row| send(Change::Added, row));
            });
        })
    }

    pub fn import(&mut self, bytes: &[u8]) -> Result<(), Errno> {
        let row = (self.kind.read)(bytes)?;
        self.home.write(None, Some(&*row))?;
        self.finish(true);
        Ok(())
    }

    pub fn finish(&mut self, commit: bool) {
        self.kept = None;
        if !commit {
            self.revision = self.revision.wrapping_add(1);
        }
        self.home.end(commit);
    }
}
