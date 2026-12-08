//! Pairing two tables' columns and comparing their rows.

use std::cmp::Ordering;

use crate::catalog::Table;
use crate::codec::{canonical_eq, key_cmp};
use crate::normalize::{ColumnRule, comparison_type, prepare};
use crate::profile::Profile;
use crate::value::{LogicalType, Value};

/// One column present on both sides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnPair {
    pub name: String,
    pub source_type: LogicalType,
    pub target_type: LogicalType,
    pub rule: ColumnRule,
}

/// Error building a comparator for a table pair.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PairError {
    #[error("table has no primary key; name a unique, non-null key with --key")]
    NoKey,
    #[error("key column {0:?} does not exist on both sides")]
    MissingKeyColumn(String),
}

/// Compares rows of one table pair. Rows handed to it are projections in
/// [`RowComparator::columns`] order (see [`RowComparator::column_names`]).
#[derive(Clone, Debug)]
pub struct RowComparator {
    columns: Vec<ColumnPair>,
    key_positions: Vec<usize>,
    profile: Profile,
    /// Columns only the source has (cannot be compared).
    pub source_only_columns: Vec<String>,
    /// Columns only the target has (cannot be compared).
    pub target_only_columns: Vec<String>,
}

/// Outcome of comparing two rows with the same key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowOutcome {
    Equal,
    /// Indices (into the column pairs) of the columns that differ.
    Changed(Vec<usize>),
}

impl RowComparator {
    /// Pairs columns by name. `key` overrides the primary key.
    pub fn new(source: &Table, target: &Table, key: Option<&[String]>, profile: &Profile) -> Result<Self, PairError> {
        let key: Vec<String> = match key {
            Some(k) if !k.is_empty() => k.to_vec(),
            _ if !source.primary_key.is_empty() => source.primary_key.clone(),
            _ if !target.primary_key.is_empty() => target.primary_key.clone(),
            _ => return Err(PairError::NoKey),
        };
        let mut columns = Vec::new();
        let mut source_only_columns = Vec::new();
        // Key columns first, in key order, so keys are a prefix of every row.
        let ordered = key
            .iter()
            .map(String::as_str)
            .chain(source.columns.iter().map(|c| c.name.as_str()).filter(|n| !key.iter().any(|k| k == n)));
        for name in ordered {
            let Some(s) = source.column(name) else {
                return Err(PairError::MissingKeyColumn(name.to_owned()));
            };
            let Some(t) = target.column(name) else {
                if key.iter().any(|k| k == name) {
                    return Err(PairError::MissingKeyColumn(name.to_owned()));
                }
                source_only_columns.push(name.to_owned());
                continue;
            };
            let is_key = key.iter().any(|k| k == name);
            columns.push(ColumnPair {
                name: name.to_owned(),
                source_type: s.logical,
                target_type: t.logical,
                rule: ColumnRule {
                    compare_as: comparison_type(s.logical, t.logical, profile),
                    fixed_char: s.fixed_char || t.fixed_char,
                    is_key,
                },
            });
        }
        let target_only_columns =
            target.columns.iter().filter(|c| source.column(&c.name).is_none()).map(|c| c.name.clone()).collect();
        Ok(Self {
            key_positions: (0..key.len()).collect(),
            columns,
            profile: profile.clone(),
            source_only_columns,
            target_only_columns,
        })
    }

    pub fn columns(&self) -> &[ColumnPair] {
        &self.columns
    }

    pub fn column_names(&self) -> Vec<String> {
        self.columns.iter().map(|c| c.name.clone()).collect()
    }

    pub fn key_len(&self) -> usize {
        self.key_positions.len()
    }

    pub fn key_names(&self) -> Vec<String> {
        self.columns[..self.key_len()].iter().map(|c| c.name.clone()).collect()
    }

    pub fn profile(&self) -> &Profile {
        &self.profile
    }

    /// Normalised key of a raw row.
    pub fn key(&self, raw: &[Value]) -> Vec<Value> {
        self.key_positions.iter().map(|&i| prepare(&raw[i], &self.columns[i].rule, &self.profile).value).collect()
    }

    /// Orders two normalised keys.
    pub fn cmp_keys(&self, a: &[Value], b: &[Value]) -> Ordering {
        key_cmp(a, b)
    }

    /// Compares two raw rows that share a key. `coercion_failures` is
    /// incremented per column whose value could not be read as the
    /// comparison type.
    pub fn compare(&self, source: &[Value], target: &[Value], coercion_failures: &mut [u64]) -> RowOutcome {
        let mut changed = Vec::new();
        for (i, col) in self.columns.iter().enumerate().skip(self.key_len()) {
            // Identical raw values prepare identically: one side is enough
            // to learn whether the value could be read as the comparison type.
            if source[i] == target[i] {
                if prepare(&source[i], &col.rule, &self.profile).coercion_failed {
                    coercion_failures[i] += 1;
                }
                continue;
            }
            let a = prepare(&source[i], &col.rule, &self.profile);
            let b = prepare(&target[i], &col.rule, &self.profile);
            if a.coercion_failed || b.coercion_failed {
                coercion_failures[i] += 1;
            }
            if !canonical_eq(&a.value, &b.value) {
                changed.push(i);
            }
        }
        if changed.is_empty() { RowOutcome::Equal } else { RowOutcome::Changed(changed) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Column, TableName};

    fn col(name: &str, logical: LogicalType) -> Column {
        Column {
            name: name.into(),
            type_name: format!("{logical:?}"),
            logical,
            nullable: true,
            fixed_char: false,
            generated: false,
            identity_always: false,
            declared_type: None,
        }
    }

    fn table(cols: Vec<Column>, pk: &[&str]) -> Table {
        Table {
            name: TableName::new(None, "t"),
            columns: cols,
            primary_key: pk.iter().map(|s| (*s).to_owned()).collect(),
            foreign_keys: vec![],
            unique: vec![],
        }
    }

    #[test]
    fn pairs_columns_key_first_and_reports_extras() {
        let s = table(
            vec![col("name", LogicalType::Text), col("id", LogicalType::Int), col("legacy", LogicalType::Text)],
            &["id"],
        );
        let t = table(
            vec![col("id", LogicalType::Int), col("name", LogicalType::Text), col("added", LogicalType::Bool)],
            &["id"],
        );
        let c = RowComparator::new(&s, &t, None, &Profile::strict()).expect("pair");
        assert_eq!(c.column_names(), ["id", "name"]);
        assert_eq!(c.source_only_columns, ["legacy"]);
        assert_eq!(c.target_only_columns, ["added"]);
    }

    #[test]
    fn detects_changed_columns() {
        let s =
            table(vec![col("id", LogicalType::Int), col("a", LogicalType::Text), col("b", LogicalType::Int)], &["id"]);
        let c = RowComparator::new(&s, &s, None, &Profile::strict()).expect("pair");
        let mut fails = vec![0; 3];
        let left = [Value::Int(1), Value::Text("x".into()), Value::Int(2)];
        let right = [Value::Int(1), Value::Text("x".into()), Value::Int(3)];
        assert_eq!(c.compare(&left, &right, &mut fails), RowOutcome::Changed(vec![2]));
        assert_eq!(c.compare(&left, &left, &mut fails), RowOutcome::Equal);
    }

    #[test]
    fn no_key_is_an_error() {
        let s = table(vec![col("a", LogicalType::Text)], &[]);
        assert_eq!(RowComparator::new(&s, &s, None, &Profile::strict()).err(), Some(PairError::NoKey));
    }
}
