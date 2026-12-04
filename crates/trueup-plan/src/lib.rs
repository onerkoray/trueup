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

use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use trueup_core::{Catalog, Profile, TableName, Value, key_cmp};

/// Identifier written into every plan file.
pub const PLAN_FORMAT: &str = "trueup.plan/1";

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

/// A same-table foreign key, as column positions within the plan's columns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfRef {
    pub columns: Vec<usize>,
    pub ref_columns: Vec<usize>,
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
    #[serde(default)]
    pub self_refs: Vec<SelfRef>,
}

impl TablePlan {
    pub fn new(table: TableName, columns: Vec<PlanColumn>, key_len: usize) -> Self {
        Self { table, columns, key_len, inserts: vec![], updates: vec![], deletes: vec![], self_refs: vec![] }
    }

    pub fn is_empty(&self) -> bool {
        self.inserts.is_empty() && self.updates.is_empty() && self.deletes.is_empty()
    }

    pub fn key_names(&self) -> impl Iterator<Item = &str> {
        self.columns[..self.key_len].iter().map(|c| c.name.as_str())
    }
}

/// What a step does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Insert,
    Update,
    Delete,
}

/// One phase of execution: all rows of one kind for one table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub table: usize,
    pub kind: StepKind,
}

/// Why a plan cannot be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    #[error(
        "foreign keys form a cycle between {0}; the constraints are not deferrable, \
         so no statement order can satisfy them"
    )]
    Cycle(String),
    #[error("plan format {0:?} is not supported (expected {PLAN_FORMAT:?})")]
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
    /// BLAKE3 of the plan with this field empty.
    pub hash: String,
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
    /// decide the order.
    pub fn build(
        source: Endpoint,
        target: Endpoint,
        profile: Profile,
        tables: Vec<TablePlan>,
        catalog: &Catalog,
        created_at: String,
    ) -> Result<Self, PlanError> {
        let mut tables: Vec<TablePlan> = tables.into_iter().filter(|t| !t.is_empty()).collect();
        let index: HashMap<TableName, usize> = tables.iter().enumerate().map(|(i, t)| (t.table.clone(), i)).collect();
        let mut dependencies = Vec::new();
        let mut deferrable_edges = HashMap::new();
        for (i, tp) in tables.iter_mut().enumerate() {
            let Some(meta) = catalog.find(&tp.table) else {
                continue;
            };
            tp.self_refs.clear();
            for fk in &meta.foreign_keys {
                let ref_name = resolve(&fk.ref_table, &meta.name);
                if ref_name == meta.name {
                    let pos = |names: &[String]| -> Option<Vec<usize>> {
                        names.iter().map(|n| tp.columns.iter().position(|c| &c.name == n)).collect()
                    };
                    if let (Some(columns), Some(ref_columns)) = (pos(&fk.columns), pos(&fk.ref_columns)) {
                        tp.self_refs.push(SelfRef { columns, ref_columns });
                    }
                } else if let Some(&j) = index.get(&ref_name) {
                    dependencies.push((i, j));
                    let e = deferrable_edges.entry((i, j)).or_insert(true);
                    *e &= fk.deferrable;
                }
            }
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
            hash: String::new(),
        };
        plan.order(|i, j| deferrable_edges.get(&(i, j)).copied().unwrap_or(false))?;
        plan.seal();
        Ok(plan)
    }

    /// Computes `steps` and sorts rows of self-referencing tables.
    fn order(&mut self, deferrable: impl Fn(usize, usize) -> bool) -> Result<(), PlanError> {
        let (parents_first, cycles) = graph::parents_first(self.tables.len(), &self.dependencies);
        self.requires_deferred_constraints = false;
        for cycle in cycles {
            let touches_rows =
                cycle.iter().any(|&t| !self.tables[t].inserts.is_empty() || !self.tables[t].deletes.is_empty());
            if !touches_rows {
                continue;
            }
            let all_deferrable = self
                .dependencies
                .iter()
                .filter(|(a, b)| cycle.contains(a) && cycle.contains(b))
                .all(|&(a, b)| deferrable(a, b));
            if !all_deferrable {
                let names: Vec<String> = cycle.iter().map(|&t| self.tables[t].table.to_string()).collect();
                return Err(PlanError::Cycle(names.join(" ↔ ")));
            }
            self.requires_deferred_constraints = true;
        }
        for tp in &mut self.tables {
            let mut deferred = false;
            sort_self_referencing(tp, &mut deferred);
            self.requires_deferred_constraints |= deferred;
        }
        // Inserts and updates parents first, then deletes children first.
        // Deleting last is cascade-safe: by then every surviving row has been
        // repointed by its update, so ON DELETE CASCADE only reaches rows
        // that are being deleted anyway (and if it reaches more, the guard
        // on those rows fails and the transaction rolls back).
        let mut steps = Vec::new();
        for kind in [StepKind::Insert, StepKind::Update] {
            for &t in &parents_first {
                if has(&self.tables[t], kind) {
                    steps.push(Step { table: t, kind });
                }
            }
        }
        for &t in parents_first.iter().rev() {
            if has(&self.tables[t], StepKind::Delete) {
                steps.push(Step { table: t, kind: StepKind::Delete });
            }
        }
        self.steps = steps;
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
        // Same graph, same deferrability decision as the forward plan.
        let deferred = self.requires_deferred_constraints;
        // Ordering cannot fail here: the cycle check passed for the forward
        // plan and the inverse touches exactly the same tables.
        let _ = inv.order(|_, _| deferred);
        inv.requires_deferred_constraints |= deferred;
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

fn has(tp: &TablePlan, kind: StepKind) -> bool {
    match kind {
        StepKind::Insert => !tp.inserts.is_empty(),
        StepKind::Update => !tp.updates.is_empty(),
        StepKind::Delete => !tp.deletes.is_empty(),
    }
}

fn resolve(name: &TableName, context: &TableName) -> TableName {
    if name.schema.is_none() && context.schema.is_some() {
        TableName { schema: context.schema.clone(), name: name.name.clone() }
    } else {
        name.clone()
    }
}

/// Orders inserted rows so referenced rows come first, deleted rows so
/// referencing rows go first. Rows are otherwise kept in key order.
fn sort_self_referencing(tp: &mut TablePlan, deferred: &mut bool) {
    let key_len = tp.key_len;
    for rows in [&mut tp.inserts, &mut tp.deletes] {
        rows.sort_by(|a, b| key_cmp(&a[..key_len], &b[..key_len]));
    }
    if tp.self_refs.is_empty() {
        return;
    }
    let refs = tp.self_refs.clone();
    let sort = |rows: &mut Vec<Vec<Value>>, reverse: bool, deferred: &mut bool| {
        // Map each row's referenced-column values to its index.
        let mut deps = vec![Vec::new(); rows.len()];
        for r in &refs {
            let by_ref: HashMap<String, usize> =
                rows.iter().enumerate().map(|(i, row)| (key_string(row, &r.ref_columns), i)).collect();
            for (i, row) in rows.iter().enumerate() {
                if r.columns.iter().any(|&c| row[c].is_null()) {
                    continue;
                }
                if let Some(&parent) = by_ref.get(&key_string(row, &r.columns)) {
                    deps[i].push(parent);
                }
            }
        }
        let (mut order, cyclic) = graph::rows_parents_first(rows.len(), &deps);
        *deferred |= cyclic;
        if reverse {
            order.reverse();
        }
        let mut taken: Vec<Option<Vec<Value>>> = rows.drain(..).map(Some).collect();
        rows.extend(order.into_iter().filter_map(|i| taken[i].take()));
    };
    sort(&mut tp.inserts, false, deferred);
    sort(&mut tp.deletes, true, deferred);
}

fn key_string(row: &[Value], cols: &[usize]) -> String {
    let mut s = String::new();
    for &c in cols {
        s.push_str(&serde_json::to_string(&row[c]).unwrap_or_default());
        s.push('\u{1f}');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let names: Vec<String> =
            plan.steps.iter().map(|s| format!("{:?} {}", s.kind, plan.tables[s.table].table.name)).collect();
        assert_eq!(names, ["Insert customers", "Insert orders", "Delete orders", "Delete customers"]);
    }

    #[test]
    fn self_reference_orders_rows() {
        let catalog = Catalog { tables: vec![table("emp", &["id", "manager"], vec![fk("manager", "emp", false)])] };
        let mut emp = tp("emp", &["id", "manager"]);
        emp.inserts = vec![row(&[Some(1), Some(3)]), row(&[Some(2), Some(1)]), row(&[Some(3), None])];
        emp.deletes = vec![row(&[Some(7), None]), row(&[Some(8), Some(7)])];
        let plan = build(vec![emp], &catalog).expect("plan");
        let ids = |rows: &[Vec<Value>]| rows.iter().map(|r| r[0].clone()).collect::<Vec<_>>();
        assert_eq!(ids(&plan.tables[0].inserts), [Value::Int(3), Value::Int(1), Value::Int(2)]);
        assert_eq!(ids(&plan.tables[0].deletes), [Value::Int(8), Value::Int(7)]);
        assert!(!plan.requires_deferred_constraints);
    }

    #[test]
    fn non_deferrable_cycle_is_rejected_and_deferrable_is_flagged() {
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
            let result = build(vec![a, b], &catalog);
            if deferrable {
                assert!(result.expect("plan").requires_deferred_constraints);
            } else {
                assert!(matches!(result, Err(PlanError::Cycle(_))));
            }
        }
    }

    #[test]
    fn inverse_and_file_round_trip() {
        let catalog = Catalog { tables: vec![table("t", &["id", "v"], vec![])] };
        let mut t = tp("t", &["id", "v"]);
        t.inserts.push(row(&[Some(1), Some(1)]));
        t.updates.push(Update { old: row(&[Some(2), Some(5)]), new: row(&[Some(2), Some(6)]), changed: vec![1] });
        let plan = build(vec![t], &catalog).expect("plan");
        let inv = plan.inverse();
        assert_eq!(inv.tables[0].deletes, vec![row(&[Some(1), Some(1)])]);
        assert_eq!(inv.tables[0].updates[0].new, row(&[Some(2), Some(5)]));
        assert_eq!(inv.inverse().tables, plan.tables);

        let text = plan.to_json();
        assert_eq!(Plan::from_json(&text).expect("valid"), plan);
        let tampered = text.replacen("\"6\"", "\"7\"", 1);
        assert_eq!(Plan::from_json(&tampered), Err(PlanError::Hash));
    }
}
