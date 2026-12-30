use super::{Key, Query};
use crate::Errno;
use crate::table::{IndexAlgo, IndexDesc};
use rustc_hash::FxHashMap;
use smallvec::{SmallVec, smallvec};
use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::ops::Bound::{self, Excluded, Included, Unbounded};

/// A row keeps its slot while it is in the table.
pub(crate) type Slot = u32;
pub(crate) type Slots = SmallVec<[Slot; 8]>;

/// The slots of the rows by their keys. A row with a new key goes to the end of its group. When a row
/// leaves, the last one of the group takes its place.
pub(super) struct Index {
    pub unique: bool,
    ranged: bool,
    numbers: FxHashMap<u64, Slot>,
    ordered: OnceCell<BTreeSet<u64>>,
    groups: FxHashMap<Key, SmallVec<[Slot; 4]>>,
    sorted: OnceCell<BTreeSet<Key>>,
    /// The place of each slot in its group. A boolean key can cover most of a table.
    places: Vec<u32>,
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
            numbers: FxHashMap::default(),
            ordered: OnceCell::new(),
            groups: FxHashMap::default(),
            sorted: OnceCell::new(),
            places: Vec::new(),
        }
    }

    pub fn distinct(&self) -> usize {
        self.numbers.len() + self.groups.len()
    }

    /// The row with this key in a unique index.
    #[inline]
    pub fn find(&self, key: &Key) -> Option<Slot> {
        debug_assert!(self.unique);
        match key.number() {
            Some(number) => self.find_number(number),
            None => self.groups.get(key).map(|group| group[0]),
        }
    }

    #[inline]
    pub fn find_number(&self, number: u64) -> Option<Slot> {
        debug_assert!(self.unique);
        self.numbers.get(&number).copied()
    }

    pub fn link(&mut self, key: Key, slot: Slot) {
        if self.unique
            && let Some(number) = key.number()
        {
            if let Some(keys) = self.ordered.get_mut() {
                keys.insert(number);
            }
            self.numbers.insert(number, slot);
            return;
        }
        if let Some(group) = self.groups.get_mut(&key) {
            group.push(slot);
            let place = group.len() as u32 - 1;
            self.set_place(slot, place);
            return;
        }
        if let Some(keys) = self.sorted.get_mut() {
            keys.insert(key.clone());
        }
        self.groups.insert(key, smallvec![slot]);
        self.set_place(slot, 0);
    }

    fn set_place(&mut self, slot: Slot, place: u32) {
        let slot = slot as usize;
        if slot >= self.places.len() {
            self.places.resize(slot + 1, 0);
        }
        self.places[slot] = place;
    }

    /// Gives the place for [`Self::link_back`].
    pub fn unlink(&mut self, key: &Key, slot: Slot) -> u32 {
        if self.unique
            && let Some(number) = key.number()
        {
            self.numbers.remove(&number);
            if let Some(keys) = self.ordered.get_mut() {
                keys.remove(&number);
            }
            return 0;
        }
        let place = self.places[slot as usize];
        let group = self.groups.get_mut(key).expect("a group for each key");
        let removed = group.swap_remove(place as usize);
        debug_assert_eq!(removed, slot);
        if let Some(&moved) = group.get(place as usize) {
            self.places[moved as usize] = place;
        } else if group.is_empty() {
            self.groups.remove(key);
            if let Some(keys) = self.sorted.get_mut() {
                keys.remove(key);
            }
        }
        place
    }

    /// Undoes [`Self::unlink`] when everything after it is undone.
    pub fn link_back(&mut self, key: Key, slot: Slot, place: u32) {
        if self.unique && key.number().is_some() {
            return self.link(key, slot);
        }
        self.link(key.clone(), slot);
        let group = self.groups.get_mut(&key).expect("a group for each key");
        let last = group.len() - 1;
        group.swap(place as usize, last);
        let moved = group[last];
        self.places[moved as usize] = last as u32;
        self.places[slot as usize] = place;
    }

    pub fn clear(&mut self) {
        self.numbers.clear();
        self.ordered.take();
        self.groups.clear();
        self.sorted.take();
        self.places.clear();
    }

    /// The groups come in the order of their keys.
    pub fn scan(&self, query: Query) -> Result<Slots, Errno> {
        let mut slots = Slots::new();
        match query {
            Query::Point(key) if self.unique => slots.extend(self.find(&key)),
            Query::Point(key) => {
                if let Some(group) = self.groups.get(&key) {
                    slots.extend_from_slice(group);
                }
            }
            Query::Range(..) if !self.ranged => return Err(Errno::WRONG_INDEX_ALGO),
            Query::Range(lo, hi) if !self.numbers.is_empty() => {
                let bound = |key: Key| key.number().expect("numeric index bound");
                let (lo, hi) = (lo.map(bound), hi.map(bound));
                if !empty(&lo, &hi) {
                    // Only indexes used for range lookups pay for an ordered copy of the keys.
                    let keys = self
                        .ordered
                        .get_or_init(|| self.numbers.keys().copied().collect());
                    slots.extend(keys.range((lo, hi)).map(|number| self.numbers[number]));
                }
            }
            Query::Range(mut lo, mut hi) => {
                let keys = self
                    .sorted
                    .get_or_init(|| self.groups.keys().cloned().collect());
                if matches!(keys.first(), Some(Key::Numbers(_))) {
                    lo = lo.map(Key::pack);
                    hi = hi.map(Key::pack);
                }
                if !empty(&lo, &hi) {
                    for key in keys.range((lo, hi)) {
                        slots.extend_from_slice(&self.groups[key]);
                    }
                }
            }
        }
        Ok(slots)
    }
}

fn empty<K: Ord>(lo: &Bound<K>, hi: &Bound<K>) -> bool {
    match (lo, hi) {
        (Unbounded, _) | (_, Unbounded) => false,
        (Included(a), Included(b)) => a > b,
        (Included(a) | Excluded(a), Included(b) | Excluded(b)) => a >= b,
    }
}
