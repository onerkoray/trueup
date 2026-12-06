//! # trueup-engine
//!
//! Orchestration: pairs tables, streams both sides in key order, merges,
//! compares, reports, and builds the synchronisation plan.

pub mod report;

use std::cmp::Ordering;
use std::collections::HashMap;
use std::time::Instant;

use futures_util::StreamExt;
use trueup_connect::{ConnectError, Connection, ExecReport, KeyRange, RowStream, validate_mysql_plan_table};
use trueup_core::normalize::coerce;
use trueup_core::row::{PairError, RowComparator};
use trueup_core::{Catalog, LogicalType, Profile, Table, TableName, Value};
use trueup_plan::{Endpoint, Plan, PlanColumn, PlanError, TablePlan, Update};
use trueup_sql::Dialect;

pub use report::{Report, TableReport, TableStatus};

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Connect(#[from] ConnectError),
    #[error(transparent)]
    Plan(#[from] PlanError),
    #[error(
        "{side} rows of {table} are not in trueup's key order ({prev} came before {next}). \
         The engine's collation or key type does not sort like a binary collation; \
         compare on a key with a binary-sortable type or report this as a bug."
    )]
    Order { table: String, side: &'static str, prev: String, next: String },
    #[error("plan targets {expected} but the connection is {actual}; pass --force to apply anyway")]
    TargetMismatch { expected: String, actual: String },
    #[error("no SQL dialect for engine {0}")]
    Dialect(String),
}

pub type Result<T, E = EngineError> = std::result::Result<T, E>;

/// Diff configuration.
#[derive(Clone, Debug)]
pub struct DiffOptions {
    pub profile: Profile,
    /// Tables to compare; empty means every table in the source.
    pub tables: Vec<TableName>,
    /// Key overrides per table (for tables without a primary key).
    pub keys: HashMap<TableName, Vec<String>>,
    /// Schemas to read; empty uses each connector's defaults.
    pub schemas: Vec<String>,
    /// Rows per category kept as examples in the report.
    pub sample: usize,
    /// Build a synchronisation plan.
    pub plan: bool,
    /// Stop collecting plan rows beyond this many changes (memory bound).
    pub max_plan_changes: usize,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            profile: Profile::default(),
            tables: vec![],
            keys: HashMap::new(),
            schemas: vec![],
            sample: 5,
            plan: false,
            max_plan_changes: 1_000_000,
        }
    }
}

/// Result of [`diff`].
#[derive(Debug)]
pub struct DiffOutcome {
    pub report: Report,
    pub plan: Option<Plan>,
}

fn endpoint(c: &Connection) -> Endpoint {
    Endpoint { engine: c.engine().to_owned(), display: c.display() }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn find<'a>(catalog: &'a Catalog, name: &TableName) -> Option<&'a Table> {
    catalog.find(name).or_else(|| catalog.find(&TableName { schema: None, name: name.name.clone() }))
}

/// Compares `source` with `target`.
pub async fn diff(source: &mut Connection, target: &mut Connection, opts: &DiffOptions) -> Result<DiffOutcome> {
    let started = Instant::now();
    let started_at = now();
    let source_catalog = source.catalog(&opts.schemas).await?;
    let target_catalog = target.catalog(&opts.schemas).await?;
    let mut report = Report {
        format: report::REPORT_FORMAT.to_owned(),
        started_at: started_at.clone(),
        source: endpoint(source),
        target: endpoint(target),
        profile: opts.profile.clone(),
        tables: vec![],
        totals: Default::default(),
        elapsed_ms: 0,
        notes: vec![],
    };

    let selected: Vec<&Table> = if opts.tables.is_empty() {
        source_catalog.tables.iter().collect()
    } else {
        let mut v = Vec::new();
        for name in &opts.tables {
            match find(&source_catalog, name) {
                Some(t) => v.push(t),
                None if find(&target_catalog, name).is_some() => {
                    report.tables.push(TableReport::new(name.to_string(), TableStatus::MissingInSource));
                }
                None => report
                    .tables
                    .push(TableReport::new(name.to_string(), TableStatus::Skipped("not found on either side".into()))),
            }
        }
        v
    };

    source.begin_snapshot().await?;
    if let Err(error) = target.begin_snapshot().await {
        let _ = source.end_snapshot().await;
        return Err(error.into());
    }
    let mut plan_budget = opts.max_plan_changes;
    let comparison: Result<_> = async {
        let mut plans = Vec::new();
        for s in selected {
            let Some(t) = find(&target_catalog, &s.name) else {
                report.tables.push(TableReport::new(s.name.to_string(), TableStatus::MissingInTarget));
                continue;
            };
            let key_override = opts
                .keys
                .get(&s.name)
                .or_else(|| opts.keys.get(&TableName::new(None, &s.name.name)))
                .map(Vec::as_slice);
            let cmp = match RowComparator::new(s, t, key_override, &opts.profile) {
                Ok(c) => c,
                Err(e @ (PairError::NoKey | PairError::MissingKeyColumn(_))) => {
                    report.tables.push(TableReport::new(s.name.to_string(), TableStatus::Skipped(e.to_string())));
                    continue;
                }
            };
            let (table_report, table_plan) = diff_table(source, target, s, t, &cmp, opts, &mut plan_budget).await?;
            report.tables.push(table_report);
            if let Some(tp) = table_plan {
                plans.push(tp);
            }
        }
        Ok(plans)
    }
    .await;
    let source_end = source.end_snapshot().await;
    let target_end = target.end_snapshot().await;
    let plans = comparison?;
    source_end?;
    target_end?;
    if opts.plan && opts.tables.is_empty() {
        for t in &target_catalog.tables {
            if find(&source_catalog, &t.name).is_none() {
                report.tables.push(TableReport::new(t.name.to_string(), TableStatus::MissingInSource));
            }
        }
    }

    if opts.plan && plan_budget == 0 {
        report.notes.push(format!(
            "plan truncated at {} changes (--max-plan-changes); re-run after applying",
            opts.max_plan_changes
        ));
    }
    let plan = if opts.plan {
        let plan = Plan::build(
            report.source.clone(),
            report.target.clone(),
            opts.profile.clone(),
            plans,
            &target_catalog,
            started_at,
        )?;
        if plan.tables.iter().any(|t| t.columns.iter().any(|c| c.identity_always) && !t.inserts.is_empty()) {
            report.notes.push(
                "the plan inserts explicit values into identity columns; advance their sequences after applying".into(),
            );
        }
        Some(plan)
    } else {
        None
    };
    report.elapsed_ms = started.elapsed().as_millis() as u64;
    report.finish();
    Ok(DiffOutcome { report, plan })
}

/// Reads one row and computes its normalised key, checking order.
async fn next_row(
    stream: &mut RowStream<'_>,
    cmp: &RowComparator,
    prev: &mut Option<Vec<Value>>,
    table: &TableName,
    side: &'static str,
) -> Result<Option<(Vec<Value>, Vec<Value>)>> {
    let Some(row) = stream.next().await.transpose()? else {
        return Ok(None);
    };
    let key = cmp.key(&row);
    if let Some(p) = prev.as_ref()
        && cmp.cmp_keys(p, &key) != Ordering::Less
    {
        return Err(EngineError::Order { table: table.to_string(), side, prev: fmt_key(p), next: fmt_key(&key) });
    }
    *prev = Some(key.clone());
    Ok(Some((row, key)))
}

fn fmt_key(k: &[Value]) -> String {
    let parts: Vec<String> = k.iter().map(ToString::to_string).collect();
    format!("({})", parts.join(", "))
}

/// Maps comparator columns to plan columns (generated columns excluded).
struct PlanShape {
    tp: TablePlan,
    /// comparator index → plan index
    map: Vec<Option<usize>>,
    target_types: Vec<LogicalType>,
}

impl PlanShape {
    fn new(target: &Table, cmp: &RowComparator) -> Self {
        let mut columns = Vec::new();
        let mut map = Vec::new();
        let mut target_types = Vec::new();
        for pair in cmp.columns() {
            match target.column(&pair.name) {
                Some(c) if !c.generated => {
                    map.push(Some(columns.len()));
                    target_types.push(c.logical);
                    columns.push(PlanColumn {
                        name: c.name.clone(),
                        type_name: c.type_name.clone(),
                        identity_always: c.identity_always,
                    });
                }
                _ => map.push(None),
            }
        }
        let tp = TablePlan::new(target.name.clone(), columns, cmp.key_len());
        Self { tp, map, target_types }
    }

    fn project(&self, raw: &[Value]) -> Vec<Value> {
        self.map.iter().zip(raw).filter_map(|(m, v)| m.map(|_| v.clone())).collect()
    }

    /// Source values converted to the target column types so literals cast
    /// cleanly (`'2024-01-01'` text from SQLite into a `timestamptz`).
    fn project_source(&self, raw: &[Value], profile: &Profile) -> Vec<Value> {
        self.project(raw)
            .into_iter()
            .zip(&self.target_types)
            .map(|(v, &t)| coerce(&v, t, profile).unwrap_or(v))
            .collect()
    }
}

async fn diff_table(
    source: &mut Connection,
    target: &mut Connection,
    s: &Table,
    t: &Table,
    cmp: &RowComparator,
    opts: &DiffOptions,
    plan_budget: &mut usize,
) -> Result<(TableReport, Option<TablePlan>)> {
    let started = Instant::now();
    let mut r = TableReport::new(s.name.to_string(), TableStatus::Compared);
    r.key = cmp.key_names();
    r.compared_columns = cmp.column_names();
    r.source_only_columns = cmp.source_only_columns.clone();
    r.target_only_columns = cmp.target_only_columns.clone();
    let names = cmp.column_names();
    let mut shape = opts.plan.then(|| PlanShape::new(t, cmp));
    let profile = &opts.profile;

    let mut column_changes = vec![0u64; names.len()];
    let mut coercion_failures = vec![0u64; names.len()];
    let mut ls = source.scan(s, &names, cmp.key_len(), &KeyRange::all()).await?;
    let mut rs = target.scan(t, &names, cmp.key_len(), &KeyRange::all()).await?;
    let (mut lp, mut rp) = (None, None);
    let mut left = next_row(&mut ls, cmp, &mut lp, &s.name, "source").await?;
    let mut right = next_row(&mut rs, cmp, &mut rp, &t.name, "target").await?;
    loop {
        let ord = match (&left, &right) {
            (None, None) => break,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some((_, a)), Some((_, b))) => cmp.cmp_keys(a, b),
        };
        match ord {
            Ordering::Less => {
                let (row, key) = left.take().unwrap_or_default();
                r.source_rows += 1;
                r.only_in_source += 1;
                if r.samples.only_in_source.len() < opts.sample {
                    r.samples.only_in_source.push(key);
                }
                if let Some(sh) = shape.as_mut().filter(|_| *plan_budget > 0) {
                    *plan_budget -= 1;
                    let row = sh.project_source(&row, profile);
                    sh.tp.inserts.push(row);
                }
                left = next_row(&mut ls, cmp, &mut lp, &s.name, "source").await?;
            }
            Ordering::Greater => {
                let (row, key) = right.take().unwrap_or_default();
                r.target_rows += 1;
                r.only_in_target += 1;
                if r.samples.only_in_target.len() < opts.sample {
                    r.samples.only_in_target.push(key);
                }
                if let Some(sh) = shape.as_mut().filter(|_| *plan_budget > 0) {
                    *plan_budget -= 1;
                    let row = sh.project(&row);
                    sh.tp.deletes.push(row);
                }
                right = next_row(&mut rs, cmp, &mut rp, &t.name, "target").await?;
            }
            Ordering::Equal => {
                let (lrow, key) = left.take().unwrap_or_default();
                let (rrow, _) = right.take().unwrap_or_default();
                r.source_rows += 1;
                r.target_rows += 1;
                match cmp.compare(&lrow, &rrow, &mut coercion_failures) {
                    trueup_core::RowOutcome::Equal => r.equal += 1,
                    trueup_core::RowOutcome::Changed(cols) => {
                        r.changed += 1;
                        for &c in &cols {
                            column_changes[c] += 1;
                        }
                        if r.samples.changed.len() < opts.sample {
                            r.samples.changed.push(report::ChangedRow {
                                key,
                                columns: cols
                                    .iter()
                                    .map(|&c| (names[c].clone(), lrow[c].clone(), rrow[c].clone()))
                                    .collect(),
                            });
                        }
                        if let Some(sh) = shape.as_mut().filter(|_| *plan_budget > 0) {
                            let old = sh.project(&rrow);
                            let src = sh.project_source(&lrow, profile);
                            let changed: Vec<usize> = cols.iter().filter_map(|&c| sh.map[c]).collect();
                            if !changed.is_empty() {
                                *plan_budget -= 1;
                                let mut new = old.clone();
                                for &c in &changed {
                                    new[c] = src[c].clone();
                                }
                                sh.tp.updates.push(Update { old, new, changed });
                            }
                        }
                    }
                }
                left = next_row(&mut ls, cmp, &mut lp, &s.name, "source").await?;
                right = next_row(&mut rs, cmp, &mut rp, &t.name, "target").await?;
            }
        }
    }
    drop(ls);
    drop(rs);
    r.column_changes = names.iter().cloned().zip(column_changes).filter(|(_, n)| *n > 0).collect();
    r.coercion_failures = names.iter().cloned().zip(coercion_failures).filter(|(_, n)| *n > 0).collect();
    r.elapsed_ms = started.elapsed().as_millis() as u64;
    if target.dialect() == Dialect::Mysql
        && let Some(shape) = &shape
        && !shape.tp.is_empty()
    {
        if cmp.key_names().iter().any(|key| t.column(key).is_some_and(|column| column.generated)) {
            return Err(ConnectError::Unsupported(format!(
                "MySQL/MariaDB plan key for {} cannot contain a generated column",
                t.name,
            ))
            .into());
        }
        validate_mysql_plan_table(&shape.tp, t)?;
    }
    Ok((r, shape.map(|s| s.tp)))
}

/// Apply options.
#[derive(Clone, Copy, Debug, Default)]
pub struct ApplyOptions {
    /// Apply even if the connection does not match the plan's target.
    pub force: bool,
}

/// Executes a plan against `target` in one transaction.
pub async fn apply(plan: &Plan, target: &mut Connection, opts: ApplyOptions) -> Result<ExecReport> {
    let actual = target.display();
    if !opts.force && (plan.target.engine != target.engine() || plan.target.display != actual) {
        return Err(EngineError::TargetMismatch { expected: plan.target.display.clone(), actual });
    }
    Ok(target.execute_plan(plan).await?)
}
