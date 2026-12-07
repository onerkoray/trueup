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
    /// Column values that concentrate the differences.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attribution: Vec<crate::attribution::Slice>,
    /// `--recheck`: the differing rows read again after a delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recheck: Option<Recheck>,
    /// Raw source-side keys of differing rows, waiting for `--recheck`.
    #[serde(skip)]
    pub(crate) recheck_keys: Vec<Vec<Value>>,
}

/// Differing rows read again, outside the snapshot, after a delay. A row
/// that now agrees was in flight (replication lag, a write between the two
/// snapshots); one that still differs is a real difference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recheck {
    pub delay_ms: u64,
    /// Differing rows read again.
    pub checked: u64,
    /// Rows that agree on the second read.
    pub converged: u64,
    /// Rows that still differ.
    pub persisting: u64,
    /// Differing rows beyond `--recheck-max`, not read again.
    pub unchecked: u64,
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
            attribution: vec![],
            recheck: None,
            recheck_keys: vec![],
        }
    }

    pub fn differs(&self) -> bool {
        match self.status {
            // After a recheck only what still differs counts.
            TableStatus::Compared => match self.recheck {
                Some(rc) => rc.persisting + rc.unchecked > 0,
                None => self.only_in_source + self.only_in_target + self.changed > 0,
            },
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
    /// `trueup <version>` that produced the report.
    #[serde(default)]
    pub generator: String,
    /// The result of `--expect-changed-columns`, when given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expectation: Option<crate::expect::Outcome>,
}

/// Escapes untrusted text (names, URLs, data) for GitHub Markdown: no
/// formatting, no table breaks, no HTML, no `@mentions`, one line.
pub fn md_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '|' => out.push_str("&#124;"),
            '`' => out.push_str("&#96;"),
            '@' => out.push_str("&#64;"),
            '*' | '_' | '[' | ']' | '#' | '~' | '\\' | '!' | '$' => {
                out.push('\\');
                out.push(c);
            }
            '\n' | '\r' | '\t' => out.push(' '),
            c if c.is_control() => out.push('\u{fffd}'),
            c => out.push(c),
        }
    }
    out
}

/// `md_escape` inside `<code>`, cut to `max` characters.
fn code(text: &str, max: usize) -> String {
    let cut: String = text.chars().take(max).collect();
    let ellipsis = if text.chars().count() > max { "…" } else { "" };
    format!("<code>{}{ellipsis}</code>", md_escape(&cut))
}

fn key_text(key: &[Value]) -> String {
    key.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

impl Report {
    pub fn has_differences(&self) -> bool {
        self.tables.iter().any(TableReport::differs)
    }

    /// Whether the run passes: no differences, or, with an expectation,
    /// exactly the expected ones.
    pub fn passes(&self) -> bool {
        match &self.expectation {
            Some(outcome) => outcome.holds,
            None => !self.has_differences(),
        }
    }

    /// Checks `expectation` against the compared tables and keeps the result.
    pub fn apply_expectation(&mut self, expectation: &crate::expect::Expectation) {
        self.expectation = Some(expectation.check(&self.tables));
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
            if t.strategy == "bisect" && t.segments > 0 {
                let _ = writeln!(
                    s,
                    "{:<width$}    · bisect: {} segment(s), {} of {} row(s) streamed",
                    "",
                    t.segments,
                    t.rows_streamed,
                    t.source_rows + t.target_rows
                );
            }
            for a in &t.attribution {
                let _ = writeln!(
                    s,
                    "{:<width$}    → {} = {}: {} of the differences ({:.0} %), {:.0}× the table's rate ({} of {} rows)",
                    "",
                    a.column,
                    a.value,
                    a.differing,
                    a.share * 100.0,
                    a.lift,
                    a.differing,
                    a.rows
                );
            }
            if let Some(rc) = &t.recheck {
                let _ = writeln!(
                    s,
                    "{:<width$}    ↻ recheck after {:.1} s: {} of {} converged (in flight), {} persist{}",
                    "",
                    rc.delay_ms as f64 / 1000.0,
                    rc.converged,
                    rc.checked,
                    rc.persisting,
                    if rc.unchecked > 0 {
                        format!(", {} not rechecked (--recheck-max)", rc.unchecked)
                    } else {
                        String::new()
                    }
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
        if let Some(o) = &self.expectation {
            let verdict = if o.holds { "holds" } else { "BROKEN" };
            let rules: Vec<String> = o.expectation.changed_columns.iter().map(ToString::to_string).collect();
            let _ = writeln!(s, "\nexpectation {verdict}: only {} may change", rules.join(", "));
            for c in &o.coverage {
                let share = c.share.map_or("n/a".to_owned(), |x| format!("{:.1} %", x * 100.0));
                let _ =
                    writeln!(s, "  · {}.{}: {} of {} row(s) changed ({share})", c.table, c.column, c.changed, c.rows);
            }
            for v in &o.violations {
                let _ = writeln!(s, "  ✗ {v}");
            }
            for r in &o.unmatched_rules {
                let _ = writeln!(s, "  ? {r} matched no compared column");
            }
        }
        for n in &self.notes {
            let _ = writeln!(s, "note: {n}");
        }
        s
    }

    /// GitHub-flavoured Markdown for pull-request comments and job
    /// summaries. Every name and value is escaped, so database content can
    /// neither format the comment nor mention anyone. Row values appear only
    /// if the report has samples (`--sample 0` keeps data out entirely).
    pub fn to_markdown(&self) -> String {
        let mut s = String::new();
        let t = &self.totals;
        let verdict = match &self.expectation {
            Some(o) if o.holds => "✅ only the expected columns differ",
            Some(_) => "❌ expectation broken",
            None if self.has_differences() => "❌ differences",
            None => "✅ identical",
        };
        let _ = writeln!(s, "### trueup: {verdict}\n");
        let _ = writeln!(
            s,
            "{} ({}) → {} ({}) · profile {}\n",
            code(&self.source.display, 120),
            md_escape(&self.source.engine),
            code(&self.target.display, 120),
            md_escape(&self.target.engine),
            code(&self.profile.name, 40)
        );
        if self.has_differences() {
            let _ = writeln!(
                s,
                "**{}** of {} table(s) differ: {} row(s) only in source, {} only in target, {} changed.\n",
                t.tables_differing, t.tables, t.only_in_source, t.only_in_target, t.changed
            );
        }
        let _ = writeln!(
            s,
            "| table | equal | only in source | only in target | changed | differing columns | compared by |"
        );
        let _ = writeln!(s, "|---|---:|---:|---:|---:|---|---|");
        for r in &self.tables {
            let cols = match &r.status {
                TableStatus::Skipped(reason) => format!("skipped: {}", md_escape(reason)),
                TableStatus::MissingInSource => "table missing in source".into(),
                TableStatus::MissingInTarget => "table missing in target".into(),
                TableStatus::Compared => {
                    let mut cell = r
                        .column_changes
                        .iter()
                        .map(|(c, n)| format!("{} ({n})", code(c, 60)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    if let Some(rc) = &r.recheck {
                        let _ = write!(
                            cell,
                            "{}recheck: {} of {} converged, {} persist",
                            if cell.is_empty() { "" } else { "; " },
                            rc.converged,
                            rc.checked,
                            rc.persisting
                        );
                    }
                    cell
                }
            };
            let via = match r.strategy.as_str() {
                "bisect" if r.segments == 0 => "row by row".to_owned(),
                "bisect" => {
                    let total = (r.source_rows + r.target_rows).max(1);
                    format!("fingerprints, {:.2} % of rows read", r.rows_streamed as f64 * 100.0 / total as f64)
                }
                "" => String::new(),
                other => md_escape(other),
            };
            let icon = if r.differs() {
                "❌"
            } else if matches!(r.status, TableStatus::Skipped(_)) {
                "⚠️"
            } else {
                "✅"
            };
            let _ = writeln!(
                s,
                "| {icon} {} | {} | {} | {} | {} | {cols} | {via} |",
                code(&r.table, 80),
                r.equal,
                r.only_in_source,
                r.only_in_target,
                r.changed
            );
        }
        let concentrated: Vec<_> = self.tables.iter().flat_map(|r| r.attribution.iter().map(move |a| (r, a))).collect();
        if !concentrated.is_empty() {
            let _ = writeln!(s, "\n**Where the differences concentrate**\n");
            for (r, a) in concentrated {
                let _ = writeln!(
                    s,
                    "- {} {} = {}: {} of the differences ({:.0} %), {:.0}× the table's rate",
                    code(&r.table, 80),
                    code(&a.column, 60),
                    code(&a.value, 80),
                    a.differing,
                    a.share * 100.0,
                    a.lift
                );
            }
        }
        for r in self.tables.iter().filter(|r| r.differs()) {
            let sm = &r.samples;
            if sm.changed.is_empty() && sm.only_in_source.is_empty() && sm.only_in_target.is_empty() {
                continue;
            }
            let _ = writeln!(s, "\n<details><summary>{}: example rows</summary>\n", code(&r.table, 80));
            for c in &sm.changed {
                let _ = writeln!(s, "- changed {}", code(&key_text(&c.key), 80));
                for (col, a, b) in &c.columns {
                    let _ = writeln!(
                        s,
                        "  - {}: {} → {}",
                        code(col, 60),
                        code(&a.to_string(), 80),
                        code(&b.to_string(), 80)
                    );
                }
            }
            for k in &sm.only_in_source {
                let _ = writeln!(s, "- only in source {}", code(&key_text(k), 80));
            }
            for k in &sm.only_in_target {
                let _ = writeln!(s, "- only in target {}", code(&key_text(k), 80));
            }
            let _ = writeln!(s, "\n</details>");
        }
        if let Some(o) = &self.expectation {
            let rules: Vec<String> = o.expectation.changed_columns.iter().map(|r| code(&r.to_string(), 80)).collect();
            let _ = writeln!(s, "\n**Expectation:** only {} may change.\n", rules.join(", "));
            if !o.coverage.is_empty() {
                let _ = writeln!(s, "| expected column | rows changed | of rows | share |\n|---|---:|---:|---:|");
                for c in &o.coverage {
                    let share = c.share.map_or("n/a".to_owned(), |x| format!("{:.1} %", x * 100.0));
                    let _ = writeln!(
                        s,
                        "| {} | {} | {} | {share} |",
                        code(&format!("{}.{}", c.table, c.column), 100),
                        c.changed,
                        c.rows
                    );
                }
            }
            for v in &o.violations {
                let _ = writeln!(s, "- ❌ {}", md_escape(&v.to_string()));
            }
            for r in &o.unmatched_rules {
                let _ = writeln!(s, "- ⚠️ {} matched no compared column", code(r, 80));
            }
        }
        for n in &self.notes {
            let _ = writeln!(s, "\n> {}", md_escape(n));
        }
        let _ = writeln!(
            s,
            "\n<sub>{} · {} ms</sub>",
            md_escape(if self.generator.is_empty() { "trueup" } else { &self.generator }),
            self.elapsed_ms
        );
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_text_cannot_format_or_mention() {
        let e = md_escape("x | <img src=x> @octocat `code` **b** [l](u)\nnext");
        assert!(!e.contains('|') && !e.contains('<') && !e.contains('@') && !e.contains('`') && !e.contains('\n'));
        assert!(e.contains("&#64;octocat"));
        assert_eq!(code("abcdef", 3), "<code>abc…</code>");
    }
}
