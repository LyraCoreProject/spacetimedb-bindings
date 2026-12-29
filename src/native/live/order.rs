use super::index::Slot;

pub(super) const EMPTY: usize = usize::MAX;

/// Row slots stay stable for indexes and undo. The engine scans each table in
/// physical order, reusing the most recently freed position on insert.
#[derive(Default)]
pub(super) struct Order {
    slots: Vec<Slot>,
    free: Vec<usize>,
}

impl Order {
    pub fn reserve(&mut self, n: usize) {
        self.slots.reserve(n);
        self.free.reserve(n);
    }

    pub fn at(&self, pos: usize) -> Slot {
        self.slots[pos]
    }

    pub fn rows(&self) -> impl Iterator<Item = Slot> + '_ {
        self.slots.iter().copied().filter(|&slot| slot != EMPTY)
    }

    pub fn insert(&mut self, slot: Slot) -> usize {
        if let Some(pos) = self.free.pop() {
            self.slots[pos] = slot;
            pos
        } else {
            self.slots.push(slot);
            self.slots.len() - 1
        }
    }

    pub fn delete(&mut self, pos: usize) {
        self.slots[pos] = EMPTY;
        self.free.push(pos);
    }

    /// The committed delete bitmap is visited in ascending row order.
    pub fn delete_all(&mut self, positions: impl Iterator<Item = usize>) {
        let first = self.free.len();
        for pos in positions {
            self.delete(pos);
        }
        self.free[first..].sort_unstable();
    }

    pub fn clear(&mut self) {
        self.slots.clear();
        self.free.clear();
    }
}
