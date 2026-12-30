use spacetimedb::rt::registry::CallError;
use spacetimedb::native::{abi, rules, Changes, Context, Module, Row, Scan, Table};
use spacetimedb_lib::db::raw_def::{v10::RawModuleDefV10Builder, v9::btree};
use spacetimedb_lib::{bsatn, AlgebraicType as Ty, ProductType, RawModuleDef, ScheduleAt, Timestamp};

#[unsafe(no_mangle)]
pub extern "C" fn lyracore_rules() -> *const abi::Header {
    static RULES: abi::Rules = rules::<Sample>();
    &RULES.header
}

const REDUCERS: &[&str] = &[
    "arm",
    "bad_delta",
    "bad_finish",
    "conflict",
    "empty",
    "exercise",
    "fail",
    "fire",
    "notice",
    "panic",
    "put",
    "verify",
];
const KEY: u64 = 7;

fn schema() -> RawModuleDef {
    let mut def = RawModuleDefV10Builder::new();
    let row = [("id", Ty::U64), ("value", Ty::U32)];
    def.build_table_with_new_type("saved", row.clone(), false)
        .with_auto_inc_primary_key(0u16)
        .with_index(btree(0u16), "saved_key", "id")
        .finish();
    def.build_table_with_new_type("volatile_live", row, false)
        .with_primary_key(0u16)
        .with_unique_constraint(0u16)
        .with_index(btree(0u16), "live_key", "id")
        .finish();
    let timer = def
        .build_table_with_new_type(
            "volatile_alarm",
            [("id", Ty::U64), ("at", ScheduleAt::get_type())],
            true,
        )
        .with_auto_inc_primary_key(0u16)
        .with_index(btree(0u16), "alarm_key", "id")
        .finish();
    def.build_table_with_new_type("volatile_notice", [("value", Ty::U32)], false)
        .with_event(true)
        .finish();
    def.add_schedule("volatile_alarm", 1u16, "fire");
    for &name in REDUCERS {
        let params = match name {
            "fire" => ProductType::from([("alarm", Ty::Ref(timer))]),
            "put" | "verify" => ProductType::from([("value", Ty::U32)]),
            _ => ProductType::unit(),
        };
        def.add_reducer(name, params);
    }
    RawModuleDef::V10(def.finish())
}

#[derive(Clone, Copy, Default)]
struct Live {
    value: Option<u32>,
    alarm: Option<(u64, ScheduleAt)>,
}

struct Sample {
    saved: Table,
    key: u32,
    live: Table,
    alarm: Table,
    event: Table,
    rows: Live,
    before: Option<Live>,
    events: Vec<u32>,
    bad_delta: bool,
    bad_finish: bool,
}

fn id(bindings: &[abi::Binding], name: &str) -> Result<u32, abi::Status> {
    bindings
        .iter()
        .find(|b| unsafe { b.name.get() } == name.as_bytes())
        .map(|b| b.id)
        .ok_or(abi::FAILURE)
}

fn point(index: u32) -> Scan<'static> {
    const BYTES: [u8; 8] = KEY.to_le_bytes();
    Scan::Point { index, key: &BYTES }
}

fn read_page(row: Row<'_>) -> Result<u32, abi::Status> {
    let Row::Page { bytes, offsets } = row else {
        return Err(abi::FAILURE);
    };
    let offset = offsets[1] as usize;
    Ok(u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()))
}

impl Sample {
    fn begin(&mut self) {
        self.before.get_or_insert(self.rows);
    }

    fn read(&self, ctx: &mut Context<'_>) -> Option<u32> {
        ctx.scan(self.saved, point(self.key), true, read_page).unwrap().pop()
    }

    fn put(&mut self, ctx: &mut Context<'_>, value: u32) {
        self.begin();
        self.rows.value = Some(value);
        self.events.push(value);
        let op = if self.read(ctx).is_some() {
            abi::UPDATE
        } else {
            abi::INSERT
        };
        ctx.edit(self.saved, op, point(self.key), &bsatn::to_vec(&(KEY, value)).unwrap())
            .unwrap();
        assert_eq!(self.read(ctx), Some(value));
    }

    fn arm(&mut self, ctx: &Context<'_>) {
        self.begin();
        let key = ctx.next(self.alarm, 0).unwrap().try_into().unwrap();
        let at = Timestamp::from_micros_since_unix_epoch(ctx.time().unwrap());
        self.rows.alarm = Some((key, ScheduleAt::Time(at)));
    }

    fn exercise(&self, ctx: &mut Context<'_>) {
        ctx.log(2, "saved callbacks").unwrap();
        assert_eq!(ctx.sender().unwrap(), [9; 32]);
        let row = bsatn::to_vec(&(0u64, 12u32)).unwrap();
        let (_, generated) = ctx.edit(self.saved, abi::INSERT, Scan::All, &row).unwrap();
        let key = u64::from_le_bytes(generated.try_into().unwrap());
        assert_ne!(key, 0);
        assert_eq!(ctx.count(self.saved).unwrap(), 1);
        let rows = ctx
            .scan(self.saved, Scan::All, false, |row| match row {
                Row::Bsatn(bytes) => Ok(bytes.to_vec()),
                _ => Err(abi::FAILURE),
            })
            .unwrap();
        let lower = bsatn::to_vec(&std::ops::Bound::Included(key)).unwrap();
        let upper = bsatn::to_vec(&std::ops::Bound::Excluded(key + 1)).unwrap();
        let range = Scan::Range {
            index: self.key,
            prefix: &[],
            columns: 0,
            lower: &lower,
            upper: &upper,
        };
        assert_eq!(ctx.scan(self.saved, range, true, read_page).unwrap(), [12]);
        assert_eq!(rows, [bsatn::to_vec(&(key, 12u32)).unwrap()]);
        assert_eq!(ctx.edit(self.saved, abi::DELETE, Scan::All, &rows[0]).unwrap().0, 1);
        ctx.edit(self.saved, abi::INSERT, Scan::All, &rows[0]).unwrap();
        assert_eq!(ctx.edit(self.saved, abi::DELETE_SCAN, range, &[]).unwrap().0, 1);
        ctx.edit(self.saved, abi::INSERT, Scan::All, &rows[0]).unwrap();
        assert_eq!(ctx.edit(self.saved, abi::CLEAR, Scan::All, &[]).unwrap().0, 1);
        assert_eq!(ctx.count(self.saved).unwrap(), 0);
    }
}

impl Module for Sample {
    fn describe() -> RawModuleDef {
        schema()
    }

    fn open(_: [u8; 32], tables: &[abi::Binding], indexes: &[abi::Binding]) -> Result<Self, abi::Status> {
        Ok(Self {
            saved: Table(id(tables, "saved")?),
            key: id(indexes, "saved_id_idx_btree")?,
            live: Table(id(tables, "volatile_live")?),
            alarm: Table(id(tables, "volatile_alarm")?),
            event: Table(id(tables, "volatile_notice")?),
            rows: Live::default(),
            before: None,
            events: Vec::new(),
            bad_delta: false,
            bad_finish: false,
        })
    }

    fn call(&mut self, ctx: &mut Context<'_>, id: u32, args: &[u8]) -> Result<Option<Vec<u8>>, CallError> {
        self.begin();
        match REDUCERS[id as usize] {
            "put" => self.put(ctx, bsatn::from_slice(args).unwrap()),
            "verify" => {
                let value = bsatn::from_slice(args).unwrap();
                assert_eq!(self.rows.value, Some(value));
                assert_eq!(self.read(ctx), Some(value));
            }
            "exercise" => self.exercise(ctx),
            "empty" => {
                assert!(self.rows.value.is_none() && self.rows.alarm.is_none());
            }
            "arm" => self.arm(ctx),
            "notice" => self.events.push(63),
            "bad_finish" => {
                self.put(ctx, 89);
                self.bad_finish = true;
            }
            "fire" => {
                assert_eq!(ctx.sender().unwrap(), [0; 32]);
                assert_eq!(Some(bsatn::from_slice(args).unwrap()), self.rows.alarm);
                self.put(ctx, self.rows.value.unwrap_or_default() + 1);
            }
            failure => {
                self.put(ctx, 77);
                self.arm(ctx);
                match failure {
                    "bad_delta" => self.bad_delta = true,
                    "fail" => return Err(CallError::User("refused".into())),
                    "panic" => panic!("fixture panic"),
                    "conflict" => {
                        let duplicate = bsatn::to_vec(&(KEY, 99u32)).unwrap();
                        assert_eq!(
                            ctx.edit(self.saved, abi::INSERT, Scan::All, &duplicate),
                            Err(abi::UNIQUE)
                        );
                        return Err(CallError::User("duplicate key".into()));
                    }
                    _ => unreachable!(),
                }
            }
        }
        Ok(None)
    }

    fn prepare(&mut self, changes: &Changes) -> Result<(), abi::Status> {
        let old = self.before.unwrap_or(self.rows);
        if self.rows.value != old.value {
            let row = |value: u32| bsatn::to_vec(&(KEY, value)).unwrap();
            send(changes, self.live, old.value.map(row), self.rows.value.map(row))?;
        }
        if self.rows.alarm != old.alarm {
            let row = |row: (u64, ScheduleAt)| bsatn::to_vec(&row).unwrap();
            send(changes, self.alarm, old.alarm.map(row), self.rows.alarm.map(row))?;
        }
        let mut events: Vec<_> = self.events.iter().map(|value| value.to_le_bytes().to_vec()).collect();
        if self.bad_delta {
            events.push(Vec::new());
        }
        let changed = abi::Changed {
            table: self.event.0,
            rows: 0,
            added: events.len() as u64,
            removed: 0,
        };
        if !events.is_empty() && changes.table(changed)? {
            for row in &events {
                changes.emit(self.event, abi::EVENT, row)?;
            }
            assert!(!self.bad_delta, "the Host took wrong bytes");
        }
        Ok(())
    }

    fn finish(&mut self) {
        assert!(!self.bad_finish, "finish panic");
        self.before = None;
        self.events.clear();
        self.bad_delta = false;
    }

    fn undo(&mut self) {
        if let Some(old) = self.before.take() {
            self.rows = old;
        }
        self.events.clear();
        self.bad_delta = false;
    }

    fn scan(
        &self,
        scan: &abi::Scan,
        visit: &mut dyn FnMut(&[u8]) -> Result<(), abi::Status>,
    ) -> Result<(), abi::Status> {
        let matches = |id: u64| {
            scan.kind == abi::ALL || (scan.kind == abi::POINT && unsafe { scan.key.get() } == id.to_le_bytes())
        };
        match Table(scan.table) {
            table if table == self.live => {
                if let Some(value) = self.rows.value.filter(|_| matches(KEY)) {
                    visit(&bsatn::to_vec(&(KEY, value)).unwrap())?;
                }
            }
            table if table == self.alarm => {
                if let Some(row) = self.rows.alarm.filter(|row| matches(row.0)) {
                    visit(&bsatn::to_vec(&row).unwrap())?;
                }
            }
            table if table == self.event => (),
            _ => return Err(abi::FAILURE),
        }
        Ok(())
    }

    fn edit(&mut self, kind: u32, scan: &abi::Scan, row: &[u8]) -> Result<(u64, Vec<u8>), abi::Status> {
        if Table(scan.table) != self.alarm || kind != abi::DELETE {
            return Err(abi::FAILURE);
        }
        self.begin();
        if self.rows.alarm != Some(bsatn::from_slice(row).unwrap()) {
            return Ok((0, Vec::new()));
        }
        self.rows.alarm = None;
        Ok((1, Vec::new()))
    }

    fn count(&self, table: Table) -> Result<u64, abi::Status> {
        if table == self.event {
            Ok(0)
        } else if table == self.live {
            Ok(self.rows.value.is_some().into())
        } else if table == self.alarm {
            Ok(self.rows.alarm.is_some().into())
        } else {
            Err(abi::FAILURE)
        }
    }
}

/// Tells the Host about the change of a table with at most one row.
fn send(changes: &Changes, table: Table, before: Option<Vec<u8>>, after: Option<Vec<u8>>) -> Result<(), abi::Status> {
    let changed = abi::Changed {
        table: table.0,
        rows: after.is_some().into(),
        added: after.is_some().into(),
        removed: before.is_some().into(),
    };
    if changes.table(changed)? {
        if let Some(row) = before {
            changes.emit(table, abi::REMOVED, &row)?;
        }
        if let Some(row) = after {
            changes.emit(table, abi::ADDED, &row)?;
        }
    }
    Ok(())
}
