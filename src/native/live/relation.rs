use super::index::{Entries, Index, Layer, Slot};
use super::order::{EMPTY, Order};
use super::row::{AnyRow, Kind};
use super::{Change, Key, Query};
use crate::Errno;
use crate::table::IndexAlgo;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::any::Any;

const CLEAN: usize = usize::MAX;

struct Row {
    value: Option<AnyRow>,
    edit: usize,
    position: usize,
}

struct Edit {
    slot: Slot,
    before: Option<AnyRow>,
    pending: usize,
    keys_unchanged: bool,
}

/// Gets the row before and after a write. See [`crate::Table::on_write`].
pub type Watcher = Box<dyn Fn(Option<&dyn Any>, Option<&dyn Any>)>;

/// The rows of one table.
pub struct Relation {
    pub(super) kind: &'static Kind,
    pub(super) touched: bool,
    indexes: Vec<Index>,
    identity: Option<usize>,
    rows: Vec<Row>,
    free: Vec<Slot>,
    committed: Order,
    inserts: Order,
    edits: Vec<Edit>,
    removed: FxHashMap<Key, Slot>,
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
            indexes,
            identity,
            rows: Vec::new(),
            free: Vec::new(),
            committed: Order::default(),
            inserts: Order::default(),
            edits: Vec::new(),
            removed: FxHashMap::default(),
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

    /// Names a write to the slot, after [`Self::record`] and before the row changes.
    #[inline]
    fn tell(&self, slot: Slot, after: Option<&dyn Any>) {
        if !self.watch.is_empty() {
            tell(&self.watch, self.rows[slot].value.as_deref(), after);
        }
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
    pub fn find(&self, index: usize, key: &Key) -> Result<Option<&AnyRow>, Errno> {
        Ok(self.unique(index)?.find(key).map(|entry| &entry.1))
    }

    /// [`Self::find`] with [`Key::number`] in a unique index.
    #[inline]
    pub fn find_number(&self, index: usize, number: u64) -> Option<&AnyRow> {
        self.indexes[index].find_number(number).map(|entry| &entry.1)
    }

    pub fn scan(&self, index: usize, query: Query) -> Result<Entries, Errno> {
        let visible = |slot: Slot| self.rows[slot].value.is_some() && !self.inserted(slot);
        let rows = self.index(index)?.scan(query, &visible)?;
        // Locking chains the insert table before the committed index.
        Ok(if self.edits.is_empty() {
            rows
        } else {
            rows.partition(&|slot| self.inserted(slot))
        })
    }

    pub fn iter(&self) -> Entries {
        let mut rows = Entries::new();
        // Full scans visit unchanged committed rows, then the insert table.
        for slot in self.visible() {
            rows.single((slot, self.rows[slot].value.as_ref().unwrap().clone()));
        }
        rows
    }

    fn visible(&self) -> impl Iterator<Item = Slot> + '_ {
        self.committed
            .rows()
            .filter(|&slot| self.rows[slot].value.is_some() && !self.inserted(slot))
            .chain(self.inserts.rows())
    }

    fn inserted(&self, slot: Slot) -> bool {
        let edit = self.rows[slot].edit;
        edit != CLEAN && self.edits[edit].pending != EMPTY
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &AnyRow> {
        self.visible()
            .map(|slot| self.rows[slot].value.as_ref().unwrap())
    }

    fn identity_key(&self, row: &dyn Any) -> Key {
        match self.identity {
            Some(i) => (self.kind.key)(row, i),
            None => Key::Scalar(crate::AlgebraicValue::Bytes(self.kind.bytes(row).into())),
        }
    }

    fn exact(&self, row: &dyn Any) -> Option<Slot> {
        if let Some(i) = self.identity {
            let (slot, found) = self.indexes[i].find(&(self.kind.key)(row, i))?;
            return (self.kind.same)(&**found, row).then_some(*slot);
        }
        let target = self.kind.bytes(row);
        self.rows
            .iter()
            .position(|r| (r.value.as_ref()).is_some_and(|v| self.kind.bytes(&**v) == target))
    }

    fn record(&mut self, slot: Slot) {
        let row = &mut self.rows[slot];
        if row.edit == CLEAN {
            row.edit = self.edits.len();
            self.edits.push(Edit {
                slot,
                before: row.value.clone(),
                pending: EMPTY,
                keys_unchanged: row.value.is_some(),
            });
            // Finish must not allocate after the engine has committed.
            self.free.reserve(self.edits.len());
            self.committed.reserve(self.edits.len());
        }
        self.revision = self.revision.wrapping_add(1);
    }

    fn layer(&self, slot: Slot) -> Layer {
        if self.inserted(slot) {
            Layer::Inserted(self.edits[self.rows[slot].edit].pending)
        } else {
            Layer::Committed(self.rows[slot].position)
        }
    }

    fn unlink(&mut self, slot: Slot, layer: Layer) {
        let row = self.rows[slot].value.take().unwrap();
        for (i, index) in self.indexes.iter_mut().enumerate() {
            index.remove(&(self.kind.key)(&*row, i), slot, layer);
        }
        self.count -= 1;
    }

    fn link(&mut self, slot: Slot, row: AnyRow, keys: impl Iterator<Item = Key>, layer: Layer) {
        let entry = &mut self.rows[slot];
        for (index, key) in self.indexes.iter_mut().zip(keys) {
            index.insert(key, slot, &row, layer);
        }
        entry.value = Some(row);
        self.count += 1;
    }

    fn remove(&mut self, slot: Slot) {
        let layer = self.layer(slot);
        self.record(slot);
        self.tell(slot, None);
        let edit = &mut self.edits[self.rows[slot].edit];
        edit.keys_unchanged = false;
        if edit.pending != EMPTY {
            self.inserts.delete(edit.pending);
            edit.pending = EMPTY;
        }
        if let Some(before) = &edit.before {
            let before = before.clone();
            self.removed.insert(self.identity_key(&*before), slot);
        }
        self.unlink(slot, layer);
    }

    pub fn delete(&mut self, row: &dyn Any) -> bool {
        let Some(slot) = self.exact(row) else {
            return false;
        };
        self.remove(slot);
        true
    }

    pub fn delete_unique(&mut self, index: usize, key: &Key) -> Result<bool, Errno> {
        let Some(&(slot, _)) = self.unique(index)?.find(key) else {
            return Ok(false);
        };
        self.remove(slot);
        Ok(true)
    }

    pub fn delete_scan(&mut self, index: usize, query: Query) -> Result<u64, Errno> {
        let rows = self.scan(index, query)?;
        Ok(self.delete_found(&rows))
    }

    /// Deletes what a scan found, before any other write.
    pub(crate) fn delete_found(&mut self, rows: &Entries) -> u64 {
        for &(slot, _) in rows.entries() {
            self.remove(slot);
        }
        rows.len() as u64
    }

    pub fn clear(&mut self) -> u64 {
        // Locking counts all committed rows, including those already marked deleted.
        let mut count = self.count;
        self.changes(&mut |kind, _| count += u64::from(kind == Change::Removed));
        // Clearing the insert table frees rows in scan order. A later insert
        // reuses the last freed position, even in the same transaction.
        let slots = self.visible().collect::<Vec<_>>();
        for slot in slots {
            self.remove(slot);
        }
        count
    }

    pub fn update(&mut self, index: usize, row: AnyRow) -> Result<AnyRow, Errno> {
        let unique = self.unique(index)?;
        let key = (self.kind.key)(&*row, index);
        if let Some(&(slot, _)) = unique.find(&key) {
            return self.write(row, Some((slot, index)));
        }
        // The engine checks other committed unique keys before reporting a missing row.
        for (i, other) in self.indexes.iter().enumerate() {
            if i != index
                && other.unique
                && let Some(&(slot, _)) = other.find(&(self.kind.key)(&*row, i))
                && !self.inserted(slot)
            {
                return Err(Errno::UNIQUE_ALREADY_EXISTS);
            }
        }
        Err(Errno::NO_SUCH_ROW)
    }

    pub fn insert(&mut self, row: AnyRow) -> Result<AnyRow, Errno> {
        self.write(row, None)
    }

    /// `previous` is the row to replace and the index that found it.
    fn write(&mut self, row: AnyRow, previous: Option<(Slot, usize)>) -> Result<AnyRow, Errno> {
        let kind = self.kind;
        let (mut old, matched) = previous.unzip();
        let mut keys = SmallVec::<[Key; 4]>::new();
        let mut pending_conflict = false;
        for (i, index) in self.indexes.iter().enumerate() {
            let key = (kind.key)(&*row, i);
            if index.unique
                && matched != Some(i)
                && let Some((slot, found)) = index.find(&key)
                && Some(*slot) != old
            {
                if old.is_none() && (kind.same)(&**found, &*row) {
                    return Ok(found.clone());
                }
                if !self.inserted(*slot) || old.is_none() {
                    return Err(Errno::UNIQUE_ALREADY_EXISTS);
                }
                pending_conflict = true;
            }
            keys.push(key);
        }
        if pending_conflict {
            // The engine checks committed keys first. A conflict in the insert table
            // removes and reinserts the old pending row in its index groups.
            let slot = old.unwrap();
            if self.inserted(slot) {
                let layer = self.layer(slot);
                let value = self.rows[slot].value.as_ref().unwrap();
                for (i, index) in self
                    .indexes
                    .iter_mut()
                    .enumerate()
                    .filter(|(_, i)| !i.unique)
                {
                    index.replace((kind.key)(&**value, i), slot, value, layer, layer);
                }
            }
            return Err(Errno::UNIQUE_ALREADY_EXISTS);
        }
        if self.identity.is_none()
            && let Some(slot) = self.exact(&*row)
        {
            return Ok(self.rows[slot].value.clone().unwrap());
        }

        // An edit via a secondary unique index can change the primary key.
        if let Some(slot) = old
            && matched != self.identity
            && let Some(i) = self.identity
            && keys[i] != (kind.key)(&**self.rows[slot].value.as_ref().unwrap(), i)
        {
            self.remove(slot);
            old = None;
        }
        let slot = old
            .or_else(|| {
                if self.removed.is_empty() {
                    return None;
                }
                self.removed.remove(&self.identity_key(&*row))
            })
            .or_else(|| self.free.pop())
            .unwrap_or_else(|| {
                self.rows.push(Row {
                    value: None,
                    edit: CLEAN,
                    position: EMPTY,
                });
                self.rows.len() - 1
            });
        let layer = self.layer(slot);
        self.record(slot);
        self.tell(slot, Some(&*row));
        let edit = &mut self.edits[self.rows[slot].edit];
        // Locking writes the replacement before freeing the previous insert.
        let pos = self.inserts.insert(slot);
        if edit.pending != EMPTY {
            self.inserts.delete(edit.pending);
        }
        edit.pending = if edit
            .before
            .as_ref()
            .is_some_and(|before| (kind.same)(&**before, &*row))
        {
            self.inserts.delete(pos);
            EMPTY
        } else {
            pos
        };
        let new = self.layer(slot);
        if old.is_some() {
            let entry = &mut self.rows[slot];
            let previous = entry.value.as_ref().unwrap();
            for (i, (index, key)) in self.indexes.iter_mut().zip(keys).enumerate() {
                let prior = (kind.key)(&**previous, i);
                if prior == key {
                    index.replace(key, slot, &row, layer, new);
                } else {
                    self.edits[entry.edit].keys_unchanged = false;
                    index.remove(&prior, slot, layer);
                    index.insert(key, slot, &row, new);
                }
            }
            self.rows[slot].value = Some(row.clone());
        } else {
            self.link(slot, row.clone(), keys.into_iter(), new);
        }
        Ok(row)
    }

    fn deleted(rows: &[Row], edits: &[Edit]) -> impl Iterator<Item = usize> {
        edits.iter().filter_map(move |edit| {
            let row = &rows[edit.slot];
            (edit.before.is_some() && (edit.pending != EMPTY || row.value.is_none()))
                .then_some(row.position)
        })
    }

    pub fn changes(&self, send: &mut dyn FnMut(Change, &AnyRow)) {
        let mut deleted: SmallVec<[usize; 8]> = Self::deleted(&self.rows, &self.edits).collect();
        deleted.sort_unstable();
        for pos in deleted {
            let row = &self.rows[self.committed.at(pos)];
            send(
                Change::Removed,
                self.edits[row.edit].before.as_ref().unwrap(),
            );
        }
        let change = if self.kind.event {
            Change::Event
        } else {
            Change::Added
        };
        for slot in self.inserts.rows() {
            send(change, self.rows[slot].value.as_ref().unwrap());
        }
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

    pub(super) fn finish(&mut self, commit: bool) {
        if self.kind.event {
            for index in &mut self.indexes {
                index.clear();
            }
            self.count = 0;
            self.rows.clear();
            self.edits.clear();
            self.revision = self.revision.wrapping_add(1);
        } else {
            for index in &mut self.indexes {
                index.finish(commit);
            }
            if commit {
                self.committed
                    .delete_all(Self::deleted(&self.rows, &self.edits));
                for slot in self.inserts.rows() {
                    self.rows[slot].position = self.committed.insert(slot);
                }
            } else {
                // Remove all replacements first. Two rows may have traded unique keys.
                for i in 0..self.edits.len() {
                    let slot = self.edits[i].slot;
                    let before = self.edits[i].before.as_deref();
                    if before.is_some() || self.rows[slot].value.is_some() {
                        self.tell(slot, before);
                    }
                    if !self.edits[i].keys_unchanged && self.rows[slot].value.is_some() {
                        self.unlink(slot, Layer::Undo);
                    }
                }
                self.revision = self.revision.wrapping_add(1);
            }
            while let Some(Edit { slot, before, .. }) = self.edits.pop() {
                self.rows[slot].edit = CLEAN;
                if !commit && let Some(row) = before {
                    if self.rows[slot].value.is_some() {
                        for (i, index) in self.indexes.iter_mut().enumerate() {
                            index.replace(
                                (self.kind.key)(&*row, i),
                                slot,
                                &row,
                                Layer::Undo,
                                Layer::Undo,
                            );
                        }
                        self.rows[slot].value = Some(row);
                    } else {
                        let kind = self.kind;
                        let keys = (0..self.indexes.len()).map(|i| (kind.key)(&*row, i));
                        self.link(slot, row.clone(), keys, Layer::Undo);
                    }
                }
                if self.rows[slot].value.is_none() {
                    self.free.push(slot);
                }
            }
        }
        self.inserts.clear();
        self.removed.clear();
        self.touched = false;
    }
}
