//! Segment attribution: which values of which columns concentrate the
//! differences (`country = 'DE'` holds 41 of 52 changed rows).
//!
//! While a table is compared, the values of every low-cardinality candidate
//! column are counted over the differing rows. Afterwards each side counts
//! the same columns over the whole table (`GROUP BY`, done inside the
//! databases). A value is reported when its share of the differences is
//! large, its difference rate is far above the table's, and the excess is
//! statistically clear (z ≥ 3 against a binomial with the table's rate), so
//! a slice that is merely big is not mistaken for a cause.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use trueup_connect::Connection;
use trueup_core::codec::encode;
use trueup_core::normalize::prepare;
use trueup_core::row::RowComparator;
use trueup_core::{LogicalType, Table, Value};

use crate::Result;

/// Distinct differing values tracked per column before giving up on it.
const MAX_DIFF_VALUES: usize = 50;
/// Distinct values per column fetched from each database.
const MAX_TABLE_VALUES: usize = 1000;
/// Columns checked per table (the ones with the fewest differing values).
const MAX_COLUMNS: usize = 8;

/// One concentrated slice.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Slice {
    pub column: String,
    /// The value as text (display form).
    pub value: String,
    /// Differing rows with this value.
    pub differing: u64,
    /// Rows with this value (larger side).
    pub rows: u64,
    /// `differing / all differing rows`.
    pub share: f64,
    /// Difference rate in the slice divided by the table's rate.
    pub lift: f64,
}

/// Canonical value bytes → (first raw value seen, differing rows).
type ValueCounts = HashMap<Vec<u8>, (Value, u64)>;

/// Counts values of candidate columns over differing rows.
#[derive(Debug)]
pub(crate) struct Tracker {
    /// Per comparator column: `None` when not a candidate (or abandoned).
    cols: Vec<Option<ValueCounts>>,
    pub(crate) differing: u64,
}

fn candidate(t: LogicalType) -> bool {
    matches!(t, LogicalType::Text | LogicalType::Bool | LogicalType::Int | LogicalType::Date)
}

impl Tracker {
    pub(crate) fn new(cmp: &RowComparator) -> Self {
        let single_key = cmp.key_len() == 1;
        let cols = cmp
            .columns()
            .iter()
            .enumerate()
            .map(|(i, c)| {
                // A single-column key is unique: every slice is one row.
                let unique = single_key && i == 0;
                (!unique && candidate(c.source_type) && candidate(c.target_type)).then(HashMap::new)
            })
            .collect();
        Self { cols, differing: 0 }
    }

    /// Records one differing row (source values when the row exists there).
    pub(crate) fn record(&mut self, cmp: &RowComparator, row: &[Value]) {
        self.differing += 1;
        for (i, slot) in self.cols.iter_mut().enumerate() {
            let Some(map) = slot else { continue };
            let v = prepare(&row[i], &cmp.columns()[i].rule, cmp.profile()).value;
            let entry = map.entry(encode(&v)).or_insert_with(|| (row[i].clone(), 0));
            entry.1 += 1;
            if map.len() > MAX_DIFF_VALUES {
                *slot = None;
            }
        }
    }
}

/// Runs the whole-table counts and returns the concentrated slices.
pub(crate) async fn attribute(
    source: &mut Connection,
    target: &mut Connection,
    s: &Table,
    t: &Table,
    cmp: &RowComparator,
    tracker: Tracker,
    table_rows: u64,
) -> Result<Vec<Slice>> {
    let total_diff = tracker.differing;
    if total_diff < 3 || table_rows == 0 {
        return Ok(Vec::new());
    }
    let p = total_diff as f64 / table_rows as f64;
    if p >= 0.5 {
        // Most of the table differs; there is nothing to single out.
        return Ok(Vec::new());
    }
    let mut cols: Vec<(usize, ValueCounts)> =
        tracker.cols.into_iter().enumerate().filter_map(|(i, m)| m.map(|m| (i, m))).collect();
    cols.sort_by_key(|(_, m)| m.len());
    cols.truncate(MAX_COLUMNS);

    let mut out = Vec::new();
    for (i, diffs) in cols {
        let pair = &cmp.columns()[i];
        let (sv, tv) = futures_util::future::try_join(
            source.value_counts(s, &pair.name, MAX_TABLE_VALUES),
            target.value_counts(t, &pair.name, MAX_TABLE_VALUES),
        )
        .await?;
        let (Some(sv), Some(tv)) = (sv, tv) else { continue };
        let index = |values: Vec<(Value, u64)>| -> HashMap<Vec<u8>, u64> {
            let mut m = HashMap::new();
            for (v, n) in values {
                *m.entry(encode(&prepare(&v, &pair.rule, cmp.profile()).value)).or_insert(0) += n;
            }
            m
        };
        let (sc, tc) = (index(sv), index(tv));
        for (k, (value, d)) in diffs {
            let rows = sc.get(&k).copied().unwrap_or(0).max(tc.get(&k).copied().unwrap_or(0)).max(d);
            let share = d as f64 / total_diff as f64;
            let rate = d as f64 / rows as f64;
            let lift = rate / p;
            let expected = rows as f64 * p;
            let z = (d as f64 - expected) / (expected * (1.0 - p)).sqrt().max(f64::MIN_POSITIVE);
            if d >= 2 && share >= 0.2 && lift >= 2.0 && z >= 3.0 {
                out.push(Slice {
                    column: pair.name.clone(),
                    value: value.to_string(),
                    differing: d,
                    rows,
                    share,
                    lift,
                });
            }
        }
    }
    out.sort_by(|a, b| b.share.total_cmp(&a.share).then(b.lift.total_cmp(&a.lift)));
    out.truncate(5);
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn z_score_separates_cause_from_size() {
        // 1 000 000 rows, 100 differ (p = 1e-4). A slice holding half the
        // table and half the differences is not a cause; a 1 000-row slice
        // with 60 of them is.
        let p = 100.0 / 1_000_000.0;
        let z = |d: f64, n: f64| (d - n * p) / (n * p * (1.0 - p)).sqrt();
        assert!(z(50.0, 500_000.0) < 3.0);
        assert!(z(60.0, 1_000.0) > 3.0);
    }
}
