//! Diff reports and their renderings (ARCHITECTURE.md §10).

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use trueup_core::{Profile, Value};
use trueup_plan::Endpoint;

pub const REPORT_FORMAT: &str = "trueup.report/1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "reason")]
pub enum TableStatus {
    Compared,
    /// Present in the source only.
    MissingInTarget,
    /// Present in the target only.
    MissingInSource,
    /// Could not be compared (no key, missing key column, ...).
    Skipped(String),
}

/// A changed row in the sample.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChangedRow {
    pub key: Vec<Value>,
    /// `(column, source raw value, target raw value)`
    pub columns: Vec<(String, Value, Value)>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Samples {
    pub only_in_source: Vec<Vec<Value>>,
    pub only_in_target: Vec<Vec<Value>>,
    pub changed: Vec<ChangedRow>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TableReport {
    pub table: String,
    pub status: TableStatus,
    pub key: Vec<String>,
    pub compared_columns: Vec<String>,
    pub source_only_columns: Vec<String>,
    pub target_only_columns: Vec<String>,
    pub source_rows: u64,
    pub target_rows: u64,
    pub equal: u64,
    pub only_in_source: u64,
    pub only_in_target: u64,
    pub changed: u64,
    /// `(column, rows where it differs)`, non-zero only.
    pub column_changes: Vec<(String, u64)>,
    /// `(column, values that could not be read as the comparison type)`.
    pub coercion_failures: Vec<(String, u64)>,
    pub samples: Samples,
    pub elapsed_ms: u64,
    /// `stream` or `bisect`.
    #[serde(default)]
    pub strategy: String,
    /// Why `--strategy bisect` fell back to streaming this table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy_note: Option<String>,
    /// Key ranges fingerprinted on both sides (`bisect`).
    #[serde(default)]
    pub segments: u64,
    /// Rows that crossed the network (both sides, including boundary keys).
    #[serde(default)]
    pub rows_streamed: u64,
}

impl TableReport {
    pub fn new(table: String, status: TableStatus) -> Self {
        Self {
            table,
            status,
            key: vec![],
            compared_columns: vec![],
            source_only_columns: vec![],
            target_only_columns: vec![],
            source_rows: 0,
            target_rows: 0,
            equal: 0,
            only_in_source: 0,
            only_in_target: 0,
            changed: 0,
            column_changes: vec![],
            coercion_failures: vec![],
            samples: Samples::default(),
            elapsed_ms: 0,
            strategy: String::new(),
            strategy_note: None,
            segments: 0,
            rows_streamed: 0,
        }
    }

    pub fn differs(&self) -> bool {
        match self.status {
            TableStatus::Compared => self.only_in_source + self.only_in_target + self.changed > 0,
            TableStatus::MissingInSource | TableStatus::MissingInTarget => true,
            TableStatus::Skipped(_) => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    pub tables: u64,
    pub tables_differing: u64,
    pub tables_skipped: u64,
    pub rows_compared: u64,
    pub only_in_source: u64,
    pub only_in_target: u64,
    pub changed: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub format: String,
    pub started_at: String,
    pub source: Endpoint,
    pub target: Endpoint,
    pub profile: Profile,
    pub tables: Vec<TableReport>,
    pub totals: Totals,
    pub elapsed_ms: u64,
    /// Notes the user should read (plan limits, sequences, ...).
    #[serde(default)]
    pub notes: Vec<String>,
}

impl Report {
    pub fn has_differences(&self) -> bool {
        self.tables.iter().any(TableReport::differs)
    }

    pub(crate) fn finish(&mut self) {
        let mut t = Totals::default();
        for r in &self.tables {
            t.tables += 1;
            t.tables_differing += u64::from(r.differs());
            t.tables_skipped += u64::from(matches!(r.status, TableStatus::Skipped(_)));
            t.rows_compared += r.source_rows.max(r.target_rows);
            t.only_in_source += r.only_in_source;
            t.only_in_target += r.only_in_target;
            t.changed += r.changed;
        }
        self.totals = t;
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default()
    }

    /// Plain-text summary for terminals.
    pub fn to_text(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "source  {} ({})", self.source.display, self.source.engine);
        let _ = writeln!(s, "target  {} ({})", self.target.display, self.target.engine);
        let _ = writeln!(s, "profile {}\n", self.profile.name);
        let width = self.tables.iter().map(|t| t.table.len()).max().unwrap_or(5).max(5);
        let _ = writeln!(
            s,
            "{:<width$}  {:>10}  {:>10}  {:>10}  {:>10}  status",
            "table", "equal", "+source", "+target", "changed"
        );
        for t in &self.tables {
            let status = match &t.status {
                TableStatus::Compared if t.differs() => "DIFFERS".to_owned(),
                TableStatus::Compared => "ok".to_owned(),
                TableStatus::MissingInTarget => "missing in target".to_owned(),
                TableStatus::MissingInSource => "missing in source".to_owned(),
                TableStatus::Skipped(r) => format!("skipped: {r}"),
            };
            let _ = writeln!(
                s,
                "{:<width$}  {:>10}  {:>10}  {:>10}  {:>10}  {status}",
                t.table, t.equal, t.only_in_source, t.only_in_target, t.changed
            );
            for (c, n) in &t.column_changes {
                let _ = writeln!(s, "{:<width$}    · {c}: {n} row(s) differ", "");
            }
            if t.strategy == "bisect" {
                let _ = writeln!(
                    s,
                    "{:<width$}    · bisect: {} segment(s), {} of {} row(s) streamed",
                    "",
                    t.segments,
                    t.rows_streamed,
                    t.source_rows + t.target_rows
                );
            }
            if let Some(note) = &t.strategy_note {
                let _ = writeln!(s, "{:<width$}    ! streamed: {note}", "");
            }
            for (c, n) in &t.coercion_failures {
                let _ = writeln!(s, "{:<width$}    ! {c}: {n} value(s) could not be read as a common type", "");
            }
            if !t.source_only_columns.is_empty() || !t.target_only_columns.is_empty() {
                let _ = writeln!(
                    s,
                    "{:<width$}    ! not compared: source-only {:?}, target-only {:?}",
                    "", t.source_only_columns, t.target_only_columns
                );
            }
        }
        let tt = &self.totals;
        let _ = writeln!(
            s,
            "\n{} table(s), {} differ, {} skipped · {} only in source, {} only in target, {} changed · {} ms",
            tt.tables,
            tt.tables_differing,
            tt.tables_skipped,
            tt.only_in_source,
            tt.only_in_target,
            tt.changed,
            self.elapsed_ms
        );
        for n in &self.notes {
            let _ = writeln!(s, "note: {n}");
        }
        s
    }

    /// GitHub-flavoured Markdown, suitable for a pull-request comment.
    pub fn to_markdown(&self) -> String {
        let mut s = String::new();
        let verdict = if self.has_differences() { "❌ differences found" } else { "✅ identical" };
        let _ = writeln!(s, "### trueup: {verdict}\n");
        let _ = writeln!(
            s,
            "`{}` ({}) → `{}` ({}), profile `{}`\n",
            self.source.display, self.source.engine, self.target.display, self.target.engine, self.profile.name
        );
        let _ = writeln!(s, "| table | equal | only in source | only in target | changed | columns |");
        let _ = writeln!(s, "|---|---:|---:|---:|---:|---|");
        for t in &self.tables {
            let cols = if let TableStatus::Skipped(r) = &t.status {
                format!("skipped: {r}")
            } else if matches!(t.status, TableStatus::MissingInSource | TableStatus::MissingInTarget) {
                format!("{:?}", t.status)
            } else {
                t.column_changes.iter().map(|(c, n)| format!("`{c}` ({n})")).collect::<Vec<_>>().join(", ")
            };
            let _ = writeln!(
                s,
                "| `{}` | {} | {} | {} | {} | {} |",
                t.table, t.equal, t.only_in_source, t.only_in_target, t.changed, cols
            );
        }
        for n in &self.notes {
            let _ = writeln!(s, "\n> {n}");
        }
        s
    }
}
