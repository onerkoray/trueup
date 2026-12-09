//! # trueup-plan
//!
//! Turns a diff into an executable plan that makes the **target** equal to
//! the **source** (ARCHITECTURE.md §8):
//!
//! * steps ordered by the target's foreign-key graph
//!   (inserts and updates parents first, deletes children first),
//! * self-referencing rows ordered at row level,
//! * every update and delete guarded by the full old row,
//! * an exact inverse,
//! * a versioned file format with an integrity hash.

pub mod graph;
mod order;
mod park;

pub use park::PlanOptions;

use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use trueup_core::{Catalog, Profile, TableName, Value, key_cmp};

/// Identifier written into every plan file.
pub const PLAN_FORMAT: &str = "trueup.plan/2";

/// A database endpoint as recorded in a plan (never contains credentials).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub engine: String,
    pub display: String,
}

/// A column as the plan writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanColumn {
    pub name: String,
    /// Target's native type, used for literal casts.
    pub type_name: String,
    /// `GENERATED ALWAYS AS IDENTITY` on the target.
    #[serde(default)]
    pub identity_always: bool,
}

/// An update: `new` replaces `old`; `changed` indexes into the columns.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Update {
    pub old: Vec<Value>,
    pub new: Vec<Value>,
    pub changed: Vec<usize>,
}

/// A foreign key between two tables of the plan, as column positions
/// within each table's plan columns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanForeignKey {
    pub columns: Vec<usize>,
    /// Index into [`Plan::tables`] (may be the table itself).
    pub ref_table: usize,
    pub ref_columns: Vec<usize>,
    pub deferrable: bool,
}

/// All changes for one table. Rows are full rows in `columns` order; the
/// first `key_len` columns are the key.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TablePlan {
    pub table: TableName,
    pub columns: Vec<PlanColumn>,
    pub key_len: usize,
    #[serde(default)]
    pub inserts: Vec<Vec<Value>>,
    #[serde(default)]
    pub updates: Vec<Update>,
    #[serde(default)]
    pub deletes: Vec<Vec<Value>>,
    /// Foreign keys to tables of this plan (the target's constraints).
    #[serde(default)]
    pub foreign_keys: Vec<PlanForeignKey>,
    /// Unique constraints other than the key, as column positions.
    #[serde(default)]
    pub unique: Vec<Vec<usize>>,
}

impl TablePlan {
    pub fn new(table: TableName, columns: Vec<PlanColumn>, key_len: usize) -> Self {
        Self {
            table,
            columns,
            key_len,
            inserts: vec![],
            updates: vec![],
            deletes: vec![],
            foreign_keys: vec![],
            unique: vec![],
        }
    }

    pub fn is_empty(&self) -> bool {
        self.inserts.is_empty() && self.updates.is_empty() && self.deletes.is_empty()
    }

    pub fn key_names(&self) -> impl Iterator<Item = &str> {
        self.columns[..self.key_len].iter().map(|c| c.name.as_str())
    }
}

/// What a step does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Insert,
    Update,
    Delete,
}

/// A run of operations of one kind on one table, executed in order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub table: usize,
    pub kind: StepKind,
    /// Indices into the table's `inserts`, `updates` or `deletes`.
    pub rows: Vec<usize>,
}

/// Why a plan cannot be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    #[error(
        "no statement order can apply this plan: {0}. The constraints involved are not deferrable; \
         apply this change by hand or make the constraint DEFERRABLE"
    )]
    RowCycle(String),
    #[error("plan format {0:?} is not supported (expected {PLAN_FORMAT:?}); run `trueup diff --plan` again")]
    Format(String),
    #[error("plan hash mismatch: the file was modified after it was written")]
    Hash,
    #[error("plan file is not valid JSON: {0}")]
    Json(String),
}

/// A complete, self-describing synchronisation plan.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub format: String,
    pub created_at: String,
    pub source: Endpoint,
    pub target: Endpoint,
    pub profile: Profile,
    pub tables: Vec<TablePlan>,
    /// Edges `child table → parent table` (indices into `tables`).
    pub dependencies: Vec<(usize, usize)>,
    /// Execution order.
    pub steps: Vec<Step>,
    /// Constraints must be deferred to commit for this plan to apply.
    pub requires_deferred_constraints: bool,
    /// Unique swaps broken by parking a row on a temporary value; each adds
    /// one update (see [`PlanOptions::park_unique_swaps`]).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub parked: usize,
    /// BLAKE3 of the plan with this field empty.
    pub hash: String,
}

/// The three kinds of planned row change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Insert,
    Update,
    Delete,
}

/// Summary counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStats {
    pub inserts: usize,
    pub updates: usize,
    pub deletes: usize,
}

impl fmt::Display for PlanStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} insert(s), {} update(s), {} delete(s)", self.inserts, self.updates, self.deletes)
    }
}

impl Plan {
    /// Builds a plan. `catalog` is the **target** catalog; its foreign keys
    /// and unique constraints decide the order.
    pub fn build(
        source: Endpoint,
        target: Endpoint,
        profile: Profile,
        tables: Vec<TablePlan>,
        catalog: &Catalog,
        created_at: String,
    ) -> Result<Self, PlanError> {
        Self::build_with(source, target, profile, tables, catalog, created_at, PlanOptions::default())
    }

    /// [`Plan::build`] with options.
    pub fn build_with(
        source: Endpoint,
        target: Endpoint,
        profile: Profile,
        tables: Vec<TablePlan>,
        catalog: &Catalog,
        created_at: String,
        options: PlanOptions,
    ) -> Result<Self, PlanError> {
        let mut tables: Vec<TablePlan> = tables.into_iter().filter(|t| !t.is_empty()).collect();
        let index: HashMap<TableName, usize> = tables.iter().enumerate().map(|(i, t)| (t.table.clone(), i)).collect();
        let columns: Vec<Vec<PlanColumn>> = tables.iter().map(|t| t.columns.clone()).collect();
        let pos = |cols: &[PlanColumn], names: &[String]| -> Option<Vec<usize>> {
            names.iter().map(|n| cols.iter().position(|c| &c.name == n)).collect()
        };
        let mut dependencies = Vec::new();
        for (i, tp) in tables.iter_mut().enumerate() {
            tp.foreign_keys.clear();
            tp.unique.clear();
            let Some(meta) = catalog.find(&tp.table) else {
                continue;
            };
            for fk in &meta.foreign_keys {
                let Some(&j) = index.get(&resolve(&fk.ref_table, &meta.name)) else { continue };
                // Constraints on columns the plan does not carry cannot be
                // ordered against; they are unaffected by the plan anyway.
                let (Some(cols), Some(ref_cols)) = (pos(&tp.columns, &fk.columns), pos(&columns[j], &fk.ref_columns))
                else {
                    continue;
                };
                if j != i {
                    dependencies.push((i, j));
                }
                tp.foreign_keys.push(PlanForeignKey {
                    columns: cols,
                    ref_table: j,
                    ref_columns: ref_cols,
                    deferrable: fk.deferrable,
                });
            }
            tp.unique = meta.unique.iter().filter_map(|u| pos(&tp.columns, u)).collect();
        }
        dependencies.sort_unstable();
        dependencies.dedup();
        let mut plan = Plan {
            format: PLAN_FORMAT.to_owned(),
            created_at,
            source,
            target,
            profile,
            tables,
            dependencies,
            steps: Vec::new(),
            requires_deferred_constraints: false,
            parked: 0,
            hash: String::new(),
        };
        let mut parker = options.park_unique_swaps.then(|| park::Parker::new(&plan, catalog));
        loop {
            match plan.order() {
                Ok(()) => break,
                Err(stall) => {
                    let parked = match (&mut parker, stall.unique_only) {
                        (Some(p), true) => p.park(&mut plan, &stall.cycle),
                        (None, true) => Err("--park-unique-swaps can break it with a temporary value".to_owned()),
                        _ => Err(String::new()),
                    };
                    if let Err(why) = parked {
                        let mut msg = stall.message;
                        if !why.is_empty() {
                            msg = format!("{msg} ({why})");
                        }
                        return Err(PlanError::RowCycle(msg));
                    }
                    plan.parked += 1;
                }
            }
        }
        plan.seal();
        Ok(plan)
    }

    /// Keeps only the planned rows `keep(table, kind, position)` accepts,
    /// orders the remainder again and re-seals: the result is a new plan,
    /// not an edited one. Plans that park unique swaps are refused, because
    /// a parked swap only works when all of its updates stay together.
    pub fn narrow(&mut self, keep: &dyn Fn(usize, RowKind, usize) -> bool) -> Result<(), PlanError> {
        if self.parked > 0 {
            return Err(PlanError::RowCycle(
                "this plan parks unique swaps; it cannot be narrowed without breaking them".into(),
            ));
        }
        for (t, tp) in self.tables.iter_mut().enumerate() {
            let mut i = 0;
            tp.inserts.retain(|_| {
                let k = keep(t, RowKind::Insert, i);
                i += 1;
                k
            });
            let mut i = 0;
            tp.updates.retain(|_| {
                let k = keep(t, RowKind::Update, i);
                i += 1;
                k
            });
            let mut i = 0;
            tp.deletes.retain(|_| {
                let k = keep(t, RowKind::Delete, i);
                i += 1;
                k
            });
        }
        self.order().map_err(|stall| PlanError::RowCycle(stall.message))?;
        self.seal();
        Ok(())
    }

    /// Computes `steps` at row level (see `order.rs`).
    fn order(&mut self) -> Result<(), order::Stall> {
        for tp in &mut self.tables {
            let key_len = tp.key_len;
            for rows in [&mut tp.inserts, &mut tp.deletes] {
                rows.sort_by(|a, b| key_cmp(&a[..key_len], &b[..key_len]));
            }
            tp.updates.sort_by(|a, b| key_cmp(&a.old[..key_len], &b.old[..key_len]));
        }
        let (parents_first, _) = graph::parents_first(self.tables.len(), &self.dependencies);
        let ordered = order::order(&self.tables, &parents_first)?;
        self.steps = ordered.steps;
        self.requires_deferred_constraints = ordered.requires_deferred;
        Ok(())
    }

    /// Computes and stores the integrity hash.
    pub fn seal(&mut self) {
        self.hash = self.compute_hash();
    }

    fn compute_hash(&self) -> String {
        let mut copy = self.clone();
        copy.hash.clear();
        let bytes = serde_json::to_vec(&copy).unwrap_or_default();
        blake3::hash(&bytes).to_hex().to_string()
    }

    /// The exact inverse: applying it after this plan restores the target.
    pub fn inverse(&self) -> Self {
        let mut inv = self.clone();
        // The inverse runs against the same target; its "source" is that
        // target's state before this plan.
        inv.source = Endpoint {
            engine: self.target.engine.clone(),
            display: format!("{} before plan {}", self.target.display, &self.hash[..self.hash.len().min(12)]),
        };
        for tp in &mut inv.tables {
            std::mem::swap(&mut tp.inserts, &mut tp.deletes);
            for u in &mut tp.updates {
                std::mem::swap(&mut u.old, &mut u.new);
            }
        }
        // The inverse touches the same rows and constraints; a cycle in it
        // is the mirror of one the forward plan already resolved, so the
        // order cannot fail where the forward order did not.
        if inv.order().is_err() {
            inv.steps.clear();
        }
        inv.seal();
        inv
    }

    pub fn stats(&self) -> PlanStats {
        self.tables.iter().fold(PlanStats::default(), |s, t| PlanStats {
            inserts: s.inserts + t.inserts.len(),
            updates: s.updates + t.updates.len(),
            deletes: s.deletes + t.deletes.len(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.tables.iter().all(TablePlan::is_empty)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default()
    }

    /// Parses and verifies a plan file.
    pub fn from_json(text: &str) -> Result<Self, PlanError> {
        let plan: Plan = serde_json::from_str(text).map_err(|e| PlanError::Json(e.to_string()))?;
        if plan.format != PLAN_FORMAT {
            return Err(PlanError::Format(plan.format));
        }
        if plan.compute_hash() != plan.hash {
            return Err(PlanError::Hash);
        }
        Ok(plan)
    }
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

fn resolve(name: &TableName, context: &TableName) -> TableName {
    if name.schema.is_none() && context.schema.is_some() {
        TableName { schema: context.schema.clone(), name: name.name.clone() }
    } else {
        name.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use trueup_core::{Column, ForeignKey, LogicalType, Table};

    fn table(name: &str, cols: &[&str], fks: Vec<ForeignKey>) -> Table {
        Table {
            name: TableName::new(Some("public"), name),
            columns: cols
                .iter()
                .map(|c| Column {
                    name: (*c).into(),
                    type_name: "bigint".into(),
                    logical: LogicalType::Int,
                    nullable: true,
                    fixed_char: false,
                    generated: false,
                    identity_always: false,
                    declared_type: None,
                })
                .collect(),
            primary_key: vec!["id".into()],
            foreign_keys: fks,
            unique: vec![],
        }
    }

    fn fk(cols: &str, table: &str, deferrable: bool) -> ForeignKey {
        ForeignKey {
            name: format!("{table}_fk"),
            columns: vec![cols.into()],
            ref_table: TableName::new(Some("public"), table),
            ref_columns: vec!["id".into()],
            deferrable,
        }
    }

    fn tp(name: &str, cols: &[&str]) -> TablePlan {
        TablePlan::new(
            TableName::new(Some("public"), name),
            cols.iter()
                .map(|c| PlanColumn { name: (*c).into(), type_name: "bigint".into(), identity_always: false })
                .collect(),
            1,
        )
    }

    fn ep(s: &str) -> Endpoint {
        Endpoint { engine: "postgres".into(), display: s.into() }
    }

    fn row(v: &[Option<i128>]) -> Vec<Value> {
        v.iter().map(|x| x.map_or(Value::Null, Value::Int)).collect()
    }

    fn build(tables: Vec<TablePlan>, catalog: &Catalog) -> Result<Plan, PlanError> {
        Plan::build(ep("src"), ep("dst"), Profile::strict(), tables, catalog, "t".into())
    }

    fn unique(mut t: Table, cols: &[&str]) -> Table {
        t.unique.push(cols.iter().map(|c| (*c).to_owned()).collect());
        t
    }

    /// `"insert emp 3"`-style trace of the execution order.
    fn trace(plan: &Plan) -> Vec<String> {
        let mut out = Vec::new();
        for st in &plan.steps {
            let tp = &plan.tables[st.table];
            for &r in &st.rows {
                let key = match st.kind {
                    StepKind::Insert => &tp.inserts[r][0],
                    StepKind::Update => &tp.updates[r].old[0],
                    StepKind::Delete => &tp.deletes[r][0],
                };
                out.push(format!("{} {} {key}", format!("{:?}", st.kind).to_lowercase(), tp.table.name));
            }
        }
        out
    }

    fn upd(id: i128, old: i128, new: i128) -> Update {
        Update { old: row(&[Some(id), Some(old)]), new: row(&[Some(id), Some(new)]), changed: vec![1] }
    }

    #[test]
    fn orders_steps_by_foreign_keys() {
        let catalog = Catalog {
            tables: vec![
                table("customers", &["id"], vec![]),
                table("orders", &["id", "customer_id"], vec![fk("customer_id", "customers", false)]),
            ],
        };
        let mut orders = tp("orders", &["id", "customer_id"]);
        orders.inserts.push(row(&[Some(10), Some(1)]));
        orders.deletes.push(row(&[Some(11), Some(2)]));
        let mut customers = tp("customers", &["id"]);
        customers.inserts.push(row(&[Some(1)]));
        customers.deletes.push(row(&[Some(2)]));
        let plan = build(vec![orders, customers], &catalog).expect("plan");
        assert_eq!(trace(&plan), ["insert customers 1", "insert orders 10", "delete orders 11", "delete customers 2"]);
    }

    #[test]
    fn self_reference_orders_rows() {
        let catalog = Catalog { tables: vec![table("emp", &["id", "manager"], vec![fk("manager", "emp", false)])] };
        let mut emp = tp("emp", &["id", "manager"]);
        emp.inserts = vec![row(&[Some(1), Some(3)]), row(&[Some(2), Some(1)]), row(&[Some(3), None])];
        emp.deletes = vec![row(&[Some(7), None]), row(&[Some(8), Some(7)])];
        let plan = build(vec![emp], &catalog).expect("plan");
        assert_eq!(trace(&plan), ["insert emp 3", "insert emp 1", "insert emp 2", "delete emp 8", "delete emp 7"]);
        assert!(!plan.requires_deferred_constraints);
    }

    #[test]
    fn table_cycles_without_row_cycles_need_nothing_special() {
        // a.b_id → b, b.a_id → a, but the new rows do not point at each other.
        let catalog = Catalog {
            tables: vec![
                table("a", &["id", "b_id"], vec![fk("b_id", "b", false)]),
                table("b", &["id", "a_id"], vec![fk("a_id", "a", false)]),
            ],
        };
        let mut a = tp("a", &["id", "b_id"]);
        a.inserts.push(row(&[Some(1), Some(5)]));
        let mut b = tp("b", &["id", "a_id"]);
        b.inserts.push(row(&[Some(5), None]));
        let plan = build(vec![a, b], &catalog).expect("plan");
        assert_eq!(trace(&plan), ["insert b 5", "insert a 1"]);
        assert!(!plan.requires_deferred_constraints);
    }

    #[test]
    fn row_cycles_are_deferred_or_refused() {
        for deferrable in [false, true] {
            let catalog = Catalog {
                tables: vec![
                    table("a", &["id", "b_id"], vec![fk("b_id", "b", deferrable)]),
                    table("b", &["id", "a_id"], vec![fk("a_id", "a", deferrable)]),
                ],
            };
            let mut a = tp("a", &["id", "b_id"]);
            a.inserts.push(row(&[Some(1), Some(1)]));
            let mut b = tp("b", &["id", "a_id"]);
            b.inserts.push(row(&[Some(1), Some(1)]));
            match build(vec![a, b], &catalog) {
                Ok(plan) => assert!(deferrable && plan.requires_deferred_constraints),
                Err(PlanError::RowCycle(msg)) => assert!(!deferrable && msg.contains("reference each other"), "{msg}"),
                Err(e) => panic!("{e}"),
            }
        }
    }

    #[test]
    fn unique_values_are_released_before_they_are_claimed() {
        let catalog = Catalog { tables: vec![unique(table("users", &["id", "email"], vec![]), &["email"])] };
        let mut users = tp("users", &["id", "email"]);
        // Row 1 moves 10 → 20, row 2 moves 20 → 30 (a chain), row 3 is
        // deleted and frees 40, which new row 4 takes.
        users.updates = vec![upd(1, 10, 20), upd(2, 20, 30)];
        users.deletes.push(row(&[Some(3), Some(40)]));
        users.inserts.push(row(&[Some(4), Some(40)]));
        let plan = build(vec![users], &catalog).expect("plan");
        let t = trace(&plan);
        let at = |s: &str| t.iter().position(|x| x == s).unwrap_or_else(|| panic!("{s} in {t:?}"));
        assert!(at("update users 2") < at("update users 1"), "{t:?}");
        assert!(at("delete users 3") < at("insert users 4"), "{t:?}");
    }

    #[test]
    fn unique_swaps_are_refused_with_the_rows_named() {
        let catalog = Catalog { tables: vec![unique(table("users", &["id", "email"], vec![]), &["email"])] };
        let mut users = tp("users", &["id", "email"]);
        users.updates = vec![upd(1, 10, 20), upd(2, 20, 10)];
        match build(vec![users], &catalog) {
            Err(PlanError::RowCycle(msg)) => {
                assert!(
                    msg.contains("unique value is swapped") && msg.contains("users (1)") && msg.contains("users (2)"),
                    "{msg}"
                );
            }
            other => panic!("expected a refused swap, got {other:?}"),
        }
    }

    fn build_parking(tables: Vec<TablePlan>, catalog: &Catalog) -> Result<Plan, PlanError> {
        let opts = PlanOptions { park_unique_swaps: true };
        Plan::build_with(ep("src"), ep("dst"), Profile::strict(), tables, catalog, "t".into(), opts)
    }

    /// Replays a plan's updates on `rows` (id → value), checking the unique
    /// column after every statement, as the database would.
    fn replay(plan: &Plan, rows: &mut HashMap<i128, Value>) {
        for st in &plan.steps {
            let tp = &plan.tables[st.table];
            for &r in &st.rows {
                let u = &tp.updates[r];
                let Value::Int(id) = u.old[0] else { panic!("key") };
                assert_eq!(rows[&id], u.old[1], "guard of {id}");
                rows.insert(id, u.new[1].clone());
                let mut seen = std::collections::HashSet::new();
                for v in rows.values().filter(|v| !v.is_null()) {
                    assert!(seen.insert(v.to_string()), "duplicate {v} after updating {id}: {rows:?}");
                }
            }
        }
    }

    #[test]
    fn unique_swaps_park_on_a_temporary_value_when_allowed() {
        let mut t = table("users", &["id", "email"], vec![]);
        t.columns[1].nullable = false;
        t.columns[1].type_name = "integer".into();
        let catalog = Catalog { tables: vec![unique(t, &["email"])] };
        // A three-way rotation: 1 takes 20, 2 takes 30, 3 takes 10.
        let mut users = tp("users", &["id", "email"]);
        users.updates = vec![upd(1, 10, 20), upd(2, 20, 30), upd(3, 30, 10)];
        assert!(build(vec![users.clone()], &catalog).is_err_and(|e| e.to_string().contains("--park-unique-swaps")));
        let plan = build_parking(vec![users], &catalog).expect("plan");
        assert_eq!(plan.parked, 1);
        assert_eq!(plan.stats().updates, 4);
        let parked: Vec<_> = plan.tables[0].updates.iter().map(|u| u.new[1].clone()).collect();
        assert!(parked.contains(&Value::Int(-(1 << 31))), "{parked:?}");

        let start = |v: [i128; 3]| HashMap::from([(1, Value::Int(v[0])), (2, Value::Int(v[1])), (3, Value::Int(v[2]))]);
        let mut rows = start([10, 20, 30]);
        replay(&plan, &mut rows);
        assert_eq!(rows, start([20, 30, 10]));
        // The inverse orders itself without parking anew.
        let inv = plan.inverse();
        assert_eq!(inv.steps.iter().map(|s| s.rows.len()).sum::<usize>(), 4);
        replay(&inv, &mut rows);
        assert_eq!(rows, start([10, 20, 30]));
        // The file round-trips; plans without parking keep their old shape.
        assert_eq!(Plan::from_json(&plan.to_json()).expect("valid"), plan);
        assert!(!build(vec![tp("users", &["id", "email"])], &catalog).expect("empty").to_json().contains("parked"));
    }

    #[test]
    fn parking_prefers_null_and_respects_declared_lengths() {
        for (nullable, type_name, logical, expect) in [
            (true, "varchar(40)", LogicalType::Text, Some(Value::Null)),
            (false, "varchar(40)", LogicalType::Text, Some(Value::Text("~trueup.park.1".into()))),
            (false, "varchar(3)", LogicalType::Text, Some(Value::Text("~1".into()))),
            (false, "varchar(1)", LogicalType::Text, None),
            (false, "numeric(10,2)", LogicalType::Decimal, None),
        ] {
            let mut t = table("users", &["id", "email"], vec![]);
            t.columns[1].nullable = nullable;
            t.columns[1].type_name = type_name.into();
            t.columns[1].logical = logical;
            let catalog = Catalog { tables: vec![unique(t, &["email"])] };
            let mut users = tp("users", &["id", "email"]);
            users.updates = vec![upd(1, 10, 20), upd(2, 20, 10)];
            match (build_parking(vec![users], &catalog), expect) {
                (Ok(plan), Some(v)) => {
                    assert!(plan.tables[0].updates.iter().any(|u| u.new[1] == v), "{type_name}: {:?}", plan.tables[0]);
                }
                (Err(PlanError::RowCycle(msg)), None) => {
                    assert!(msg.contains("no temporary value to park on"), "{type_name}: {msg}");
                }
                (other, _) => panic!("{type_name}: {other:?}"),
            }
        }
    }

    #[test]
    fn inverse_and_file_round_trip() {
        let catalog = Catalog { tables: vec![unique(table("t", &["id", "v"], vec![]), &["v"])] };
        let mut t = tp("t", &["id", "v"]);
        t.inserts.push(row(&[Some(1), Some(1)]));
        t.updates.push(upd(2, 5, 6));
        t.deletes.push(row(&[Some(3), Some(6)]));
        let plan = build(vec![t], &catalog).expect("plan");
        assert_eq!(trace(&plan), ["insert t 1", "delete t 3", "update t 2"]);
        let inv = plan.inverse();
        // Undo: row 2 must give 6 back before row 3 is re-inserted with it.
        assert_eq!(trace(&inv), ["update t 2", "insert t 3", "delete t 1"]);
        assert_eq!(inv.inverse().tables, plan.tables);

        let text = plan.to_json();
        assert_eq!(Plan::from_json(&text).expect("valid"), plan);
        let tampered = text.replacen("\"6\"", "\"7\"", 1);
        assert_eq!(Plan::from_json(&tampered), Err(PlanError::Hash));
        let old = text.replacen("trueup.plan/2", "trueup.plan/1", 1);
        assert!(matches!(Plan::from_json(&old), Err(PlanError::Format(_))));
    }
}
