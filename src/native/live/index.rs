use super::row::AnyRow;
use super::{Key, Query};
use crate::Errno;
use crate::table::{IndexAlgo, IndexDesc};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::ops::Bound::{self, Excluded, Included, Unbounded};
use std::rc::Rc;

pub(super) type Slot = usize;
type Entry = (Slot, AnyRow);

enum Posting {
    One(Entry),
    Many(Rc<Vec<Entry>>),
}

impl Posting {
    fn entries(&self) -> &[Entry] {
        match self {
            Self::One(e) => std::slice::from_ref(e),
            Self::Many(rows) => rows,
        }
    }

    fn prepared(&mut self) -> &mut Vec<Entry> {
        let Self::Many(entries) = self else {
            unreachable!()
        };
        Rc::get_mut(entries).expect("detached before commit")
    }

    fn prepare(&mut self, extra: usize) {
        if let Self::One(entry) = self {
            *self = Self::Many(Rc::new(vec![entry.clone()]));
        }
        if let Self::Many(rows) = self {
            Rc::make_mut(rows).reserve(extra);
        }
    }
}

/// Unique indexes are edited in place. A non-unique index has two observable
/// orders, the current insert table and the committed rows still visible.
#[derive(Clone, Copy)]
pub(super) enum Layer {
    Committed(usize),
    Inserted(usize),
    Undo,
}

struct Changes {
    deletes: SmallVec<[(usize, Slot); 2]>,
    inserts: SmallVec<[(usize, Entry); 2]>,
}

impl Changes {
    fn new() -> Self {
        Self {
            deletes: SmallVec::new(),
            inserts: SmallVec::new(),
        }
    }

    fn delete(&mut self, rows: &mut Vec<Entry>, positions: &mut [usize]) {
        if rows.len() == self.deletes.len() {
            rows.clear();
        } else {
            self.deletes.sort_unstable();
            for &(_, slot) in &self.deletes {
                let i = positions[slot];
                debug_assert_eq!(rows[i].0, slot);
                rows.swap_remove(i);
                if let Some(moved) = rows.get(i) {
                    positions[moved.0] = i;
                }
            }
        }
    }

    fn insert(&mut self, rows: &mut Vec<Entry>, positions: &mut [usize]) {
        self.inserts.sort_unstable_by_key(|e| e.0);
        for (_, entry) in self.inserts.drain(..) {
            positions[entry.0] = rows.len();
            rows.push(entry);
        }
    }
}

/// A point scan retains one posting. Writers detach only the postings still in use.
pub struct Entries {
    groups: SmallVec<[Posting; 4]>,
    group: usize,
    offset: usize,
    remaining: usize,
}

impl Entries {
    pub(crate) fn new() -> Self {
        Self {
            groups: SmallVec::new(),
            group: 0,
            offset: 0,
            remaining: 0,
        }
    }

    pub(super) fn single(&mut self, entry: Entry) {
        self.groups.push(Posting::One(entry));
        self.remaining += 1;
    }

    fn push(&mut self, posting: &Posting) {
        match posting {
            Posting::One(e) => self.single(e.clone()),
            Posting::Many(rows) => {
                self.remaining += rows.len();
                self.groups.push(Posting::Many(rows.clone()));
            }
        }
    }

    pub(super) fn partition(self, first: &dyn Fn(Slot) -> bool) -> Self {
        if self.len() < 2 {
            return self;
        }
        let mut seen_second = false;
        let mixed = self.entries().any(|(slot, _)| {
            if first(*slot) {
                seen_second
            } else {
                seen_second = true;
                false
            }
        });
        if !mixed {
            return self;
        }
        let mut out = Self::new();
        for group in [true, false] {
            for entry in self.entries().filter(|e| first(e.0) == group) {
                out.single(entry.clone());
            }
        }
        out
    }

    pub(super) fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.groups.iter().flat_map(Posting::entries)
    }
}

impl Iterator for Entries {
    type Item = AnyRow;
    fn next(&mut self) -> Option<Self::Item> {
        let rows = self.groups.get(self.group)?.entries();
        let row = rows[self.offset].1.clone();
        self.remaining -= 1;
        self.offset += 1;
        if self.offset == rows.len() {
            self.group += 1;
            self.offset = 0;
        }
        Some(row)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for Entries {}

pub(super) struct Index {
    pub unique: bool,
    ranged: bool,
    numbers: FxHashMap<u64, Entry>,
    ordered: OnceCell<BTreeSet<u64>>,
    postings: FxHashMap<Key, Posting>,
    sorted: OnceCell<BTreeSet<Key>>,
    edits: FxHashMap<Key, Changes>,
    // Slot to offset in its committed group. A boolean key can cover most of a table.
    positions: Vec<usize>,
}

impl Index {
    pub fn new(desc: IndexDesc<'_>, unique: &[u16]) -> Self {
        let column = match desc.algo {
            IndexAlgo::BTree { columns: [c] } | IndexAlgo::Hash { columns: [c] } => Some(*c),
            IndexAlgo::Direct { column } => Some(column),
            _ => None,
        };
        Self {
            unique: column.is_some_and(|c| unique.contains(&c)),
            ranged: !matches!(desc.algo, IndexAlgo::Hash { .. }),
            ordered: OnceCell::new(),
            numbers: FxHashMap::default(),
            postings: FxHashMap::default(),
            sorted: OnceCell::new(),
            edits: FxHashMap::default(),
            positions: Vec::new(),
        }
    }

    pub fn distinct(&self) -> usize {
        let empty = self
            .edits
            .iter()
            .filter(|(key, edits)| {
                edits.inserts.is_empty()
                    && edits.deletes.len() == self.postings[*key].entries().len()
            })
            .count();
        self.numbers.len() + self.postings.len() - empty
    }

    #[inline]
    pub fn find(&self, key: &Key) -> Option<&Entry> {
        if self.unique
            && let Some(id) = key.number()
        {
            self.numbers.get(&id)
        } else {
            self.postings.get(key)?.entries().first()
        }
    }

    #[inline]
    pub fn find_number(&self, number: u64) -> Option<&Entry> {
        debug_assert!(self.unique);
        self.numbers.get(&number)
    }

    pub fn insert(&mut self, key: Key, slot: Slot, row: &AnyRow, layer: Layer) {
        if self.unique
            && let Some(id) = key.number()
        {
            self.numbers.insert(id, (slot, row.clone()));
            if let Some(keys) = self.ordered.get_mut() {
                keys.insert(id);
            }
        } else if self.unique {
            if let Some(keys) = self.sorted.get_mut() {
                keys.insert(key.clone());
            }
            self.postings.insert(key, Posting::One((slot, row.clone())));
        } else {
            match layer {
                Layer::Undo => {}
                Layer::Committed(_) => {
                    // Reinserting the original bytes cancels a committed delete.
                    let deleted = &mut self.edits.get_mut(&key).unwrap().deletes;
                    let i = deleted.iter().position(|e| e.1 == slot).unwrap();
                    deleted.swap_remove(i);
                }
                Layer::Inserted(pos) => {
                    if slot >= self.positions.len() {
                        self.positions.resize(slot + 1, 0);
                    }
                    let changes = self.edits.entry(key.clone()).or_insert_with(Changes::new);
                    changes.inserts.push((pos, (slot, row.clone())));
                    let sorted = &mut self.sorted;
                    // Reserve now. No allocation or snapshot detachment is safe after commit.
                    self.postings
                        .entry(key)
                        .or_insert_with_key(|key| {
                            if let Some(keys) = sorted.get_mut() {
                                keys.insert(key.clone());
                            }
                            Posting::Many(Rc::new(Vec::new()))
                        })
                        .prepare(changes.inserts.len());
                }
            }
        }
    }

    pub fn remove(&mut self, key: &Key, slot: Slot, layer: Layer) {
        if self.unique
            && let Some(id) = key.number()
        {
            self.numbers.remove(&id);
            if let Some(keys) = self.ordered.get_mut() {
                keys.remove(&id);
            }
        } else if self.unique {
            self.postings.remove(key);
            if let Some(keys) = self.sorted.get_mut() {
                keys.remove(key);
            }
        } else {
            match layer {
                Layer::Undo => {}
                Layer::Committed(pos) => {
                    let changes = self.edits.entry(key.clone()).or_insert_with(Changes::new);
                    changes.deletes.push((pos, slot));
                    self.postings.get_mut(key).unwrap().prepare(0);
                }
                Layer::Inserted(_) => {
                    let inserted = &mut self.edits.get_mut(key).unwrap().inserts;
                    let i = inserted.iter().position(|e| e.1.0 == slot).unwrap();
                    inserted.swap_remove(i);
                }
            }
        }
    }

    pub fn replace(&mut self, key: Key, slot: Slot, row: &AnyRow, old: Layer, new: Layer) {
        if !self.unique {
            let (Layer::Committed(from), Layer::Inserted(to)) = (old, new) else {
                self.remove(&key, slot, old);
                return self.insert(key, slot, row, new);
            };
            // The same edits as above, with one search in each map.
            let changes = self.edits.entry(key.clone()).or_insert_with(Changes::new);
            changes.deletes.push((from, slot));
            changes.inserts.push((to, (slot, row.clone())));
            self.postings.get_mut(&key).unwrap().prepare(changes.inserts.len());
        } else if let Some(id) = key.number() {
            self.numbers.get_mut(&id).unwrap().1 = row.clone();
        } else {
            *self.postings.get_mut(&key).unwrap() = Posting::One((slot, row.clone()));
        }
    }

    pub fn finish(&mut self, commit: bool) {
        // Locking merges the delete bitmap and then the insert table in physical order.
        // A row can change keys. Read all old positions before assigning new ones.
        if commit {
            for (key, changes) in &mut self.edits {
                if !changes.deletes.is_empty() {
                    let rows = self.postings.get_mut(key).unwrap().prepared();
                    changes.delete(rows, &mut self.positions);
                }
            }
        }
        for (key, mut changes) in self.edits.drain() {
            let posting = self.postings.get_mut(&key).unwrap();
            let rows = posting.prepared();
            if commit {
                changes.insert(rows, &mut self.positions);
            }
            match rows.len() {
                0 => {
                    self.postings.remove(&key);
                    if let Some(keys) = self.sorted.get_mut() {
                        keys.remove(&key);
                    }
                }
                1 => *posting = Posting::One(rows.pop().unwrap()),
                _ => {}
            }
        }
        // Do not scan an import-sized hash table on every later single-row edit.
        if self.edits.capacity() > 1024 {
            self.edits = FxHashMap::default();
        }
    }

    fn collect(
        &self,
        rows: &mut Entries,
        key: &Key,
        posting: &Posting,
        visible: &dyn Fn(Slot) -> bool,
    ) {
        if let Some(changes) = self.edits.get(key) {
            for (_, entry) in &changes.inserts {
                rows.single(entry.clone());
            }
            for entry in posting.entries().iter().filter(|e| visible(e.0)) {
                rows.single(entry.clone());
            }
        } else {
            rows.push(posting);
        }
    }

    pub fn clear(&mut self) {
        self.ordered.take();
        self.numbers.clear();
        self.sorted.take();
        self.postings.clear();
        self.edits.clear();
        self.positions.clear();
    }

    pub fn scan(&self, query: Query, visible: &dyn Fn(Slot) -> bool) -> Result<Entries, Errno> {
        let mut rows = Entries::new();
        match query {
            Query::Point(key) if self.unique => {
                if let Some(e) = self.find(&key) {
                    rows.single(e.clone());
                }
            }
            Query::Point(key) => {
                if let Some(p) = self.postings.get(&key) {
                    self.collect(&mut rows, &key, p, visible);
                }
            }
            Query::Range(mut lo, mut hi) => {
                if !self.ranged {
                    return Err(Errno::WRONG_INDEX_ALGO);
                }
                if !self.numbers.is_empty() {
                    let bound = |k: Key| k.number().expect("numeric index bound");
                    let (lo, hi) = (lo.map(bound), hi.map(bound));
                    if !empty(&lo, &hi) {
                        // Only indexes used for range lookups pay for an ordered copy of the keys.
                        let keys = self
                            .ordered
                            .get_or_init(|| self.numbers.keys().copied().collect());
                        for id in keys.range((lo, hi)) {
                            rows.single(self.numbers[id].clone());
                        }
                    }
                    return Ok(rows);
                }
                let keys = self
                    .sorted
                    .get_or_init(|| self.postings.keys().cloned().collect());
                if matches!(keys.first(), Some(Key::Numbers(_))) {
                    lo = lo.map(Key::pack);
                    hi = hi.map(Key::pack);
                }
                if !empty(&lo, &hi) {
                    for key in keys.range((lo, hi)) {
                        self.collect(&mut rows, key, &self.postings[key], visible);
                    }
                }
            }
        }
        Ok(rows)
    }
}

fn empty<K: Ord>(lo: &Bound<K>, hi: &Bound<K>) -> bool {
    match (lo, hi) {
        (Unbounded, _) | (_, Unbounded) => false,
        (Included(a), Included(b)) => a > b,
        (Included(a) | Excluded(a), Included(b) | Excluded(b)) => a >= b,
    }
}
