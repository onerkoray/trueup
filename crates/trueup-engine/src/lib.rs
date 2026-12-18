//! # trueup-engine
//!
//! Orchestration: pairs tables, streams both sides in key order, merges,
//! compares, reports, and builds the synchronisation plan.

pub mod attribution;
pub mod expect;
mod html;
pub mod report;

use std::cmp::Ordering;
use std::collections::HashMap;
// std::time::Instant panics in the browser; web-time is the same type natively.
use web_time::Instant;

use futures_util::StreamExt;
use trueup_connect::{ConnectError, Connection, ExecReport, FpColumn, KeyRange, RowStream, validate_mysql_plan_table};
use trueup_core::normalize::coerce;
use trueup_core::row::{PairError, RowComparator};
use trueup_core::{Catalog, LogicalType, Profile, Table, TableName, Value};
use trueup_plan::{Endpoint, Plan, PlanColumn, PlanError, TablePlan, Update};
use trueup_sql::Dialect;
use trueup_sql::fingerprint::{key_rangeable, supported as fingerprint_supported};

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
    /// How rows are compared.
    pub strategy: Strategy,
    /// `bisect`: stream a differing range once its larger side has at most
    /// this many rows.
    pub segment_rows: u64,
    /// `bisect`: how many sub-ranges a differing range is split into.
    pub fanout: u64,
    /// Report which column values concentrate the differences.
    pub attribution: bool,
    /// Parallel connection pairs (including the main pair). With several
    /// tables, whole tables are spread over the pairs; with one table under
    /// `bisect`, its segments are. Only engines that can share one snapshot
    /// between connections (PostgreSQL) get extra connections; others use
    /// one and compare sequentially.
    pub jobs: usize,
    /// After the comparison, wait this long and read every differing row
    /// again, outside the snapshot; rows that now agree were in flight.
    /// Incompatible with `plan` (the plan would hold rows that converged).
    pub recheck: Option<std::time::Duration>,
    /// Most differing rows per table kept for the recheck.
    pub recheck_max: usize,
    /// Break rows swapping unique values by parking one row of each cycle
    /// on a temporary value ([`trueup_plan::PlanOptions`]).
    pub park_unique_swaps: bool,
}

/// Comparison strategy (ARCHITECTURE.md §7).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Strategy {
    /// Bisect where every column can be fingerprinted, stream otherwise.
    #[default]
    Auto,
    /// Stream every row of both sides.
    Stream,
    /// Bisect; tables that cannot be bisected stream, with a note.
    Bisect,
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
            strategy: Strategy::Auto,
            segment_rows: 10_000,
            fanout: 32,
            jobs: 4,
            attribution: true,
            recheck: None,
            recheck_max: 100_000,
            park_unique_swaps: false,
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
    time::OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .expect("zero nanoseconds")
        .format(&time::format_description::well_known::Rfc3339)
        .expect("UTC clock in RFC 3339 range")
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
        generator: format!("trueup {}", env!("CARGO_PKG_VERSION")),
        started_at: started_at.clone(),
        source: endpoint(source),
        target: endpoint(target),
        profile: opts.profile.clone(),
        tables: vec![],
        totals: Default::default(),
        elapsed_ms: 0,
        notes: vec![],
        expectation: None,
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
    let mut parallel_note: Option<String> = None;
    // Report slots in selection order; tables to compare point into them.
    let mut slots: Vec<Option<TableReport>> = Vec::new();
    let mut jobs: Vec<(usize, &Table, &Table, RowComparator)> = Vec::new();
    for s in selected {
        let Some(t) = find(&target_catalog, &s.name) else {
            slots.push(Some(TableReport::new(s.name.to_string(), TableStatus::MissingInTarget)));
            continue;
        };
        match RowComparator::new(s, t, key_override(opts, &s.name), &opts.profile) {
            Ok(cmp) => {
                jobs.push((slots.len(), s, t, cmp));
                slots.push(None);
            }
            Err(e @ (PairError::NoKey | PairError::MissingKeyColumn(_))) => {
                slots.push(Some(TableReport::new(s.name.to_string(), TableStatus::Skipped(e.to_string()))));
            }
        }
    }
    let comparison: Result<_> = async {
        let mut workers = open_workers(source, target, opts, jobs.len()).await?;
        let mut plans = Vec::new();
        if workers.is_empty() || jobs.len() < 2 {
            for (slot, s, t, cmp) in &jobs {
                let (table_report, table_plan) =
                    diff_table(source, target, &mut workers, s, t, cmp, opts, &mut plan_budget).await?;
                slots[*slot] = Some(table_report);
                plans.extend(table_plan);
            }
            return Ok(plans);
        }
        // Parallel tables: every connection pair reads the same snapshot and
        // takes the next table from a shared queue.
        let lanes = workers.len() + 1;
        let next = std::sync::atomic::AtomicUsize::new(0);
        let lane_budget = opts.max_plan_changes.div_ceil(lanes);
        let pairs = std::iter::once((&mut *source, &mut *target)).chain(workers.iter_mut().map(|(a, b)| (a, b)));
        let jobs = &jobs;
        let next = &next;
        let runs = pairs.map(|(sc, tc)| async move {
            let mut done = Vec::new();
            let mut budget = lane_budget;
            let mut none: Workers = Vec::new();
            loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some((slot, s, t, cmp)) = jobs.get(i) else { break };
                let result = diff_table(sc, tc, &mut none, s, t, cmp, opts, &mut budget).await;
                let failed = result.is_err();
                done.push((*slot, result));
                if failed {
                    break;
                }
            }
            (done, budget)
        });
        let runs: Vec<_> = runs.collect();
        // On a multi-threaded runtime each lane gets its own OS thread, so
        // decoding and comparing rows use several cores; otherwise the lanes
        // interleave on this task.
        #[cfg(not(target_family = "wasm"))]
        let results = match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| {
                    std::thread::scope(|scope| {
                        let threads: Vec<_> = runs
                            .into_iter()
                            .map(|run| {
                                let handle = handle.clone();
                                scope.spawn(move || handle.block_on(run))
                            })
                            .collect();
                        threads.into_iter().map(|t| t.join().expect("table lane panicked")).collect::<Vec<_>>()
                    })
                })
            }
            _ => futures_util::future::join_all(runs).await,
        };
        #[cfg(target_family = "wasm")]
        let results = futures_util::future::join_all(runs).await;
        let mut exhausted = false;
        let mut first_error = None;
        let mut by_slot = Vec::new();
        for (done, budget) in results {
            exhausted |= opts.plan && budget == 0;
            for (slot, result) in done {
                match result {
                    Ok(pair) => by_slot.push((slot, pair)),
                    Err(e) => {
                        first_error.get_or_insert(e);
                    }
                }
            }
        }
        if let Some(e) = first_error {
            return Err(e);
        }
        by_slot.sort_by_key(|(slot, _)| *slot);
        for (slot, (table_report, table_plan)) in by_slot {
            slots[slot] = Some(table_report);
            plans.extend(table_plan);
        }
        if exhausted {
            plan_budget = 0;
        }
        parallel_note = Some(format!(
            "{} tables compared in parallel on {lanes} connection pairs sharing one snapshot",
            jobs.len()
        ));
        Ok(plans)
    }
    .await;
    report.tables.extend(slots.into_iter().flatten());
    if let Some(note) = parallel_note.take() {
        report.notes.push(note);
    }
    let source_end = source.end_snapshot().await;
    let target_end = target.end_snapshot().await;
    let plans = comparison?;
    source_end?;
    target_end?;
    if let Some(delay) = opts.recheck {
        tokio::time::sleep(delay).await;
        recheck(source, target, &source_catalog, &target_catalog, opts, &mut report).await?;
    }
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
        let built = Plan::build_with(
            report.source.clone(),
            report.target.clone(),
            opts.profile.clone(),
            plans,
            &target_catalog,
            started_at,
            trueup_plan::PlanOptions { park_unique_swaps: opts.park_unique_swaps },
        );
        let plan = match built {
            Ok(plan) => plan,
            // The diff is still valid; only the plan is impossible.
            Err(PlanError::RowCycle(why)) => {
                report.notes.push(format!("no plan written: no statement order can apply it ({why})"));
                report.elapsed_ms = started.elapsed().as_millis() as u64;
                report.finish();
                return Ok(DiffOutcome { report, plan: None });
            }
            Err(e) => return Err(e.into()),
        };
        if plan.parked > 0 {
            report.notes.push(format!(
                "{} unique swap(s) go through a temporary value: one row of each is parked first, \
                 which adds one update each",
                plan.parked
            ));
        }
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

fn key_override<'a>(opts: &'a DiffOptions, name: &TableName) -> Option<&'a [String]> {
    opts.keys.get(name).or_else(|| opts.keys.get(&TableName::new(None, &name.name))).map(Vec::as_slice)
}

/// Keys read again per query.
const RECHECK_BATCH: usize = 200;

/// Reads every remembered differing row again, in a fresh snapshot on each
/// side, and counts the rows that now agree.
async fn recheck(
    source: &mut Connection,
    target: &mut Connection,
    source_catalog: &Catalog,
    target_catalog: &Catalog,
    opts: &DiffOptions,
    report: &mut Report,
) -> Result<()> {
    source.begin_snapshot().await?;
    if let Err(error) = target.begin_snapshot().await {
        let _ = source.end_snapshot().await;
        return Err(error.into());
    }
    let result: Result<()> = async {
        for tr in &mut report.tables {
            let keys = std::mem::take(&mut tr.recheck_keys);
            let Some(rc) = tr.recheck.as_mut() else { continue };
            if keys.is_empty() {
                continue;
            }
            let Some(s) = source_catalog.tables.iter().find(|t| t.name.to_string() == tr.table) else { continue };
            let Some(t) = find(target_catalog, &s.name) else { continue };
            let Ok(cmp) = RowComparator::new(s, t, key_override(opts, &s.name), &opts.profile) else { continue };
            let names = cmp.column_names();
            for batch in keys.chunks(RECHECK_BATCH) {
                let range = KeyRange::keys(batch.to_vec());
                let target_range = align_range(&range, s, t, &cmp);
                let mut persisting = 0u64;
                {
                    let mut ls = source.scan(s, &names, cmp.key_len(), &range).await?;
                    let mut rs = target.scan(t, &names, cmp.key_len(), &target_range).await?;
                    let (mut lp, mut rp) = (None, None);
                    let mut left = next_row(&mut ls, &cmp, &mut lp, &s.name, "source").await?;
                    let mut right = next_row(&mut rs, &cmp, &mut rp, &t.name, "target").await?;
                    let mut ignored = vec![0u64; names.len()];
                    loop {
                        let ord = match (&left, &right) {
                            (None, None) => break,
                            (Some(_), None) => Ordering::Less,
                            (None, Some(_)) => Ordering::Greater,
                            (Some((_, a)), Some((_, b))) => cmp.cmp_keys(a, b),
                        };
                        match ord {
                            Ordering::Less => {
                                persisting += 1;
                                left = next_row(&mut ls, &cmp, &mut lp, &s.name, "source").await?;
                            }
                            Ordering::Greater => {
                                persisting += 1;
                                right = next_row(&mut rs, &cmp, &mut rp, &t.name, "target").await?;
                            }
                            Ordering::Equal => {
                                let (lrow, _) = left.take().unwrap_or_default();
                                let (rrow, _) = right.take().unwrap_or_default();
                                if !matches!(cmp.compare(&lrow, &rrow, &mut ignored), trueup_core::RowOutcome::Equal) {
                                    persisting += 1;
                                }
                                left = next_row(&mut ls, &cmp, &mut lp, &s.name, "source").await?;
                                right = next_row(&mut rs, &cmp, &mut rp, &t.name, "target").await?;
                            }
                        }
                    }
                }
                let checked = batch.len() as u64;
                rc.checked += checked;
                rc.persisting += persisting.min(checked);
                rc.converged += checked - persisting.min(checked);
            }
        }
        Ok(())
    }
    .await;
    let source_end = source.end_snapshot().await;
    let target_end = target.end_snapshot().await;
    result?;
    source_end?;
    target_end?;
    let converged: u64 = report.tables.iter().filter_map(|t| t.recheck).map(|r| r.converged).sum();
    if converged > 0 {
        report.notes.push(format!(
            "{converged} differing row(s) agreed when read again after {:.1} s: they were in flight (replication lag or concurrent writes) and are not counted as differences",
            opts.recheck.unwrap_or_default().as_secs_f64()
        ));
    }
    Ok(())
}

/// Opens `opts.jobs - 1` extra connection pairs on the snapshots already
/// open, where both engines can share a snapshot (otherwise none: running
/// MySQL/MariaDB or SQLite work on several connections would compare
/// different points in time).
async fn open_workers(
    source: &mut Connection,
    target: &mut Connection,
    opts: &DiffOptions,
    tables: usize,
) -> Result<Workers> {
    // Several tables: one pair per table at a time, whatever the strategy.
    // One table: extra pairs only help bisect.
    let extra = opts.jobs.saturating_sub(1).min(if tables > 1 { tables - 1 } else { usize::MAX });
    if extra == 0 || tables == 0 || (tables == 1 && opts.strategy == Strategy::Stream) {
        return Ok(Vec::new());
    }
    let sw = source.workers(extra).await?;
    if sw.is_empty() {
        return Ok(Vec::new());
    }
    let tw = target.workers(extra).await?;
    if tw.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sw.into_iter().zip(tw).collect())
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

/// Mutable state of one table's comparison, shared by every key range.
struct TableDiff<'a> {
    r: TableReport,
    names: Vec<String>,
    column_changes: Vec<u64>,
    coercion_failures: Vec<u64>,
    shape: Option<PlanShape>,
    tracker: Option<attribution::Tracker>,
    opts: &'a DiffOptions,
    /// `(target, source)` tables, to convert target keys for `--recheck`.
    target_to_source: Option<(Table, Table)>,
    recheck_overflow: u64,
}

impl TableDiff<'_> {
    /// Keeps a differing row's raw source-side key for `--recheck`.
    fn remember(&mut self, key: &[Value]) {
        if self.opts.recheck.is_none() {
            return;
        }
        if self.r.recheck_keys.len() < self.opts.recheck_max {
            self.r.recheck_keys.push(key.to_vec());
        } else {
            self.recheck_overflow += 1;
        }
    }

    fn only_in_source(&mut self, cmp: &RowComparator, row: Vec<Value>, key: Vec<Value>, plan_budget: &mut usize) {
        if let Some(tr) = self.tracker.as_mut() {
            tr.record(cmp, &row);
        }
        self.remember(&row[..cmp.key_len()]);
        let r = &mut self.r;
        r.source_rows += 1;
        r.only_in_source += 1;
        if r.samples.only_in_source.len() < self.opts.sample {
            r.samples.only_in_source.push(key);
        }
        if let Some(sh) = self.shape.as_mut().filter(|_| *plan_budget > 0) {
            *plan_budget -= 1;
            let row = sh.project_source(&row, &self.opts.profile);
            sh.tp.inserts.push(row);
        }
    }

    fn only_in_target(&mut self, cmp: &RowComparator, row: Vec<Value>, key: Vec<Value>, plan_budget: &mut usize) {
        if let Some(tr) = self.tracker.as_mut() {
            tr.record(cmp, &row);
        }
        if self.opts.recheck.is_some() {
            // Keys are kept in source terms; convert the target's.
            let key = self.target_to_source.as_ref().map_or_else(
                || row[..cmp.key_len()].to_vec(),
                |(t, s)| align_key(row[..cmp.key_len()].to_vec(), t, s, cmp),
            );
            self.remember(&key);
        }
        let r = &mut self.r;
        r.target_rows += 1;
        r.only_in_target += 1;
        if r.samples.only_in_target.len() < self.opts.sample {
            r.samples.only_in_target.push(key);
        }
        if let Some(sh) = self.shape.as_mut().filter(|_| *plan_budget > 0) {
            *plan_budget -= 1;
            let row = sh.project(&row);
            sh.tp.deletes.push(row);
        }
    }

    fn both(
        &mut self,
        cmp: &RowComparator,
        lrow: Vec<Value>,
        rrow: Vec<Value>,
        key: Vec<Value>,
        plan_budget: &mut usize,
    ) {
        let mut changed_key = None;
        let r = &mut self.r;
        r.source_rows += 1;
        r.target_rows += 1;
        match cmp.compare(&lrow, &rrow, &mut self.coercion_failures) {
            trueup_core::RowOutcome::Equal => r.equal += 1,
            trueup_core::RowOutcome::Changed(cols) => {
                if self.opts.recheck.is_some() {
                    changed_key = Some(lrow[..cmp.key_len()].to_vec());
                }
                if let Some(tr) = self.tracker.as_mut() {
                    tr.record(cmp, &lrow);
                }
                r.changed += 1;
                for &c in &cols {
                    self.column_changes[c] += 1;
                }
                if r.samples.changed.len() < self.opts.sample {
                    r.samples.changed.push(report::ChangedRow {
                        key,
                        columns: cols
                            .iter()
                            .map(|&c| (self.names[c].clone(), lrow[c].clone(), rrow[c].clone()))
                            .collect(),
                    });
                }
                if let Some(sh) = self.shape.as_mut().filter(|_| *plan_budget > 0) {
                    let old = sh.project(&rrow);
                    let src = sh.project_source(&lrow, &self.opts.profile);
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
        if let Some(key) = changed_key {
            self.remember(&key);
        }
    }
}

/// Streams both sides of `range` and merges them (the `stream` strategy,
/// and the leaves of `bisect`).
#[allow(clippy::too_many_arguments)]
async fn merge_range(
    source: &mut Connection,
    target: &mut Connection,
    s: &Table,
    t: &Table,
    cmp: &RowComparator,
    state: &mut TableDiff<'_>,
    range: &KeyRange,
    plan_budget: &mut usize,
) -> Result<()> {
    let names = cmp.column_names();
    // Ranges are kept in source terms; only the target needs converting.
    let target_range = align_range(range, s, t, cmp);
    let mut ls = source.scan(s, &names, cmp.key_len(), range).await?;
    let mut rs = target.scan(t, &names, cmp.key_len(), &target_range).await?;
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
        state.r.rows_streamed += match ord {
            Ordering::Equal => 2,
            _ => 1,
        };
        match ord {
            Ordering::Less => {
                let (row, key) = left.take().unwrap_or_default();
                state.only_in_source(cmp, row, key, plan_budget);
                left = next_row(&mut ls, cmp, &mut lp, &s.name, "source").await?;
            }
            Ordering::Greater => {
                let (row, key) = right.take().unwrap_or_default();
                state.only_in_target(cmp, row, key, plan_budget);
                right = next_row(&mut rs, cmp, &mut rp, &t.name, "target").await?;
            }
            Ordering::Equal => {
                let (lrow, key) = left.take().unwrap_or_default();
                let (rrow, _) = right.take().unwrap_or_default();
                state.both(cmp, lrow, rrow, key, plan_budget);
                left = next_row(&mut ls, cmp, &mut lp, &s.name, "source").await?;
                right = next_row(&mut rs, cmp, &mut rp, &t.name, "target").await?;
            }
        }
    }
    Ok(())
}

/// Ranges are kept in source terms; coerce bounds to the other side's key
/// types so each engine compares like with like.
fn align_range(range: &KeyRange, from: &Table, to: &Table, cmp: &RowComparator) -> KeyRange {
    let convert = |values: &Vec<Value>| -> Vec<Value> {
        values
            .iter()
            .zip(cmp.key_names())
            .map(|(v, name)| {
                let (Some(f), Some(t)) = (from.column(&name), to.column(&name)) else { return v.clone() };
                if f.logical == t.logical {
                    v.clone()
                } else {
                    coerce(v, t.logical, cmp.profile()).unwrap_or_else(|_| v.clone())
                }
            })
            .collect()
    };
    KeyRange {
        lo: range.lo.as_ref().map(convert),
        hi: range.hi.as_ref().map(convert),
        keys: range.keys.as_ref().map(|keys| keys.iter().map(convert).collect()),
        filter: range.filter.clone(),
    }
}

fn fp_columns<'a>(table: &'a Table, cmp: &RowComparator) -> Option<Vec<FpColumn<'a>>> {
    cmp.columns()
        .iter()
        .map(|p| {
            let c = table.column(&p.name)?;
            Some(FpColumn { name: &c.name, side: c.logical, type_name: &c.type_name, rule: p.rule })
        })
        .collect()
}

/// Why a table cannot be bisected, if it cannot.
fn bisect_blocker(
    source: &Connection,
    target: &Connection,
    s: &Table,
    t: &Table,
    cmp: &RowComparator,
) -> Option<String> {
    for name in cmp.key_names() {
        for (side, table) in [("source", s), ("target", t)] {
            let rangeable = table.column(&name).is_some_and(|c| key_rangeable(c.logical));
            if !rangeable {
                return Some(format!("{side} key column {name} cannot be range-restricted"));
            }
        }
    }
    for (conn, table) in [(source, s), (target, t)] {
        let Some(cols) = fp_columns(table, cmp) else { return Some("column metadata missing".into()) };
        if let Some(c) =
            cols.iter().find(|c| !fingerprint_supported(conn.dialect(), std::slice::from_ref(*c), cmp.profile()))
        {
            return Some(format!(
                "column {} ({:?} compared as {:?}) cannot be fingerprinted on {}",
                c.name,
                c.side,
                c.rule.compare_as,
                conn.engine()
            ));
        }
    }
    None
}

/// A key range still to be compared, with each side's row count in it.
struct Pending {
    range: KeyRange,
    source_rows: u64,
    target_rows: u64,
}

/// Fingerprint work for a run of adjacent segments: `range` split at `bounds`.
struct Job {
    range: KeyRange,
    bounds: Vec<Vec<Value>>,
}

/// Extra connection pairs reading the same snapshots as the main pair.
pub(crate) type Workers = Vec<(Connection, Connection)>;

/// Bisects level by level. On each level, differing ranges are split at
/// boundaries from their larger side; the resulting segments are cut into
/// jobs of adjacent segments, and jobs run in parallel on the main
/// connection pair plus any snapshot-sharing workers (each job: one pass
/// per side, both sides concurrently). Small differing ranges are merged
/// row by row on the main pair.
#[allow(clippy::too_many_arguments)]
async fn bisect(
    source: &mut Connection,
    target: &mut Connection,
    workers: &mut Workers,
    s: &Table,
    t: &Table,
    cmp: &RowComparator,
    state: &mut TableDiff<'_>,
    plan_budget: &mut usize,
) -> Result<()> {
    let keys = cmp.key_names();
    let (sc, tc) = match (fp_columns(s, cmp), fp_columns(t, cmp)) {
        (Some(a), Some(b)) => (a, b),
        _ => return Err(ConnectError::Unsupported("column metadata missing".into()).into()),
    };
    let leaf = state.opts.segment_rows.max(1);
    let fanout = state.opts.fanout.max(2);
    let lanes = workers.len() + 1;
    let all = KeyRange::all();
    let (source_rows, target_rows) =
        futures_util::future::try_join(source.count(s, &keys, &all), target.count(t, &keys, &all)).await?;
    let mut frontier = vec![Pending { range: all, source_rows, target_rows }];
    while !frontier.is_empty() {
        let mut jobs = Vec::new();
        for p in frontier.drain(..) {
            let larger = p.source_rows.max(p.target_rows);
            if larger <= leaf {
                merge_range(source, target, s, t, cmp, state, &p.range, plan_budget).await?;
                continue;
            }
            let step = larger.div_ceil(fanout).max(leaf / 4).max(1);
            // Boundaries from the larger side, kept in source terms.
            let bounds = if p.source_rows >= p.target_rows {
                source.boundaries(s, &keys, &p.range, step).await?
            } else {
                let b = target.boundaries(t, &keys, &align_range(&p.range, s, t, cmp), step).await?;
                b.into_iter().map(|k| align_key(k, t, s, cmp)).collect()
            };
            state.r.rows_streamed += bounds.len() as u64;
            if bounds.is_empty() {
                merge_range(source, target, s, t, cmp, state, &p.range, plan_budget).await?;
                continue;
            }
            let mut edges = Vec::with_capacity(bounds.len() + 2);
            edges.push(p.range.lo.clone());
            edges.extend(bounds.into_iter().map(Some));
            edges.push(p.range.hi.clone());
            let segments = edges.len() - 1;
            let per_job = segments.div_ceil(lanes);
            let mut a = 0;
            while a < segments {
                let b = (a + per_job).min(segments);
                jobs.push(Job {
                    range: KeyRange { lo: edges[a].clone(), hi: edges[b].clone(), keys: None, filter: None },
                    bounds: edges[a + 1..b].iter().flatten().cloned().collect(),
                });
                a = b;
            }
        }
        if jobs.is_empty() {
            break;
        }
        // Round-robin the jobs over the lanes; lanes run concurrently.
        let mut lanes_io: Vec<(&mut Connection, &mut Connection)> = vec![(&mut *source, &mut *target)];
        lanes_io.extend(workers.iter_mut().map(|(a, b)| (a, b)));
        let n = lanes_io.len();
        let tasks = lanes_io.into_iter().enumerate().map(|(lane, (src, tgt))| {
            let jobs = &jobs;
            let (keys, sc, tc) = (&keys, &sc, &tc);
            async move {
                let mut out = Vec::new();
                for (j, job) in jobs.iter().enumerate().skip(lane).step_by(n) {
                    let target_range = align_range(&job.range, s, t, cmp);
                    let target_bounds: Vec<Vec<Value>> =
                        job.bounds.iter().map(|b| align_key(b.clone(), s, t, cmp)).collect();
                    let (fs, ft) = futures_util::future::try_join(
                        src.fingerprints(s, sc, keys, &job.range, &job.bounds, cmp.profile()),
                        tgt.fingerprints(t, tc, keys, &target_range, &target_bounds, cmp.profile()),
                    )
                    .await?;
                    let fs = fs.ok_or_else(|| ConnectError::Unsupported(format!("cannot fingerprint {}", s.name)))?;
                    let ft = ft.ok_or_else(|| ConnectError::Unsupported(format!("cannot fingerprint {}", t.name)))?;
                    out.push((j, fs, ft));
                }
                Ok::<_, EngineError>(out)
            }
        });
        let mut results: Vec<_> = futures_util::future::try_join_all(tasks).await?.into_iter().flatten().collect();
        results.sort_by_key(|(j, _, _)| *j);
        for (j, fs, ft) in results {
            let job = &jobs[j];
            state.r.segments += fs.len() as u64;
            let mut edges = Vec::with_capacity(job.bounds.len() + 2);
            edges.push(job.range.lo.clone());
            edges.extend(job.bounds.iter().cloned().map(Some));
            edges.push(job.range.hi.clone());
            for (i, w) in edges.windows(2).enumerate() {
                if fs[i] == ft[i] {
                    state.r.equal += fs[i].rows;
                    state.r.source_rows += fs[i].rows;
                    state.r.target_rows += ft[i].rows;
                } else {
                    frontier.push(Pending {
                        range: KeyRange { lo: w[0].clone(), hi: w[1].clone(), keys: None, filter: None },
                        source_rows: fs[i].rows,
                        target_rows: ft[i].rows,
                    });
                }
            }
        }
    }
    Ok(())
}

fn align_key(k: Vec<Value>, from: &Table, to: &Table, cmp: &RowComparator) -> Vec<Value> {
    align_range(&KeyRange { lo: Some(k), ..KeyRange::default() }, from, to, cmp).lo.unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
async fn diff_table(
    source: &mut Connection,
    target: &mut Connection,
    workers: &mut Workers,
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
    let mut state = TableDiff {
        r,
        column_changes: vec![0u64; names.len()],
        coercion_failures: vec![0u64; names.len()],
        names,
        shape: opts.plan.then(|| PlanShape::new(t, cmp)),
        tracker: opts.attribution.then(|| attribution::Tracker::new(cmp)),
        opts,
        target_to_source: opts.recheck.map(|_| (t.clone(), s.clone())),
        recheck_overflow: 0,
    };
    let blocker = match opts.strategy {
        Strategy::Stream => Some("--strategy stream".to_owned()),
        // SQL Server's HASHBYTES costs several microseconds per row, more
        // than streaming the row: bisect only when asked for (slow links).
        Strategy::Auto if [&*source, &*target].iter().any(|c| c.dialect() == trueup_sql::Dialect::SqlServer) => {
            Some("SQL Server streams faster than it fingerprints".to_owned())
        }
        Strategy::Auto | Strategy::Bisect => bisect_blocker(source, target, s, t, cmp),
    };
    match blocker {
        None => {
            state.r.strategy = "bisect".into();
            bisect(source, target, workers, s, t, cmp, &mut state, plan_budget).await?;
        }
        Some(reason) => {
            state.r.strategy = "stream".into();
            if opts.strategy == Strategy::Bisect {
                state.r.strategy_note = Some(reason);
            }
            merge_range(source, target, s, t, cmp, &mut state, &KeyRange::all(), plan_budget).await?;
        }
    }
    let TableDiff { mut r, names, column_changes, coercion_failures, shape, tracker, recheck_overflow, .. } = state;
    if let Some(delay) = opts.recheck {
        r.recheck = Some(report::Recheck {
            delay_ms: delay.as_millis() as u64,
            unchecked: recheck_overflow,
            ..report::Recheck::default()
        });
    }
    if let Some(tracker) = tracker {
        let table_rows = r.source_rows + r.only_in_target;
        r.attribution = attribution::attribute(source, target, s, t, cmp, tracker, table_rows).await?;
    }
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
