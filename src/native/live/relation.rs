use super::index::{Index, Slot, Slots};
use super::row::{AnyRow, Kind};
use super::{Change, Key, Query};
use crate::Errno;
use crate::table::IndexAlgo;
use smallvec::SmallVec;
use std::any::Any;
use std::rc::Rc;

const CLEAN: u32 = u32::MAX;

struct Row {
    value: Option<AnyRow>,
    /// The first edit of this call, or [`CLEAN`].
    edit: u32,
}

struct Edit {
    slot: Slot,
    before: Option<AnyRow>,
}

/// What a scan found, as it was then. Later writes do not change it.
pub type Rows = smallvec::IntoIter<[AnyRow; 4]>;

/// Gets the row before and after a write. See [`crate::Table::on_write`].
pub type Watcher = Box<dyn Fn(Option<&dyn Any>, Option<&dyn Any>)>;

/// The rows of one table. An update keeps the place of its row in every scan, unless an indexed field
/// changes. A delete or an insert can also move other rows. An event table has the order of the engine,
/// in which an update moves the row.
pub struct Relation {
    pub(super) kind: &'static Kind,
    pub(super) touched: bool,
    indexes: Vec<Index>,
    /// One bit each.
    every_index: u32,
    identity: Option<usize>,
    rows: Vec<Row>,
    free: Vec<Slot>,
    /// The writes of this call. An undo runs them backwards, so that every order comes back.
    edits: Vec<Edit>,
    /// The places of the index entries that those writes took away.
    places: Vec<u32>,
    count: u64,
    revision: u64,
    watch: Vec<Watcher>,
}

/// A call that ends inside a watcher drops them all, because those after it missed the write.
#[inline]
pub(in crate::native) fn tell(
    watch: &[Watcher],
    before: Option<&dyn Any>,
    after: Option<&dyn Any>,
) {
    struct Ended;
    impl Drop for Ended {
        #[cold]
        fn drop(&mut self) {
            crate::native::drop_watchers();
        }
    }
    let ended = Ended;
    for changed in watch {
        changed(before, after);
    }
    std::mem::forget(ended);
}

impl Relation {
    pub(super) fn new(kind: &'static Kind) -> Self {
        let indexes: Vec<_> = kind
            .indexes
            .iter()
            .map(|&desc| Index::new(desc, kind.unique))
            .collect();
        let identity = kind
            .primary_key
            .and_then(|pk| {
                kind.indexes.iter().position(|d| match d.algo {
                    IndexAlgo::Direct { column } => column == pk,
                    IndexAlgo::Hash { columns } | IndexAlgo::BTree { columns } => columns == [pk],
                })
            })
            .or_else(|| indexes.iter().position(|i| i.unique));
        Self {
            kind,
            touched: false,
            every_index: ((1u64 << indexes.len()) - 1) as u32,
            indexes,
            identity,
            rows: Vec::new(),
            free: Vec::new(),
            edits: Vec::new(),
            places: Vec::new(),
            count: 0,
            revision: 0,
            watch: Vec::new(),
        }
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn distinct(&self, index: usize) -> Result<u64, Errno> {
        Ok(self.index(index)?.distinct() as u64)
    }

    /// A compact projection is stale after any write or undo.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn watch(&mut self, changed: Watcher) {
        self.watch.push(changed);
    }

    pub(super) fn unwatch(&mut self) {
        self.watch.clear();
    }

    fn index(&self, index: usize) -> Result<&Index, Errno> {
        self.indexes.get(index).ok_or(Errno::NO_SUCH_INDEX)
    }

    fn unique(&self, index: usize) -> Result<&Index, Errno> {
        let idx = self.index(index)?;
        if idx.unique {
            Ok(idx)
        } else {
            Err(Errno::INDEX_NOT_UNIQUE)
        }
    }

    #[inline]
    fn row(&self, slot: Slot) -> &AnyRow {
        let row = self.rows[slot as usize].value.as_ref();
        row.expect("an index entry has a row")
    }

    #[inline]
    pub fn find(&self, index: usize, key: &Key) -> Result<Option<&AnyRow>, Errno> {
        Ok(self.unique(index)?.find(key).map(|slot| self.row(slot)))
    }

    /// [`Self::find`] with [`Key::number`] in a unique index.
    #[inline]
    pub fn find_number(&self, index: usize, number: u64) -> Option<&AnyRow> {
        let slot = self.indexes[index].find_number(number)?;
        Some(self.row(slot))
    }

    pub fn scan(&self, index: usize, query: Query) -> Result<Rows, Errno> {
        let slots = self.slots(index, query)?;
        let rows = slots.into_iter().map(|slot| self.row(slot).clone());
        Ok(rows.collect::<SmallVec<_>>().into_iter())
    }

    pub(crate) fn slots(&self, index: usize, query: Query) -> Result<Slots, Errno> {
        self.index(index)?.scan(query)
    }

    pub fn iter(&self) -> Rows {
        self.values().cloned().collect::<SmallVec<_>>().into_iter()
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &AnyRow> {
        self.rows.iter().filter_map(|row| row.value.as_ref())
    }

    fn exact(&self, row: &dyn Any) -> Option<Slot> {
        if let Some(i) = self.identity {
            let slot = self.indexes[i].find(&(self.kind.key)(row, i))?;
            return (self.kind.same)(&**self.row(slot), row).then_some(slot);
        }
        let target = self.kind.bytes(row);
        let same =
            |row: &Row| (row.value.as_ref()).is_some_and(|v| self.kind.bytes(&**v) == target);
        self.rows.iter().position(same).map(|slot| slot as Slot)
    }

    fn record(&mut self, slot: Slot) {
        let row = &mut self.rows[slot as usize];
        let before = row.value.clone();
        if row.edit == CLEAN {
            row.edit = self.edits.len() as u32;
        }
        self.edits.push(Edit { slot, before });
    }

    /// Changes the row of a recorded slot, and only the indexes in `changed`. A watcher can end the call,
    /// so they hear of it last.
    fn put(&mut self, slot: Slot, row: Option<AnyRow>, changed: u32) {
        let place = &mut self.rows[slot as usize].value;
        let before = std::mem::replace(place, row.clone());
        for (i, index) in chosen(&mut self.indexes, changed) {
            if let Some(before) = &before {
                let place = index.unlink(&(self.kind.key)(&**before, i), slot);
                self.places.push(place);
            }
            if let Some(row) = &row {
                index.link((self.kind.key)(&**row, i), slot);
            }
        }
        if row.is_none() {
            self.free.push(slot);
        }
        self.count = self.count + u64::from(row.is_some()) - u64::from(before.is_some());
        self.revision = self.revision.wrapping_add(1);
        tell(&self.watch, before.as_deref(), row.as_deref());
    }

    /// Undoes the last edit.
    fn put_back(&mut self, Edit { slot, before }: Edit) {
        let place = &mut self.rows[slot as usize];
        place.edit = CLEAN;
        let row = std::mem::replace(&mut place.value, before.clone());
        let changed = match (&row, &before) {
            (Some(row), Some(before)) => (self.kind.changed_keys)(&**row, &**before),
            _ => self.every_index,
        };
        for (i, index) in chosen(&mut self.indexes, changed).rev() {
            if let Some(row) = &row {
                index.unlink(&(self.kind.key)(&**row, i), slot);
            }
            if let Some(before) = &before {
                let place = self.places.pop().expect("a place for each entry");
                index.link_back((self.kind.key)(&**before, i), slot, place);
            }
        }
        match (&row, &before) {
            (Some(_), None) => self.free.push(slot),
            (None, Some(_)) => drop(self.free.pop()),
            _ => {}
        }
        self.count = self.count + u64::from(before.is_some()) - u64::from(row.is_some());
        tell(&self.watch, row.as_deref(), before.as_deref());
    }

    fn remove(&mut self, slot: Slot) {
        self.record(slot);
        self.put(slot, None, self.every_index);
    }

    pub fn delete(&mut self, row: &dyn Any) -> bool {
        let slot = self.exact(row);
        slot.into_iter().for_each(|slot| self.remove(slot));
        slot.is_some()
    }

    pub fn delete_unique(&mut self, index: usize, key: &Key) -> Result<bool, Errno> {
        let slot = self.unique(index)?.find(key);
        slot.into_iter().for_each(|slot| self.remove(slot));
        Ok(slot.is_some())
    }

    pub fn delete_scan(&mut self, index: usize, query: Query) -> Result<u64, Errno> {
        let slots = self.slots(index, query)?;
        Ok(self.delete_slots(&slots))
    }

    /// Deletes what [`Self::slots`] found, before any other write.
    pub(crate) fn delete_slots(&mut self, slots: &[Slot]) -> u64 {
        slots.iter().for_each(|&slot| self.remove(slot));
        slots.len() as u64
    }

    /// Gives the count of the engine, with the committed rows that this call took away before.
    pub fn clear(&mut self) -> u64 {
        let count = self.count + self.changed().2;
        for slot in 0..self.rows.len() {
            if self.rows[slot].value.is_some() {
                self.remove(slot as Slot);
            }
        }
        count
    }

    pub fn update(&mut self, index: usize, row: AnyRow) -> Result<AnyRow, Errno> {
        let kind = self.kind;
        let slot = self.unique(index)?.find(&(kind.key)(&*row, index));
        let slot = slot.ok_or_else(|| self.nothing_to_update(&*row))?;
        let changed = (kind.changed_keys)(&**self.row(slot), &*row);
        let taken = |(i, index): (usize, &mut Index)| {
            index.unique && index.find(&(kind.key)(&*row, i)).is_some_and(|other| other != slot)
        };
        if chosen(&mut self.indexes, changed).any(taken) {
            if kind.event {
                self.link_again(slot);
            }
            return Err(Errno::UNIQUE_ALREADY_EXISTS);
        }
        if kind.event {
            return Ok(self.update_event(slot, row));
        }
        // An edit via a secondary unique index can change the primary key.
        if self.identity.is_some_and(|i| changed & 1 << i != 0) {
            self.remove(slot);
            return self.insert(row);
        }
        // Without another key, the undo of the first edit is also the undo of this one.
        if changed != 0 || self.rows[slot as usize].edit == CLEAN {
            self.record(slot);
        }
        self.put(slot, Some(row.clone()), changed);
        Ok(row)
    }

    /// As in the engine, an event leaves its place after its new form took one.
    #[cold]
    fn update_event(&mut self, slot: Slot, row: AnyRow) -> AnyRow {
        let place = self.place();
        self.remove(slot);
        self.add(place, row)
    }

    /// A failed update of the engine moves the event to the end of its index groups.
    #[cold]
    fn link_again(&mut self, slot: Slot) {
        let row = self.row(slot).clone();
        for (i, index) in self.indexes.iter_mut().enumerate().filter(|(_, i)| !i.unique) {
            let key = (self.kind.key)(&*row, i);
            index.unlink(&key, slot);
            index.link(key, slot);
        }
        self.revision = self.revision.wrapping_add(1);
    }

    /// The engine first looks for another key that a row of an earlier call has.
    #[cold]
    fn nothing_to_update(&self, row: &dyn Any) -> Errno {
        let indexes = self.indexes.iter().enumerate();
        let taken = indexes.filter(|(_, index)| index.unique);
        let taken = taken.filter_map(|(i, index)| index.find(&(self.kind.key)(row, i)));
        let mut taken: SmallVec<[_; 4]> = taken.map(|slot| self.row(slot)).collect();
        self.changes(&mut |change, new| {
            if change != Change::Removed {
                taken.retain(|row| !Rc::ptr_eq(row, new));
            }
        });
        if taken.is_empty() {
            Errno::NO_SUCH_ROW
        } else {
            Errno::UNIQUE_ALREADY_EXISTS
        }
    }

    pub fn insert(&mut self, row: AnyRow) -> Result<AnyRow, Errno> {
        let kind = self.kind;
        for (i, index) in self.indexes.iter().enumerate().filter(|(_, i)| i.unique) {
            if let Some(slot) = index.find(&(kind.key)(&*row, i)) {
                let found = self.row(slot);
                let same = (kind.same)(&**found, &*row);
                return if same {
                    Ok(found.clone())
                } else {
                    Err(Errno::UNIQUE_ALREADY_EXISTS)
                };
            }
        }
        if self.identity.is_none()
            && let Some(slot) = self.exact(&*row)
        {
            return Ok(self.row(slot).clone());
        }
        let slot = self.place();
        Ok(self.add(slot, row))
    }

    fn place(&mut self) -> Slot {
        self.free.pop().unwrap_or_else(|| {
            let slot = Slot::try_from(self.rows.len()).expect("a slot for each row");
            self.rows.push(Row {
                value: None,
                edit: CLEAN,
            });
            slot
        })
    }

    fn add(&mut self, slot: Slot, row: AnyRow) -> AnyRow {
        self.record(slot);
        self.put(slot, Some(row.clone()), self.every_index);
        row
    }

    /// The slot that still has this row, which `slot` had before the call.
    fn kept(&self, slot: Slot, before: &AnyRow) -> Option<Slot> {
        let kind = self.kind;
        let same_key = |after: &&AnyRow| {
            let changed = (kind.changed_keys)(&***after, &**before);
            self.identity.is_some_and(|i| changed & 1 << i == 0)
        };
        match self.rows[slot as usize].value.as_ref().filter(same_key) {
            Some(after) => (kind.same)(&**before, &**after).then_some(slot),
            None => self.exact(&**before),
        }
    }

    /// The rows that this call took away, then the rows that it added. A row that came back is neither.
    pub fn changes(&self, send: &mut dyn FnMut(Change, &AnyRow)) {
        let first = |(i, edit): &(usize, &Edit)| self.rows[edit.slot as usize].edit == *i as u32;
        let edits = || self.edits.iter().enumerate().filter(first);
        let mut kept = SmallVec::<[Slot; 8]>::new();
        for (_, Edit { slot, before }) in edits() {
            let Some(before) = before else { continue };
            match self.kept(*slot, before) {
                Some(slot) => kept.push(slot),
                None => send(Change::Removed, before),
            }
        }
        kept.sort_unstable();
        let added = if self.kind.event {
            Change::Event
        } else {
            Change::Added
        };
        for (_, Edit { slot, .. }) in edits() {
            if let Some(row) = &self.rows[*slot as usize].value
                && kept.binary_search(slot).is_err()
            {
                send(added, row);
            }
        }
    }

    /// Each place that this call wrote, with its row before and after.
    pub(super) fn edited<E>(
        &self,
        each: &mut dyn FnMut(Option<&AnyRow>, Option<&AnyRow>) -> Result<(), E>,
    ) -> Result<(), E> {
        for (i, Edit { slot, before }) in self.edits.iter().enumerate() {
            let row = &self.rows[*slot as usize];
            if row.edit == i as u32 {
                each(before.as_ref(), row.value.as_ref())?;
            }
        }
        Ok(())
    }

    /// The rows that stay after this call, and its net changes.
    pub fn changed(&self) -> (u64, u64, u64) {
        let (mut added, mut removed) = (0, 0);
        self.changes(&mut |change, _| match change {
            Change::Removed => removed += 1,
            Change::Added | Change::Event => added += 1,
        });
        (if self.kind.event { 0 } else { self.count }, added, removed)
    }

    /// Must not allocate for a commit, because the engine has committed then.
    pub(super) fn finish(&mut self, commit: bool) {
        if self.kind.event {
            // No row was here before the call. No watcher hears that they leave.
            self.revision = self.revision.wrapping_add(1);
            self.indexes.iter_mut().for_each(Index::clear);
            self.rows.clear();
            self.free.clear();
            self.count = 0;
        } else if !commit {
            self.revision = self.revision.wrapping_add(1);
            while let Some(edit) = self.edits.pop() {
                self.put_back(edit);
            }
        } else {
            for edit in &self.edits {
                self.rows[edit.slot as usize].edit = CLEAN;
            }
        }
        self.edits.clear();
        self.places.clear();
        self.touched = false;
    }
}

/// The indexes with a bit in `chosen`.
fn chosen(
    indexes: &mut [Index],
    chosen: u32,
) -> impl DoubleEndedIterator<Item = (usize, &mut Index)> {
    let indexes = indexes.iter_mut().enumerate();
    indexes.filter(move |(i, _)| chosen & 1 << i != 0)
}
