use super::{Args, DESCRIBERS, ModuleBuilder, Reducer, ReducerContext, SerDeArgs};
use crate::native::live::Kind;
use convert_case::{Case, Casing};
pub use inventory::submit;
use spacetimedb_lib::db::raw_def::v9::RawIndexAlgorithm;
use spacetimedb_lib::db::raw_def::v10::{
    CaseConversionPolicy, ExplicitNameEntry, RawModuleDefV10, RawModuleDefV10Section,
    RawTableDefV10,
};
use spacetimedb_lib::{AlgebraicType, RawModuleDef, bsatn};
use spacetimedb_primitives::ColId;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

type Call = fn(&ReducerContext, &[u8]) -> Result<(), CallError>;

#[doc(hidden)]
pub enum Item {
    Schema,
    Reducer(&'static str, Call),
    Table(&'static Kind),
}

impl Item {
    pub const fn table<T: crate::Table>() -> Self {
        Self::Table(Kind::of::<T>())
    }
}

#[doc(hidden)]
pub struct Registration {
    pub key: &'static str,
    pub register: extern "C" fn(),
    pub item: Item,
}

inventory::collect!(Registration);

#[derive(Debug, PartialEq, Eq)]
pub enum CallError {
    UnknownReducer(usize),
    InvalidArguments(String),
    User(Box<str>),
}

#[doc(hidden)]
pub fn invoke<'a, A: Args<'a>>(
    reducer: impl Reducer<'a, A>,
    ctx: &ReducerContext,
    mut bytes: &'a [u8],
) -> Result<(), CallError> {
    let SerDeArgs(args) = bsatn::from_reader(&mut bytes)
        .map_err(|error| CallError::InvalidArguments(error.to_string()))?;
    if !bytes.is_empty() {
        return Err(CallError::InvalidArguments(format!(
            "{} trailing bytes",
            bytes.len()
        )));
    }
    reducer.invoke(ctx, args).map_err(CallError::User)
}

pub struct TableRegistration {
    pub source_name: &'static str,
    pub stored_name: String,
    /// Stored names in TableInternal::INDEXES order.
    pub stored_indexes: Vec<String>,
    pub live: bool,
    pub kind: &'static Kind,
}

pub struct Registry {
    schema: RawModuleDefV10,
    bytes: Vec<u8>,
    tables: Vec<TableRegistration>,
    calls: Vec<Call>,
}

impl Registry {
    pub fn load() -> Result<&'static Self, &'static str> {
        static REGISTRY: OnceLock<Result<Registry, String>> = OnceLock::new();
        REGISTRY
            .get_or_init(|| Self::build(inventory::iter::<Registration>.into_iter().collect()))
            .as_ref()
            .map_err(String::as_str)
    }

    pub fn schema(&self) -> &RawModuleDefV10 {
        &self.schema
    }

    pub fn describe(&self) -> &[u8] {
        &self.bytes
    }

    pub fn tables(&self) -> &[TableRegistration] {
        &self.tables
    }

    pub fn call(&self, id: usize, ctx: &ReducerContext, args: &[u8]) -> Result<(), CallError> {
        let call = self.calls.get(id).ok_or(CallError::UnknownReducer(id))?;
        call(ctx, args)
    }

    fn build(mut entries: Vec<&Registration>) -> Result<Self, String> {
        entries.sort_unstable_by_key(|entry| entry.key);
        for pair in entries.windows(2) {
            if pair[0].key == pair[1].key {
                return Err(format!("duplicate registration {}", pair[0].key));
            }
        }

        // Test-utils may already have queued its own descriptors before main.
        let start = DESCRIBERS.lock().unwrap().len();
        for entry in &entries {
            (entry.register)();
        }
        let descriptors = DESCRIBERS.lock().unwrap().split_off(start);
        if descriptors.len() != entries.len() {
            return Err("missing Module describer".into());
        }
        let mut module = ModuleBuilder::default();
        for mut describe in descriptors {
            describe(&mut module);
        }
        let mut schema = module.inner.finish();
        link_callbacks(&mut schema, module.on_result_reducers)?;
        validate(&schema)?;
        let names = Names::new(&schema);
        let mut calls = Vec::new();
        let mut tables = Vec::new();
        let mut stored_tables = HashSet::new();
        let mut stored_indexes = HashSet::new();
        let mut stored_reducers = HashSet::new();
        let mut reducers = schema.reducers().into_iter().flatten();
        let mut definitions = schema.tables().into_iter().flatten();
        for entry in entries {
            match entry.item {
                Item::Schema => {}
                Item::Reducer(source, call) => {
                    let reducer = reducers
                        .next()
                        .ok_or_else(|| format!("unexpected reducer {source}"))?;
                    if reducer.source_name.as_ref() != source {
                        return Err(format!(
                            "missing function for reducer {}",
                            reducer.source_name
                        ));
                    }
                    let name = names.resolve(source, &names.functions);
                    if !stored_reducers.insert(name.clone()) {
                        return Err(format!("duplicate reducer {name}"));
                    }
                    calls.push(call);
                }
                Item::Table(kind) => {
                    let source_name = kind.name;
                    let table = definitions
                        .next()
                        .ok_or_else(|| format!("unexpected table {source_name}"))?;
                    if table.source_name.as_ref() != source_name {
                        return Err(format!("missing table handle for {}", table.source_name));
                    }
                    let stored_name = names.resolve(source_name, &names.tables);
                    if !stored_tables.insert(stored_name.clone()) {
                        return Err(format!("duplicate table {stored_name}"));
                    }
                    let indexes = names.indexes_for(&schema, table, &stored_name)?;
                    for index in &indexes {
                        if !stored_indexes.insert(index.clone()) {
                            return Err(format!("duplicate index {index}"));
                        }
                    }
                    tables.push(TableRegistration {
                        source_name,
                        stored_indexes: indexes,
                        live: table.is_event || stored_name.starts_with("volatile_"),
                        stored_name,
                        kind,
                    });
                }
            }
        }
        if let Some(reducer) = reducers.next() {
            return Err(format!(
                "missing function for reducer {}",
                reducer.source_name
            ));
        }
        if let Some(table) = definitions.next() {
            return Err(format!("missing table handle for {}", table.source_name));
        }
        let bytes =
            bsatn::to_vec(&RawModuleDef::V10(schema.clone())).map_err(|err| err.to_string())?;
        Ok(Self {
            schema,
            bytes,
            tables,
            calls,
        })
    }
}

fn link_callbacks(
    schema: &mut RawModuleDefV10,
    callbacks: Vec<(&str, &str)>,
) -> Result<(), String> {
    for (table, reducer) in callbacks {
        let outbox = schema
            .sections
            .iter_mut()
            .find_map(|section| match section {
                RawModuleDefV10Section::Outboxes(outboxes) => {
                    outboxes.iter_mut().find(|o| o.table_name.as_ref() == table)
                }
                _ => None,
            })
            .ok_or_else(|| {
                format!("on_result reducer {reducer} references missing outbox {table}")
            })?;
        if outbox
            .on_result_reducer
            .replace(reducer.to_string().into())
            .is_some()
        {
            return Err(format!("duplicate on_result reducer for {table}"));
        }
    }
    Ok(())
}

fn validate(schema: &RawModuleDefV10) -> Result<(), String> {
    if let Some(view) = schema.views().into_iter().flatten().next() {
        return Err(format!("unsupported view {}", view.source_name));
    }
    if let Some(procedure) = schema.procedures().into_iter().flatten().next() {
        return Err(format!("unsupported procedure {}", procedure.source_name));
    }
    if let Some(handler) = schema.http_handlers().into_iter().flatten().next() {
        return Err(format!("unsupported HTTP handler {}", handler.source_name));
    }
    let reducers: HashSet<_> = schema
        .reducers()
        .into_iter()
        .flatten()
        .map(|r| &r.source_name)
        .collect();
    for schedule in schema.schedules().into_iter().flatten() {
        if !reducers.contains(&schedule.function_name) {
            return Err(format!(
                "schedule {} references missing reducer {}",
                schedule.table_name, schedule.function_name
            ));
        }
    }
    let mut hooks = HashSet::new();
    for hook in schema.lifecycle_reducers().into_iter().flatten() {
        if !reducers.contains(&hook.function_name) {
            return Err(format!("missing lifecycle reducer {}", hook.function_name));
        }
        if !hooks.insert(hook.lifecycle_spec) {
            return Err(format!(
                "duplicate lifecycle reducer {:?}",
                hook.lifecycle_spec
            ));
        }
    }
    for outbox in schema.outboxes().into_iter().flatten() {
        if let Some(name) = &outbox.on_result_reducer
            && !reducers.contains(name)
        {
            return Err(format!("missing on_result reducer {name}"));
        }
    }
    Ok(())
}

struct Names {
    policy: CaseConversionPolicy,
    functions: HashMap<String, String>,
    tables: HashMap<String, String>,
    indexes: HashMap<String, String>,
}

impl Names {
    fn new(schema: &RawModuleDefV10) -> Self {
        let mut names = Self {
            policy: schema.case_conversion_policy(),
            tables: HashMap::new(),
            indexes: HashMap::new(),
            functions: HashMap::new(),
        };
        for entry in schema
            .explicit_names()
            .cloned()
            .unwrap_or_default()
            .into_entries()
        {
            let (map, name) = match entry {
                ExplicitNameEntry::Table(name) => (&mut names.tables, name),
                ExplicitNameEntry::Index(name) => (&mut names.indexes, name),
                ExplicitNameEntry::Function(name) => (&mut names.functions, name),
                _ => continue,
            };
            map.insert(
                name.source_name.to_string(),
                name.canonical_name.to_string(),
            );
        }
        names
    }

    fn resolve(&self, source: &str, overrides: &HashMap<String, String>) -> String {
        overrides
            .get(source)
            .cloned()
            .unwrap_or_else(|| self.convert(source))
    }

    fn convert(&self, source: &str) -> String {
        match self.policy {
            CaseConversionPolicy::SnakeCase => source.to_case(Case::Snake),
            _ => source.to_string(),
        }
    }

    fn indexes_for(
        &self,
        schema: &RawModuleDefV10,
        table: &RawTableDefV10,
        name: &str,
    ) -> Result<Vec<String>, String> {
        let Some(AlgebraicType::Product(row)) = schema
            .typespace()
            .and_then(|ts| ts.get(table.product_type_ref))
        else {
            return Err(format!("missing row type for {name}"));
        };
        let column_name = |col: ColId| {
            row.elements
                .get(col.0 as usize)
                .and_then(|element| element.name())
                .map(|field| self.convert(field))
                .ok_or_else(|| format!("missing column {} on {name}", col.0))
        };
        let mut indexes = Vec::new();
        for index in &table.indexes {
            if let Some(explicit) = index
                .source_name
                .as_deref()
                .and_then(|source| self.indexes.get(source))
            {
                indexes.push(explicit.clone());
                continue;
            }
            // V10 joins the resolved table and column names, then adds the algorithm suffix.
            let (kind, fields) = match &index.algorithm {
                RawIndexAlgorithm::BTree { columns } => (
                    "btree",
                    columns
                        .iter()
                        .map(column_name)
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                RawIndexAlgorithm::Hash { columns } => (
                    "hash",
                    columns
                        .iter()
                        .map(column_name)
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                RawIndexAlgorithm::Direct { column } => ("direct", vec![column_name(*column)?]),
                _ => return Err(format!("unknown index algorithm for {name}")),
            };
            indexes.push(format!("{name}_{}_idx_{kind}", fields.join("_")));
        }
        Ok(indexes)
    }
}
