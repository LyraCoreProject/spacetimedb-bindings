use super::index::{Index, Slot};
use super::{Change, Key, LiveTable, Query, Scan};
use crate::table::IndexAlgo;
use crate::{Errno, Serialize, bsatn};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::cell::Cell;
use std::rc::Rc;

const CLEAN: usize = usize::MAX;

struct Row<R> {
    value: Option<Rc<R>>,
    edit: usize,
    // Positions in equal-key postings. A move or truncation can invalidate a hint.
    hints: [u16; 4],
}

struct Edit<R> {
    slot: Slot,
    before: Option<Rc<R>>,
    changed: Cell<Option<bool>>,
    keys_unchanged: bool,
}

pub struct Relation<T: LiveTable> {
    pub(super) touched: bool,
    indexes: Vec<Index<T::Row>>,
    identity: Option<usize>,
    rows: Vec<Row<T::Row>>,
    free: Vec<Slot>,
    edits: Vec<Edit<T::Row>>,
    removed: FxHashMap<Key, Slot>,
    count: u64,
    revision: u64,
}

fn bytes(row: &impl Serialize) -> Vec<u8> {
    bsatn::to_vec(row).expect("table rows are BSATN encodable")
}

impl<T: LiveTable> Relation<T> {
    pub(super) fn new() -> Self {
        let indexes: Vec<_> = T::INDEXES
            .iter()
            .map(|&desc| Index::new(desc, T::UNIQUE_COLUMNS))
            .collect();
        let identity = T::PRIMARY_KEY
            .and_then(|pk| {
                T::INDEXES.iter().position(|d| match d.algo {
                    IndexAlgo::Direct { column } => column == pk,
                    IndexAlgo::Hash { columns } | IndexAlgo::BTree { columns } => columns == [pk],
                })
            })
            .or_else(|| indexes.iter().position(|i| i.unique));
        Self {
            touched: false,
            indexes,
            identity,
            rows: Vec::new(),
            free: Vec::new(),
            edits: Vec::new(),
            removed: FxHashMap::default(),
            count: 0,
            revision: 0,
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

    fn index(&self, index: usize) -> Result<&Index<T::Row>, Errno> {
        self.indexes.get(index).ok_or(Errno::NO_SUCH_INDEX)
    }

    fn unique(&self, index: usize) -> Result<&Index<T::Row>, Errno> {
        let idx = self.index(index)?;
        if idx.unique {
            Ok(idx)
        } else {
            Err(Errno::INDEX_NOT_UNIQUE)
        }
    }

    #[inline]
    pub fn find(&self, index: usize, key: &Key) -> Result<Option<&Rc<T::Row>>, Errno> {
        Ok(self.unique(index)?.find(key).map(|e| &e.1))
    }

    pub fn scan(&self, index: usize, query: Query) -> Result<Scan<T::Row>, Errno> {
        let rows = self.index(index)?.scan(query)?;
        // Locking chains the insert table before the committed index.
        Ok(if self.edits.is_empty() {
            rows
        } else {
            rows.partition(|slot| self.inserted(slot))
        })
    }

    pub fn iter(&self) -> Scan<T::Row> {
        let mut rows = Scan::new();
        for (slot, row) in self.rows.iter().enumerate() {
            if let Some(value) = &row.value {
                rows.single((slot, value.clone()));
            }
        }
        // A full scan has the two halves in the opposite order.
        if self.edits.is_empty() {
            rows
        } else {
            rows.partition(|slot| !self.inserted(slot))
        }
    }

    fn inserted(&self, slot: Slot) -> bool {
        let edit = self.rows[slot].edit;
        edit != CLEAN && self.changed(&self.edits[edit])
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &T::Row> {
        self.rows.iter().filter_map(|r| r.value.as_deref())
    }

    fn identity_key(&self, row: &T::Row) -> Key {
        match self.identity {
            Some(i) => T::key(row, i),
            None => Key::Scalar(crate::AlgebraicValue::Bytes(bytes(row).into())),
        }
    }

    fn exact(&self, row: &T::Row) -> Option<Slot> {
        if let Some(i) = self.identity {
            let (slot, found) = self.indexes[i].find(&T::key(row, i))?;
            return (bytes(&**found) == bytes(row)).then_some(*slot);
        }
        let target = bytes(row);
        self.rows
            .iter()
            .position(|r| r.value.as_deref().is_some_and(|v| bytes(v) == target))
    }

    fn record(&mut self, slot: Slot) {
        let row = &mut self.rows[slot];
        if row.edit != CLEAN {
            self.edits[row.edit].changed.set(None);
        } else {
            row.edit = self.edits.len();
            self.edits.push(Edit {
                slot,
                before: row.value.clone(),
                changed: Cell::new(None),
                keys_unchanged: row.value.is_some(),
            });
            // Finish must not allocate after the engine has committed.
            self.free.reserve(self.edits.len());
        }
        self.revision = self.revision.wrapping_add(1);
    }

    fn unlink(&mut self, slot: Slot) {
        let row = self.rows[slot].value.take().unwrap();
        for (i, index) in self.indexes.iter_mut().enumerate() {
            index.remove(&T::key(&row, i), slot);
        }
        self.count -= 1;
    }

    fn link(&mut self, slot: Slot, row: Rc<T::Row>, keys: impl Iterator<Item = Key>) {
        let entry = &mut self.rows[slot];
        for (i, (index, key)) in self.indexes.iter_mut().zip(keys).enumerate() {
            index.insert(key, slot, &row, entry.hints.get_mut(i).unwrap_or(&mut 0));
        }
        entry.value = Some(row);
        self.count += 1;
    }

    fn remove(&mut self, slot: Slot) {
        self.record(slot);
        let edit = &mut self.edits[self.rows[slot].edit];
        edit.keys_unchanged = false;
        if let Some(before) = &edit.before {
            let before = before.clone();
            self.removed.insert(self.identity_key(&before), slot);
        }
        self.unlink(slot);
    }

    pub fn delete(&mut self, row: &T::Row) -> bool {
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
        for &(slot, _) in rows.entries() {
            self.remove(slot);
        }
        Ok(rows.len() as u64)
    }

    pub fn clear(&mut self) -> u64 {
        // Locking counts all committed rows, including those already marked deleted.
        let mut count = self.count;
        self.changes(|kind, _| count += u64::from(kind == Change::Removed));
        for slot in (0..self.rows.len()).rev() {
            if self.rows[slot].value.is_some() {
                self.remove(slot);
            }
        }
        count
    }

    pub fn insert(
        &mut self,
        mut row: T::Row,
        next: &mut dyn FnMut(u16) -> Result<i128, Errno>,
    ) -> Result<Rc<T::Row>, Errno> {
        T::generate(&mut row, next)?;
        self.write(row, None)
    }

    pub fn upsert(
        &mut self,
        index: usize,
        row: T::Row,
        next: &mut dyn FnMut(u16) -> Result<i128, Errno>,
    ) -> Result<Rc<T::Row>, Errno> {
        self.unique(index)?;
        self.delete_unique(index, &T::key(&row, index))?;
        self.insert(row, next)
    }

    pub fn update(
        &mut self,
        index: usize,
        mut row: T::Row,
        next: &mut dyn FnMut(u16) -> Result<i128, Errno>,
    ) -> Result<Rc<T::Row>, Errno> {
        T::generate(&mut row, next)?;
        let unique = self.unique(index)?;
        let key = T::key(&row, index);
        if let Some(&(slot, _)) = unique.find(&key) {
            return self.write(row, Some((slot, index)));
        }
        // The engine checks other committed unique keys before reporting a missing row.
        for (i, other) in self.indexes.iter().enumerate() {
            if i != index
                && other.unique
                && let Some(&(slot, _)) = other.find(&T::key(&row, i))
                && !self.inserted(slot)
            {
                return Err(Errno::UNIQUE_ALREADY_EXISTS);
            }
        }
        Err(Errno::NO_SUCH_ROW)
    }

    pub(super) fn write(
        &mut self,
        row: T::Row,
        previous: Option<(Slot, usize)>,
    ) -> Result<Rc<T::Row>, Errno> {
        let (mut old, matched) = previous.unzip();
        let mut keys = SmallVec::<[Key; 4]>::new();
        for (i, index) in self.indexes.iter().enumerate() {
            let key = T::key(&row, i);
            if index.unique
                && matched != Some(i)
                && let Some((slot, found)) = index.find(&key)
                && Some(*slot) != old
            {
                if old.is_none() && bytes(&**found) == bytes(&row) {
                    return Ok(found.clone());
                }
                return Err(Errno::UNIQUE_ALREADY_EXISTS);
            }
            keys.push(key);
        }
        if self.identity.is_none()
            && let Some(slot) = self.exact(&row)
        {
            return Ok(self.rows[slot].value.clone().unwrap());
        }

        // An edit via a secondary unique index can change the primary key.
        if let Some(slot) = old
            && matched != self.identity
            && let Some(i) = self.identity
            && keys[i] != T::key(self.rows[slot].value.as_ref().unwrap(), i)
        {
            self.remove(slot);
            old = None;
        }
        let slot = old
            .or_else(|| {
                if self.removed.is_empty() {
                    return None;
                }
                self.removed.remove(&self.identity_key(&row))
            })
            .or_else(|| self.free.pop())
            .unwrap_or_else(|| {
                self.rows.push(Row {
                    value: None,
                    edit: CLEAN,
                    hints: [0; 4],
                });
                self.rows.len() - 1
            });
        let row = Rc::new(row);
        self.record(slot);
        if old.is_some() {
            let entry = &mut self.rows[slot];
            let previous = entry.value.as_ref().unwrap();
            for (i, (index, key)) in self.indexes.iter_mut().zip(keys).enumerate() {
                let prior = T::key(previous, i);
                let mut dummy = 0;
                let hint = entry.hints.get_mut(i).unwrap_or(&mut dummy);
                if prior == key {
                    index.replace(&key, slot, &row, hint);
                } else {
                    self.edits[entry.edit].keys_unchanged = false;
                    index.remove(&prior, slot);
                    index.insert(key, slot, &row, hint);
                }
            }
            self.rows[slot].value = Some(row.clone());
        } else {
            self.link(slot, row.clone(), keys.into_iter());
        }
        Ok(row)
    }

    fn changed(&self, edit: &Edit<T::Row>) -> bool {
        if let Some(changed) = edit.changed.get() {
            return changed;
        }
        let changed = match (&edit.before, &self.rows[edit.slot].value) {
            (None, None) => false,
            (Some(a), Some(b)) => bytes(&**a) != bytes(&**b),
            _ => true,
        };
        edit.changed.set(Some(changed));
        changed
    }

    pub fn changes(&self, mut send: impl FnMut(Change, &T::Row)) {
        for edit in &self.edits {
            let after = self.rows[edit.slot].value.as_deref();
            let before = edit.before.as_deref();
            if !self.changed(edit) {
                continue;
            }
            if let Some(row) = before {
                send(Change::Removed, row);
            }
            if let Some(row) = after {
                send(
                    if T::IS_EVENT {
                        Change::Event
                    } else {
                        Change::Added
                    },
                    row,
                );
            }
        }
    }

    pub(super) fn finish(&mut self, commit: bool) {
        if T::IS_EVENT {
            for index in &mut self.indexes {
                index.clear();
            }
            self.count = 0;
            self.rows.clear();
            self.edits.clear();
            self.revision = self.revision.wrapping_add(1);
        } else {
            if !commit {
                // Remove all replacements first. Two rows may have traded unique keys.
                for i in 0..self.edits.len() {
                    let slot = self.edits[i].slot;
                    if !self.edits[i].keys_unchanged && self.rows[slot].value.is_some() {
                        self.unlink(slot);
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
                                &T::key(&row, i),
                                slot,
                                &row,
                                self.rows[slot].hints.get_mut(i).unwrap_or(&mut 0),
                            );
                        }
                        self.rows[slot].value = Some(row);
                    } else {
                        let keys = (0..self.indexes.len()).map(|i| T::key(&row, i));
                        self.link(slot, row.clone(), keys);
                    }
                }
                if self.rows[slot].value.is_none() {
                    self.free.push(slot);
                }
            }
        }
        self.removed.clear();
        self.touched = false;
    }
}
