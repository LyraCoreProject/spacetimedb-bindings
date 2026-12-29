mod context;
mod durable;
pub mod live;

pub use context::{rules, Context, Module};
pub use durable::{Row, Scan, Table};
pub use lyracore_rules_abi as abi;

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
