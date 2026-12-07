//! Breaking unique swaps with a temporary value (opt-in).
//!
//! Two rows that exchange a unique value (`a: x → y`, `b: y → x`) have no
//! statement order: whichever runs first collides with the other. With
//! [`PlanOptions::park_unique_swaps`], one update of the cycle is split in
//! two: the row first moves to a temporary value that no planned row uses
//! (`a: x → t`), which releases `x`; the rest of the cycle runs; then the
//! row takes its final value (`a: t → y`). Both halves are ordinary guarded
//! updates, so the plan's inverse and its hash work unchanged.
//!
//! The temporary value is `NULL` when the column allows it (unique
//! constraints ignore `NULL`), and otherwise an out-of-the-way value of the
//! column's type: the lowest integers of its range (the highest when
//! unsigned), a `~trueup.park.N` text that fits the declared length, or a
//! UUID of `ff` bytes. It is checked against every value of the plan; a row
//! outside the plan holding the same value would make the apply fail on the
//! constraint, and the apply's transaction rolls everything back.

use std::collections::HashSet;

use trueup_core::{Catalog, LogicalType, Value};

use crate::Plan;
use crate::order::Op;

/// How a plan may be built.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlanOptions {
    /// Break cycles of unique constraints (rows swapping unique values) by
    /// parking one row of each cycle on a temporary value. Off by default:
    /// the plan then holds values neither database has, if only between two
    /// statements of one transaction.
    pub park_unique_swaps: bool,
}

#[derive(Clone, Debug)]
struct ColumnInfo {
    nullable: bool,
    logical: LogicalType,
    type_name: String,
}

pub(crate) struct Parker {
    /// Per plan table, per plan column.
    columns: Vec<Vec<Option<ColumnInfo>>>,
    engine: String,
    counter: u32,
    budget: usize,
}

impl Parker {
    pub fn new(plan: &Plan, catalog: &Catalog) -> Self {
        let columns = plan
            .tables
            .iter()
            .map(|tp| {
                let meta = catalog.find(&tp.table);
                tp.columns
                    .iter()
                    .map(|c| {
                        let col = meta?.columns.iter().find(|m| m.name == c.name)?;
                        Some(ColumnInfo {
                            nullable: col.nullable,
                            logical: col.logical,
                            type_name: col.type_name.to_lowercase(),
                        })
                    })
                    .collect()
            })
            .collect();
        let budget = plan.tables.iter().map(|t| t.updates.len()).sum();
        Self { columns, engine: plan.target.engine.to_lowercase(), counter: 0, budget }
    }

    /// Splits one update of `cycle`. `Err` says why none could be.
    pub fn park(&mut self, plan: &mut Plan, cycle: &[Op]) -> Result<(), String> {
        if self.budget == 0 {
            return Err("too many unique cycles to park".into());
        }
        let mut reason = String::from("the rows of the cycle are inserts or deletes, which cannot be parked");
        for op in cycle.iter().filter(|o| o.kind == crate::StepKind::Update) {
            let tp = &plan.tables[op.table];
            let u = &tp.updates[op.row];
            let mut cols: Vec<usize> = tp
                .unique
                .iter()
                .filter(|cs| cs.iter().any(|c| u.changed.contains(c)))
                .flat_map(|cs| cs.iter().copied().filter(|c| u.changed.contains(c)))
                .collect();
            cols.sort_unstable();
            cols.dedup();
            if cols.is_empty() {
                continue;
            }
            let mut parked = u.old.clone();
            let mut ok = true;
            for &c in &cols {
                match self.temporary(plan, op.table, c) {
                    Some(v) => parked[c] = v,
                    None => {
                        let name = &tp.columns[c].name;
                        reason = format!("column {name} of {} has no temporary value to park on", tp.table);
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            let tp = &mut plan.tables[op.table];
            let original = tp.updates[op.row].clone();
            tp.updates[op.row] = crate::Update { old: original.old, new: parked.clone(), changed: cols };
            tp.updates.push(crate::Update { old: parked, new: original.new, changed: original.changed });
            self.budget -= 1;
            return Ok(());
        }
        Err(reason)
    }

    fn temporary(&mut self, plan: &Plan, table: usize, col: usize) -> Option<Value> {
        let info = self.columns.get(table)?.get(col)?.as_ref()?.clone();
        if info.nullable {
            return Some(Value::Null);
        }
        let tp = &plan.tables[table];
        let used: HashSet<String> = tp
            .inserts
            .iter()
            .chain(&tp.deletes)
            .map(|r| &r[col])
            .chain(tp.updates.iter().flat_map(|u| [&u.old[col], &u.new[col]]))
            .map(|v| serde_json::to_string(v).unwrap_or_default())
            .collect();
        for _ in 0..1000 {
            self.counter += 1;
            let candidate = self.candidate(&info, self.counter)?;
            if !used.contains(&serde_json::to_string(&candidate).unwrap_or_default()) {
                return Some(candidate);
            }
        }
        None
    }

    fn candidate(&self, info: &ColumnInfo, n: u32) -> Option<Value> {
        let t = info.type_name.as_str();
        match info.logical {
            LogicalType::Int => {
                let unsigned = t.contains("unsigned");
                let bits = if self.engine == "sqlite" {
                    64
                } else if t.contains("tinyint") {
                    8
                } else if t.contains("smallint") || t == "int2" {
                    16
                } else if t.contains("mediumint") {
                    24
                } else if t.contains("bigint") || t == "int8" {
                    64
                } else if t.contains("int") || t.contains("serial") {
                    if t.contains("bigserial") { 64 } else { 32 }
                } else {
                    return None;
                };
                let n = i128::from(n);
                Some(Value::Int(if unsigned { (1i128 << bits) - n } else { -(1i128 << (bits - 1)) + n - 1 }))
            }
            LogicalType::Text | LogicalType::Bytes => {
                let max = declared_length(t);
                let text = [format!("~trueup.park.{n}"), format!("~{n}")]
                    .into_iter()
                    .find(|s| max.is_none_or(|m| s.chars().count() <= m))?;
                Some(if info.logical == LogicalType::Text {
                    Value::Text(text)
                } else {
                    Value::Bytes(text.into_bytes())
                })
            }
            LogicalType::Uuid => {
                let mut b = [0xffu8; 16];
                b[12..].copy_from_slice(&n.to_be_bytes());
                Some(Value::Uuid(b))
            }
            _ => None,
        }
    }
}

/// `varchar(40)`, `character varying(40)`, `char(8)` → the length.
fn declared_length(type_name: &str) -> Option<usize> {
    let open = type_name.find('(')?;
    let close = type_name[open..].find(')')? + open;
    type_name[open + 1..close].split(',').next()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::declared_length;

    #[test]
    fn lengths() {
        assert_eq!(declared_length("character varying(40)"), Some(40));
        assert_eq!(declared_length("varchar(5)"), Some(5));
        assert_eq!(declared_length("text"), None);
    }
}
