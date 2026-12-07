//! Expectations about *which* differences are allowed.
//!
//! A masked or anonymised copy of production should differ from it only in
//! the masked columns, in every row, and nowhere else. `--expect-changed-columns
//! users.email,users.phone,*.ssn` turns the diff into that check: rows added
//! or removed, a change in any other column, a table that could not be
//! compared, or a masked column that changed in no row (masking did not run)
//! breaks the expectation. How many rows of each masked column changed is
//! reported, so a share far below 100 % (real values left behind) is visible,
//! and `--min-changed-share` can fail on it.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::report::{TableReport, TableStatus};

/// One `table.column` rule. `table` may be schema-qualified or `*`, `column`
/// may be `*`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub table: String,
    pub column: String,
}

impl Rule {
    fn table_matches(&self, table: &str) -> bool {
        self.table == "*" || table == self.table || table.ends_with(&format!(".{}", self.table))
    }

    fn matches(&self, table: &str, column: &str) -> bool {
        self.table_matches(table) && (self.column == "*" || self.column == column)
    }
}

impl std::fmt::Display for Rule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.table, self.column)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Expectation {
    pub changed_columns: Vec<Rule>,
    /// Fail when an expected column changed in less than this share of the
    /// rows present on both sides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_changed_share: Option<f64>,
}

impl Expectation {
    /// Parses `table.column` items, comma-separated, from each argument.
    pub fn parse(specs: &[String], min_changed_share: Option<f64>) -> Result<Self, String> {
        let mut changed_columns = Vec::new();
        for item in specs.iter().flat_map(|s| s.split(',')).map(str::trim).filter(|s| !s.is_empty()) {
            let Some((table, column)) = item.rsplit_once('.') else {
                return Err(format!("{item:?} is not table.column"));
            };
            if table.is_empty() || column.is_empty() {
                return Err(format!("{item:?} is not table.column"));
            }
            changed_columns.push(Rule { table: table.to_owned(), column: column.to_owned() });
        }
        if changed_columns.is_empty() {
            return Err("no table.column given".into());
        }
        if let Some(share) = min_changed_share
            && !(0.0..=1.0).contains(&share)
        {
            return Err(format!("--min-changed-share {share} is not between 0 and 1"));
        }
        Ok(Self { changed_columns, min_changed_share })
    }

    pub fn check(&self, tables: &[TableReport]) -> Outcome {
        let mut violations = Vec::new();
        let mut coverage = Vec::new();
        let mut used = BTreeSet::new();
        for t in tables {
            match &t.status {
                TableStatus::MissingInSource | TableStatus::MissingInTarget => {
                    violations.push(Violation { table: t.table.clone(), kind: ViolationKind::TableMissing });
                    continue;
                }
                TableStatus::Skipped(reason) => {
                    violations.push(Violation {
                        table: t.table.clone(),
                        kind: ViolationKind::NotCompared { reason: reason.clone() },
                    });
                    continue;
                }
                TableStatus::Compared => {}
            }
            if t.only_in_source > 0 {
                violations.push(Violation {
                    table: t.table.clone(),
                    kind: ViolationKind::RowsOnlyInSource { rows: t.only_in_source },
                });
            }
            if t.only_in_target > 0 {
                violations.push(Violation {
                    table: t.table.clone(),
                    kind: ViolationKind::RowsOnlyInTarget { rows: t.only_in_target },
                });
            }
            for (column, rows) in &t.column_changes {
                if !self.changed_columns.iter().any(|r| r.matches(&t.table, column)) {
                    violations.push(Violation {
                        table: t.table.clone(),
                        kind: ViolationKind::UnexpectedColumn { column: column.clone(), rows: *rows },
                    });
                }
            }
            let both = t.equal + t.changed;
            for column in &t.compared_columns {
                let Some((index, rule)) =
                    self.changed_columns.iter().enumerate().find(|(_, r)| r.matches(&t.table, column))
                else {
                    continue;
                };
                // `table.*` allows changes; it does not demand them.
                if rule.column == "*" {
                    used.insert(index);
                    continue;
                }
                used.insert(index);
                let changed = t.column_changes.iter().find(|(c, _)| c == column).map_or(0, |(_, n)| *n);
                let share = if both == 0 { None } else { Some(changed as f64 / both as f64) };
                coverage.push(Coverage { table: t.table.clone(), column: column.clone(), changed, rows: both, share });
                if both > 0 && changed == 0 {
                    violations.push(Violation {
                        table: t.table.clone(),
                        kind: ViolationKind::ExpectedColumnUnchanged { column: column.clone() },
                    });
                } else if let (Some(min), Some(share)) = (self.min_changed_share, share)
                    && share < min
                {
                    violations.push(Violation {
                        table: t.table.clone(),
                        kind: ViolationKind::BelowShare { column: column.clone(), share, min },
                    });
                }
            }
        }
        let unmatched = self
            .changed_columns
            .iter()
            .enumerate()
            .filter(|(i, r)| !used.contains(i) && r.table != "*")
            .map(|(_, r)| r.to_string())
            .collect();
        let holds = violations.is_empty();
        Outcome { expectation: self.clone(), holds, violations, coverage, unmatched_rules: unmatched }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub expectation: Expectation,
    pub holds: bool,
    pub violations: Vec<Violation>,
    /// Per expected column: rows changed of rows present on both sides.
    pub coverage: Vec<Coverage>,
    /// Rules that matched no compared column (a typo, or a table not read).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmatched_rules: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Coverage {
    pub table: String,
    pub column: String,
    pub changed: u64,
    pub rows: u64,
    pub share: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Violation {
    pub table: String,
    #[serde(flatten)]
    pub kind: ViolationKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ViolationKind {
    UnexpectedColumn { column: String, rows: u64 },
    RowsOnlyInSource { rows: u64 },
    RowsOnlyInTarget { rows: u64 },
    TableMissing,
    NotCompared { reason: String },
    ExpectedColumnUnchanged { column: String },
    BelowShare { column: String, share: f64, min: f64 },
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let t = &self.table;
        match &self.kind {
            ViolationKind::UnexpectedColumn { column, rows } => {
                write!(f, "{t}.{column} changed in {rows} row(s) but is not expected to change")
            }
            ViolationKind::RowsOnlyInSource { rows } => write!(f, "{t}: {rows} row(s) only in source"),
            ViolationKind::RowsOnlyInTarget { rows } => write!(f, "{t}: {rows} row(s) only in target"),
            ViolationKind::TableMissing => write!(f, "{t}: table missing on one side"),
            ViolationKind::NotCompared { reason } => write!(f, "{t}: not compared ({reason})"),
            ViolationKind::ExpectedColumnUnchanged { column } => {
                write!(f, "{t}.{column} is expected to change but no row differs: was the copy masked?")
            }
            ViolationKind::BelowShare { column, share, min } => write!(
                f,
                "{t}.{column} changed in {:.1} % of rows, below {:.1} %: real values may remain",
                share * 100.0,
                min * 100.0
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(name: &str, equal: u64, changed: u64, cols: &[(&str, u64)], compared: &[&str]) -> TableReport {
        let mut t = TableReport::new(name.into(), TableStatus::Compared);
        t.equal = equal;
        t.changed = changed;
        t.column_changes = cols.iter().map(|(c, n)| ((*c).into(), *n)).collect();
        t.compared_columns = compared.iter().map(|c| (*c).into()).collect();
        t
    }

    #[test]
    fn masked_columns_only_holds_and_reports_coverage() {
        let e = Expectation::parse(&["users.email, users.phone".into(), "*.ssn".into()], None).expect("test value");
        let tables = [
            table("public.users", 2, 98, &[("email", 98), ("phone", 60)], &["id", "email", "phone"]),
            table("public.payroll", 0, 10, &[("ssn", 10)], &["id", "ssn", "amount"]),
            table("public.orders", 50, 0, &[], &["id", "total"]),
        ];
        let o = e.check(&tables);
        assert!(o.holds, "{:?}", o.violations);
        let email = o.coverage.iter().find(|c| c.column == "email").expect("test value");
        assert_eq!((email.changed, email.rows), (98, 100));
        assert!(o.unmatched_rules.is_empty());
        let strict = Expectation::parse(&["users.email,users.phone,*.ssn".into()], Some(0.9)).expect("test value");
        let o = strict.check(&tables);
        assert!(!o.holds);
        assert_eq!(o.violations.len(), 1);
        assert!(o.violations[0].to_string().contains("users.phone changed in 60.0 % of rows"));
    }

    #[test]
    fn any_other_difference_breaks_the_expectation() {
        let e = Expectation::parse(&["users.email".into(), "users.name".into()], None).expect("test value");
        let mut users = table("users", 0, 10, &[("email", 10), ("salary", 3)], &["id", "email", "name", "salary"]);
        users.only_in_target = 2;
        let o = e.check(&[
            users,
            TableReport::new("audit".into(), TableStatus::MissingInTarget),
            TableReport::new("logs".into(), TableStatus::Skipped("no key".into())),
        ]);
        let text: Vec<String> = o.violations.iter().map(ToString::to_string).collect();
        assert!(text.iter().any(|v| v == "users.salary changed in 3 row(s) but is not expected to change"));
        assert!(text.iter().any(|v| v == "users: 2 row(s) only in target"));
        assert!(text.iter().any(|v| v.starts_with("users.name is expected to change but no row differs")));
        assert!(text.iter().any(|v| v == "audit: table missing on one side"));
        assert!(text.iter().any(|v| v == "logs: not compared (no key)"));
    }

    #[test]
    fn rules_parse_and_typos_surface() {
        assert!(Expectation::parse(&["email".into()], None).is_err());
        assert!(Expectation::parse(&["users.email".into()], Some(1.5)).is_err());
        let e = Expectation::parse(&["sales.users.email,users.emial,audit.*".into()], None).expect("test value");
        assert_eq!(e.changed_columns[0], Rule { table: "sales.users".into(), column: "email".into() });
        let o = e.check(&[table("sales.users", 1, 1, &[("email", 1)], &["id", "email"])]);
        assert_eq!(o.unmatched_rules, vec!["users.emial".to_owned(), "audit.*".to_owned()]);
    }
}
