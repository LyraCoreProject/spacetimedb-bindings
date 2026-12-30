#![cfg(not(target_arch = "wasm32"))]

use spacetimedb::{ReducerContext, ScheduleAt, rt};

#[spacetimedb::table(accessor = alarm, scheduled(tick))]
struct Alarm {
    #[primary_key]
    #[auto_inc]
    scheduled_id: u64,
    scheduled_at: ScheduleAt,
}

// A well-typed schedule whose reducer lacks its preinit entry.
fn tick(_: &ReducerContext, _: Alarm) {}

#[allow(non_camel_case_types)]
struct tick {}

impl rt::ExplicitNames for tick {}
impl rt::FnInfo for tick {
    type FnKind = rt::FnKindReducer;
    type Invoke = rt::ReducerFn;
    const NAME: &'static str = "tick";
    const ARG_NAMES: &'static [Option<&'static str>] = &[None, None];
    const INVOKE: Self::Invoke = |ctx, bytes| rt::invoke_reducer(tick, ctx, bytes);
}

#[test]
fn missing_schedule_target() {
    assert_eq!(
        rt::registry::Registry::load().err(),
        Some("schedule alarm references missing reducer tick")
    );
}
