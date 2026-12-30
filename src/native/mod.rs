mod context;
mod durable;
pub(crate) mod handles;
mod held;
pub mod live;
mod world;

pub use context::{Context, Module, rules};
pub use durable::{Row, Scan, Table};
pub use handles::{datastore_clear, index_id, table_id, table_id_from_name, tables_read, writes};
pub use lyracore_rules_abi as abi;
pub(crate) use world::log;
pub use world::{RULES, drop_watchers, ended_calls, outside_write, slot, watchers};

fn catch(f: impl FnOnce() -> abi::Status) -> abi::Status {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|payload| {
        std::mem::forget(payload);
        abi::PANIC
    })
}

fn check(status: abi::Status) -> Result<(), abi::Status> {
    if status == abi::OK {
        Ok(())
    } else {
        Err(status)
    }
}
