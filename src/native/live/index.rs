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
type Entry<R> = (Slot, Rc<R>);

enum Posting<R> {
    One(Entry<R>),
    Many(Rc<Vec<Entry<R>>>),
}

impl<R> Posting<R> {
    fn entries(&self) -> &[Entry<R>] {
        match self {
            Self::One(e) => std::slice::from_ref(e),
            Self::Many(rows) => rows,
        }
    }

    fn add(&mut self, entry: Entry<R>, hint: &mut u16) {
        match self {
            Self::One(old) => {
                let mut both = vec![old.clone(), entry];
                *hint = u16::from(both[0].0 < both[1].0);
                if *hint == 0 {
                    both.swap(0, 1);
                }
                *self = Self::Many(Rc::new(both));
            }
            Self::Many(rows) => {
                let rows = Rc::make_mut(rows);
                let i = rows.partition_point(|e| e.0 < entry.0);
                *hint = i as u16;
                rows.insert(i, entry);
            }
        }
    }

    fn replace(&mut self, slot: Slot, row: &Rc<R>, hint: &mut u16) {
        let old = match self {
            Self::One(old) => old,
            Self::Many(rows) => {
                let mut i = usize::from(*hint);
                if rows.get(i).is_none_or(|e| e.0 != slot) {
                    i = rows.binary_search_by_key(&slot, |e| e.0).unwrap();
                    *hint = i as u16;
                }
                &mut Rc::make_mut(rows)[i]
            }
        };
        old.1 = row.clone();
    }

    fn remove(&mut self, slot: Slot) -> bool {
        match self {
            Self::One(e) => {
                debug_assert_eq!(e.0, slot);
                true
            }
            Self::Many(rows) => {
                let rows = Rc::make_mut(rows);
                let i = rows.binary_search_by_key(&slot, |e| e.0).unwrap();
                rows.remove(i);
                if rows.len() == 1 {
                    *self = Self::One(rows.pop().unwrap());
                }
                false
            }
        }
    }
}

/// A point scan retains one posting. Writers detach only the postings still in use.
pub struct Scan<R> {
    groups: SmallVec<[Posting<R>; 4]>,
    group: usize,
    offset: usize,
    remaining: usize,
}

impl<R> Scan<R> {
    pub(super) fn new() -> Self {
        Self {
            groups: SmallVec::new(),
            group: 0,
            offset: 0,
            remaining: 0,
        }
    }

    pub(super) fn single(&mut self, entry: Entry<R>) {
        self.groups.push(Posting::One(entry));
        self.remaining += 1;
    }

    fn push(&mut self, posting: &Posting<R>) {
        match posting {
            Posting::One(e) => self.single(e.clone()),
            Posting::Many(rows) => {
                self.remaining += rows.len();
                self.groups.push(Posting::Many(rows.clone()));
            }
        }
    }

    pub(super) fn partition(self, first: impl Fn(Slot) -> bool) -> Self {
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

    pub(super) fn entries(&self) -> impl Iterator<Item = &Entry<R>> {
        self.groups.iter().flat_map(Posting::entries)
    }
}

impl<R> Iterator for Scan<R> {
    type Item = Rc<R>;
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

impl<R> ExactSizeIterator for Scan<R> {}

pub(super) struct Index<R> {
    pub unique: bool,
    ranged: bool,
    numbers: FxHashMap<u64, Entry<R>>,
    ordered: OnceCell<BTreeSet<u64>>,
    postings: FxHashMap<Key, Posting<R>>,
    sorted: OnceCell<BTreeSet<Key>>,
}

impl<R> Index<R> {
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
        }
    }

    pub fn distinct(&self) -> usize {
        self.numbers.len() + self.postings.len()
    }

    #[inline]
    pub fn find(&self, key: &Key) -> Option<&Entry<R>> {
        if self.unique
            && let Some(id) = key.number()
        {
            self.numbers.get(&id)
        } else {
            self.postings.get(key)?.entries().first()
        }
    }

    pub fn insert(&mut self, key: Key, slot: Slot, row: &Rc<R>, hint: &mut u16) {
        if self.unique
            && let Some(id) = key.number()
        {
            self.numbers.insert(id, (slot, row.clone()));
            if let Some(keys) = self.ordered.get_mut() {
                keys.insert(id);
            }
        } else {
            if let Some(keys) = self.sorted.get_mut() {
                keys.insert(key.clone());
            }
            self.postings
                .entry(key)
                .and_modify(|p| p.add((slot, row.clone()), hint))
                .or_insert_with(|| Posting::One((slot, row.clone())));
        }
    }

    pub fn remove(&mut self, key: &Key, slot: Slot) {
        if self.unique
            && let Some(id) = key.number()
        {
            self.numbers.remove(&id);
            if let Some(keys) = self.ordered.get_mut() {
                keys.remove(&id);
            }
        } else if self.postings.get_mut(key).unwrap().remove(slot) {
            self.postings.remove(key);
            if let Some(keys) = self.sorted.get_mut() {
                keys.remove(key);
            }
        }
    }

    pub fn replace(&mut self, key: &Key, slot: Slot, row: &Rc<R>, hint: &mut u16) {
        if self.unique
            && let Some(id) = key.number()
        {
            self.numbers.get_mut(&id).unwrap().1 = row.clone();
        } else {
            self.postings.get_mut(key).unwrap().replace(slot, row, hint);
        }
    }

    pub fn clear(&mut self) {
        self.ordered.take();
        self.numbers.clear();
        self.sorted.take();
        self.postings.clear();
    }

    pub fn scan(&self, query: Query) -> Result<Scan<R>, Errno> {
        let mut rows = Scan::new();
        match query {
            Query::Point(key) if self.unique => {
                if let Some(e) = self.find(&key) {
                    rows.single(e.clone());
                }
            }
            Query::Point(key) => {
                if let Some(p) = self.postings.get(&key) {
                    rows.push(p);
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
                        rows.push(&self.postings[key]);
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
