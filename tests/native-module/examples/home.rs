//! Rules with a live table whose facts live in a `Home`, for the tests of the Native Host.
use spacetimedb::native::live::{Home, HomeTable};
use spacetimedb::{Errno, ReducerContext, Table, reducer, table};
use std::collections::BTreeMap;

#[unsafe(no_mangle)]
pub extern "C" fn lyracore_rules() -> *const spacetimedb::native::abi::Header {
    &spacetimedb::native::RULES.header
}

const KEY: u64 = 7;
const PANICS_IN_CHANGES: u32 = 13;
const PANICS_IN_ALL: u32 = 14;

#[table(accessor = saved, name = "saved")]
struct Saved {
    #[primary_key]
    id: u64,
    value: u32,
}

#[table(accessor = fact, name = "volatile_fact", home = Facts)]
struct Fact {
    #[primary_key]
    id: u64,
    value: u32,
}

/// The value of each id, and what this call changed: the id and its value before.
#[derive(Default)]
struct Facts {
    values: BTreeMap<u64, u32>,
    journal: Vec<(u64, Option<u32>)>,
}

impl Facts {
    fn set(&mut self, id: u64, value: Option<u32>) {
        let before = match value {
            Some(value) => self.values.insert(id, value),
            None => self.values.remove(&id),
        };
        self.journal.push((id, before));
    }
}

impl Home for Facts {
    type Row = Fact;

    fn all(&self, each: &mut dyn FnMut(&Fact)) {
        for (&id, &value) in &self.values {
            assert_ne!(value, PANICS_IN_ALL);
            each(&Fact { id, value });
        }
    }

    fn write(&mut self, before: Option<&Fact>, after: Option<&Fact>) -> Result<(), Errno> {
        if let Some(fact) = before {
            self.set(fact.id, None);
        }
        if let Some(fact) = after {
            if self.values.contains_key(&fact.id) {
                return Err(Errno::UNIQUE_ALREADY_EXISTS);
            }
            self.set(fact.id, Some(fact.value));
        }
        Ok(())
    }

    fn changes(&self, each: &mut dyn FnMut(Option<&Fact>, Option<&Fact>)) {
        for (i, &(id, before)) in self.journal.iter().enumerate() {
            let after = self.values.get(&id).copied();
            assert_ne!(after, Some(PANICS_IN_CHANGES));
            let first = self.journal[..i].iter().all(|earlier| earlier.0 != id);
            if first && before != after {
                let row = |value: Option<u32>| value.map(|value| Fact { id, value });
                each(row(before).as_ref(), row(after).as_ref());
            }
        }
    }

    fn end(&mut self, commit: bool) {
        while let Some((id, value)) = self.journal.pop() {
            match value {
                _ if commit => (),
                Some(value) => drop(self.values.insert(id, value)),
                None => drop(self.values.remove(&id)),
            }
        }
    }
}

#[reducer]
fn put(ctx: &ReducerContext, value: u32) {
    ctx.db.fact().home_mut(|facts| facts.set(KEY, Some(value)));
    ctx.db.saved().id().insert_or_update(Saved { id: KEY, value });
}

#[reducer]
fn clear(ctx: &ReducerContext) {
    let facts = ctx.db.fact();
    assert_eq!(facts.count(), facts.clear());
}

#[reducer]
fn fail(ctx: &ReducerContext) -> Result<(), String> {
    put(ctx, 99);
    Err("refused".into())
}
