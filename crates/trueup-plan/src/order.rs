//! Row-level execution order (ARCHITECTURE.md §8).
//!
//! Every insert, update and delete is a node. Edges say "must run before":
//!
//! * **foreign keys** — a parent row is inserted before rows that point to
//!   it; a row stops pointing to a parent (update or delete) before that
//!   parent is deleted;
//! * **unique constraints** — the operation that releases a value (a delete,
//!   or an update moving away from it) runs before the operation that claims
//!   it (an insert, or an update moving to it).
//!
//! Ties are broken by phase (inserts, then updates, then deletes), then by
//! the table-level foreign-key order, then by row order, so plans without
//! conflicts keep the familiar shape and consecutive rows of the same table
//! and kind are batched into one step. A real cycle (two rows swapping a
//! unique value, two rows inserted pointing at each other) runs with
//! deferred checks when every constraint in it is deferrable, and is
//! otherwise refused with the rows named — before anything is executed.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

use trueup_core::Value;

use crate::{PlanError, Step, StepKind, TablePlan, graph};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Op {
    table: usize,
    kind: StepKind,
    row: usize,
}

/// Phase, table rank, table, row: lower runs first among ready operations.
type Priority = (u8, usize, usize, usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    ForeignKey { deferrable: bool },
    Unique,
}

pub(crate) struct Ordered {
    pub steps: Vec<Step>,
    pub requires_deferred: bool,
}

fn tuple(row: &[Value], cols: &[usize]) -> Option<String> {
    let mut s = String::new();
    for &c in cols {
        let v = row.get(c)?;
        if v.is_null() {
            // NULL never matches: neither foreign keys nor unique
            // constraints apply to it.
            return None;
        }
        s.push_str(&serde_json::to_string(v).unwrap_or_default());
        s.push('\u{1f}');
    }
    Some(s)
}

fn changed(u: &crate::Update, cols: &[usize]) -> bool {
    cols.iter().any(|c| u.changed.contains(c))
}

pub(crate) fn order(tables: &[TablePlan], parents_first: &[usize]) -> Result<Ordered, PlanError> {
    // Node ids.
    let mut ops = Vec::new();
    let mut id: HashMap<Op, usize> = HashMap::new();
    for (t, tp) in tables.iter().enumerate() {
        for (kind, n) in [
            (StepKind::Insert, tp.inserts.len()),
            (StepKind::Update, tp.updates.len()),
            (StepKind::Delete, tp.deletes.len()),
        ] {
            for row in 0..n {
                let op = Op { table: t, kind, row };
                id.insert(op, ops.len());
                ops.push(op);
            }
        }
    }
    let mut edges: Vec<(usize, usize, Why)> = Vec::new();

    // Foreign keys.
    for (c, child) in tables.iter().enumerate() {
        for fk in &child.foreign_keys {
            let Some(parent) = tables.get(fk.ref_table) else { continue };
            let p = fk.ref_table;
            let mut inserted: HashMap<String, usize> = HashMap::new();
            for (i, row) in parent.inserts.iter().enumerate() {
                if let Some(k) = tuple(row, &fk.ref_columns) {
                    inserted.insert(k, id[&Op { table: p, kind: StepKind::Insert, row: i }]);
                }
            }
            let mut deleted: HashMap<String, usize> = HashMap::new();
            for (i, row) in parent.deletes.iter().enumerate() {
                if let Some(k) = tuple(row, &fk.ref_columns) {
                    deleted.insert(k, id[&Op { table: p, kind: StepKind::Delete, row: i }]);
                }
            }
            let why = Why::ForeignKey { deferrable: fk.deferrable };
            for (i, row) in child.inserts.iter().enumerate() {
                let me = id[&Op { table: c, kind: StepKind::Insert, row: i }];
                if let Some(&parent_op) = tuple(row, &fk.columns).and_then(|k| inserted.get(&k)) {
                    edges.push((parent_op, me, why));
                }
            }
            for (i, u) in child.updates.iter().enumerate() {
                if !changed(u, &fk.columns) {
                    continue;
                }
                let me = id[&Op { table: c, kind: StepKind::Update, row: i }];
                if let Some(&parent_op) = tuple(&u.new, &fk.columns).and_then(|k| inserted.get(&k)) {
                    edges.push((parent_op, me, why));
                }
                if let Some(&parent_op) = tuple(&u.old, &fk.columns).and_then(|k| deleted.get(&k)) {
                    edges.push((me, parent_op, why));
                }
            }
            for (i, row) in child.deletes.iter().enumerate() {
                let me = id[&Op { table: c, kind: StepKind::Delete, row: i }];
                if let Some(&parent_op) = tuple(row, &fk.columns).and_then(|k| deleted.get(&k))
                    && parent_op != me
                {
                    edges.push((me, parent_op, why));
                }
            }
        }
    }

    // Unique constraints: release before claim.
    for (t, tp) in tables.iter().enumerate() {
        for cols in &tp.unique {
            let mut released: HashMap<String, Vec<usize>> = HashMap::new();
            for (i, row) in tp.deletes.iter().enumerate() {
                if let Some(k) = tuple(row, cols) {
                    released.entry(k).or_default().push(id[&Op { table: t, kind: StepKind::Delete, row: i }]);
                }
            }
            for (i, u) in tp.updates.iter().enumerate() {
                if changed(u, cols)
                    && let Some(k) = tuple(&u.old, cols)
                {
                    released.entry(k).or_default().push(id[&Op { table: t, kind: StepKind::Update, row: i }]);
                }
            }
            let mut claim = |k: Option<String>, me: usize| {
                if let Some(rs) = k.and_then(|k| released.get(&k)) {
                    for &r in rs {
                        if r != me {
                            edges.push((r, me, Why::Unique));
                        }
                    }
                }
            };
            for (i, row) in tp.inserts.iter().enumerate() {
                claim(tuple(row, cols), id[&Op { table: t, kind: StepKind::Insert, row: i }]);
            }
            for (i, u) in tp.updates.iter().enumerate() {
                if changed(u, cols) {
                    claim(tuple(&u.new, cols), id[&Op { table: t, kind: StepKind::Update, row: i }]);
                }
            }
        }
    }

    // Kahn's algorithm with a priority that reproduces the phase order.
    let rank: HashMap<usize, usize> = parents_first.iter().enumerate().map(|(r, &t)| (t, r)).collect();
    let n_tables = tables.len();
    let priority = |op: &Op| -> Priority {
        let r = rank.get(&op.table).copied().unwrap_or(0);
        match op.kind {
            StepKind::Insert => (0, r, op.table, op.row),
            StepKind::Update => (1, r, op.table, op.row),
            StepKind::Delete => (2, n_tables - r, op.table, op.row),
        }
    };
    let mut out_edges: Vec<Vec<(usize, Why)>> = vec![Vec::new(); ops.len()];
    let mut indegree = vec![0usize; ops.len()];
    edges.sort_unstable_by_key(|e| (e.0, e.1));
    edges.dedup_by_key(|e| (e.0, e.1));
    for &(a, b, why) in &edges {
        out_edges[a].push((b, why));
        indegree[b] += 1;
    }
    let mut ready: BinaryHeap<Reverse<(Priority, usize)>> =
        (0..ops.len()).filter(|&i| indegree[i] == 0).map(|i| Reverse((priority(&ops[i]), i))).collect();
    let mut done = vec![false; ops.len()];
    let mut sequence = Vec::with_capacity(ops.len());
    let mut requires_deferred = false;
    while sequence.len() < ops.len() {
        let next = match ready.pop() {
            Some(Reverse((_, i))) => i,
            None => {
                // Stalled: everything left waits on a cycle.
                let remaining: Vec<usize> = (0..ops.len()).filter(|&i| !done[i]).collect();
                let cycle = cycle_in(&remaining, &out_edges);
                let deferrable =
                    cycle_edges(&cycle, &out_edges).iter().all(|w| matches!(w, Why::ForeignKey { deferrable: true }));
                if !deferrable {
                    return Err(PlanError::RowCycle(describe(&cycle, &ops, tables, &out_edges)));
                }
                requires_deferred = true;
                // Break the cycle at its earliest-priority member.
                *cycle.iter().min_by_key(|&&i| priority(&ops[i])).unwrap_or(&remaining[0])
            }
        };
        if done[next] {
            continue;
        }
        done[next] = true;
        sequence.push(next);
        for &(b, _) in &out_edges[next] {
            indegree[b] = indegree[b].saturating_sub(1);
            if indegree[b] == 0 && !done[b] {
                ready.push(Reverse((priority(&ops[b]), b)));
            }
        }
    }

    // Consecutive operations of one table and kind form one step.
    let mut steps: Vec<Step> = Vec::new();
    for i in sequence {
        let op = ops[i];
        match steps.last_mut() {
            Some(s) if s.table == op.table && s.kind == op.kind => s.rows.push(op.row),
            _ => steps.push(Step { table: op.table, kind: op.kind, rows: vec![op.row] }),
        }
    }
    Ok(Ordered { steps, requires_deferred })
}

/// Nodes of one non-trivial strongly connected component among `remaining`.
fn cycle_in(remaining: &[usize], out_edges: &[Vec<(usize, Why)>]) -> Vec<usize> {
    let local: HashMap<usize, usize> = remaining.iter().enumerate().map(|(l, &g)| (g, l)).collect();
    let mut edges = Vec::new();
    for &g in remaining {
        for &(b, _) in &out_edges[g] {
            if let Some(&lb) = local.get(&b) {
                edges.push((local[&g], lb));
            }
        }
    }
    graph::tarjan_scc(remaining.len(), &edges)
        .into_iter()
        .find(|c| c.len() > 1)
        .map(|c| c.into_iter().map(|l| remaining[l]).collect())
        .unwrap_or_else(|| remaining.to_vec())
}

fn cycle_edges(cycle: &[usize], out_edges: &[Vec<(usize, Why)>]) -> Vec<Why> {
    cycle.iter().flat_map(|&a| out_edges[a].iter().filter(|(b, _)| cycle.contains(b)).map(|&(_, w)| w)).collect()
}

fn describe(cycle: &[usize], ops: &[Op], tables: &[TablePlan], out_edges: &[Vec<(usize, Why)>]) -> String {
    let kinds = cycle_edges(cycle, out_edges);
    let reason = if kinds.contains(&Why::Unique) { "a unique value is swapped" } else { "rows reference each other" };
    let shown: Vec<String> = cycle
        .iter()
        .take(4)
        .map(|&i| {
            let op = ops[i];
            let tp = &tables[op.table];
            let row = match op.kind {
                StepKind::Insert => &tp.inserts[op.row],
                StepKind::Update => &tp.updates[op.row].old,
                StepKind::Delete => &tp.deletes[op.row],
            };
            let key: Vec<String> = row[..tp.key_len].iter().map(ToString::to_string).collect();
            format!("{} {} ({})", format!("{:?}", op.kind).to_lowercase(), tp.table, key.join(", "))
        })
        .collect();
    let more = if cycle.len() > 4 { format!(" and {} more", cycle.len() - 4) } else { String::new() };
    format!("{reason}: {}{more}", shown.join(" ↔ "))
}
