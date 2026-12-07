//! A self-contained HTML report: one file, no scripts, no external assets,
//! readable offline and safe to attach to a ticket. Every name and value from
//! the databases is escaped.

use std::fmt::Write as _;

use crate::report::{Report, TableReport, TableStatus};

fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if c.is_control() && c != '\n' => out.push('\u{fffd}'),
            c => out.push(c),
        }
    }
    out
}

fn cut(text: &str, max: usize) -> String {
    let short: String = text.chars().take(max).collect();
    if text.chars().count() > max { format!("{short}…") } else { short }
}

fn key_text(key: &[trueup_core::Value]) -> String {
    key.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

const STYLE: &str = "
:root{--fg:#1f2328;--muted:#59636e;--line:#d1d9e0;--bg:#fff;--ok:#1a7f37;--bad:#cf222e;--warn:#9a6700;--soft:#f6f8fa}
@media (prefers-color-scheme:dark){:root{--fg:#e6edf3;--muted:#9198a1;--line:#3d444d;--bg:#0d1117;--ok:#3fb950;--bad:#f85149;--warn:#d29922;--soft:#151b23}}
body{font:14px/1.5 system-ui,-apple-system,Segoe UI,sans-serif;color:var(--fg);background:var(--bg);margin:2rem auto;max-width:72rem;padding:0 1rem}
h1{font-size:1.4rem;margin:0 0 .25rem}h2{font-size:1.1rem;margin:2rem 0 .5rem}
.meta{color:var(--muted)}code{font:12px ui-monospace,SFMono-Regular,Menlo,monospace;background:var(--soft);padding:.1em .3em;border-radius:4px}
.verdict{display:inline-block;padding:.2em .6em;border-radius:999px;font-weight:600;border:1px solid}
.ok{color:var(--ok)}.bad{color:var(--bad)}.warn{color:var(--warn)}
.cards{display:grid;grid-template-columns:repeat(auto-fit,minmax(9rem,1fr));gap:.75rem;margin:1rem 0}
.card{border:1px solid var(--line);border-radius:8px;padding:.6rem .8rem}.card b{display:block;font-size:1.3rem}
table{border-collapse:collapse;width:100%}th,td{border-bottom:1px solid var(--line);padding:.35rem .5rem;text-align:left;vertical-align:top}
th{color:var(--muted);font-weight:600}td.n{text-align:right;font-variant-numeric:tabular-nums}
details{margin:.4rem 0}summary{cursor:pointer}ul{margin:.3rem 0;padding-left:1.2rem}
";

fn status(t: &TableReport) -> (&'static str, String) {
    match &t.status {
        TableStatus::Compared if t.differs() => ("bad", "differs".into()),
        TableStatus::Compared => ("ok", "identical".into()),
        TableStatus::MissingInTarget => ("bad", "missing in target".into()),
        TableStatus::MissingInSource => ("bad", "missing in source".into()),
        TableStatus::Skipped(r) => ("warn", format!("skipped: {r}")),
    }
}

impl Report {
    /// Self-contained HTML page (`--format html`).
    pub fn to_html(&self) -> String {
        let mut s = String::new();
        let (class, verdict) = match &self.expectation {
            Some(o) if o.holds => ("ok", "only the expected columns differ"),
            Some(_) => ("bad", "expectation broken"),
            None if self.has_differences() => ("bad", "differences"),
            None => ("ok", "identical"),
        };
        let _ = write!(
            s,
            "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
             <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
             <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'\">\
             <title>trueup: {}</title><style>{STYLE}</style></head><body>",
            esc(verdict)
        );
        let _ = write!(
            s,
            "<h1>trueup <span class=\"verdict {class}\">{}</span></h1>\
             <p class=\"meta\"><code>{}</code> ({}) → <code>{}</code> ({}) · profile <code>{}</code> · {} · {} ms</p>",
            esc(verdict),
            esc(&cut(&self.source.display, 160)),
            esc(&self.source.engine),
            esc(&cut(&self.target.display, 160)),
            esc(&self.target.engine),
            esc(&self.profile.name),
            esc(&self.started_at),
            self.elapsed_ms
        );
        let t = &self.totals;
        let _ = write!(
            s,
            "<div class=\"cards\"><div class=\"card\"><b>{}</b>tables</div><div class=\"card\"><b>{}</b>differ</div>\
             <div class=\"card\"><b>{}</b>rows compared</div><div class=\"card\"><b>{}</b>only in source</div>\
             <div class=\"card\"><b>{}</b>only in target</div><div class=\"card\"><b>{}</b>changed</div></div>",
            t.tables, t.tables_differing, t.rows_compared, t.only_in_source, t.only_in_target, t.changed
        );
        if let Some(o) = &self.expectation {
            let rules: Vec<String> =
                o.expectation.changed_columns.iter().map(|r| format!("<code>{}</code>", esc(&r.to_string()))).collect();
            let _ = write!(s, "<h2>Expectation</h2><p>Only {} may change.</p>", rules.join(", "));
            if !o.coverage.is_empty() {
                s.push_str(
                    "<table><tr><th>expected column</th><th>rows changed</th><th>of rows</th><th>share</th></tr>",
                );
                for c in &o.coverage {
                    let share = c.share.map_or("n/a".to_owned(), |x| format!("{:.1} %", x * 100.0));
                    let _ = write!(
                        s,
                        "<tr><td><code>{}.{}</code></td><td class=\"n\">{}</td><td class=\"n\">{}</td><td class=\"n\">{share}</td></tr>",
                        esc(&c.table),
                        esc(&c.column),
                        c.changed,
                        c.rows
                    );
                }
                s.push_str("</table>");
            }
            if !o.violations.is_empty() || !o.unmatched_rules.is_empty() {
                s.push_str("<ul>");
                for v in &o.violations {
                    let _ = write!(s, "<li class=\"bad\">{}</li>", esc(&v.to_string()));
                }
                for r in &o.unmatched_rules {
                    let _ = write!(s, "<li class=\"warn\"><code>{}</code> matched no compared column</li>", esc(r));
                }
                s.push_str("</ul>");
            }
        }
        s.push_str(
            "<h2>Tables</h2><table><tr><th>table</th><th>status</th><th>equal</th><th>only in source</th>\
             <th>only in target</th><th>changed</th><th>differing columns</th></tr>",
        );
        for r in &self.tables {
            let (class, label) = status(r);
            let mut cols: Vec<String> =
                r.column_changes.iter().map(|(c, n)| format!("<code>{}</code> {n}", esc(c))).collect();
            if let Some(rc) = &r.recheck {
                cols.push(format!(
                    "recheck after {:.1} s: {} of {} converged, {} persist",
                    rc.delay_ms as f64 / 1000.0,
                    rc.converged,
                    rc.checked,
                    rc.persisting
                ));
            }
            let _ = write!(
                s,
                "<tr><td><code>{}</code></td><td class=\"{class}\">{}</td><td class=\"n\">{}</td><td class=\"n\">{}</td>\
                 <td class=\"n\">{}</td><td class=\"n\">{}</td><td>{}</td></tr>",
                esc(&r.table),
                esc(&label),
                r.equal,
                r.only_in_source,
                r.only_in_target,
                r.changed,
                cols.join(", ")
            );
        }
        s.push_str("</table>");
        let concentrated: Vec<_> = self.tables.iter().flat_map(|r| r.attribution.iter().map(move |a| (r, a))).collect();
        if !concentrated.is_empty() {
            s.push_str("<h2>Where the differences concentrate</h2><ul>");
            for (r, a) in concentrated {
                let _ = write!(
                    s,
                    "<li><code>{}</code> <code>{}</code> = <code>{}</code>: {} of the differences ({:.0} %), {:.0}× the table's rate</li>",
                    esc(&r.table),
                    esc(&a.column),
                    esc(&cut(&a.value, 120)),
                    a.differing,
                    a.share * 100.0,
                    a.lift
                );
            }
            s.push_str("</ul>");
        }
        let with_samples: Vec<_> = self
            .tables
            .iter()
            .filter(|r| {
                let sm = &r.samples;
                r.differs() && !(sm.changed.is_empty() && sm.only_in_source.is_empty() && sm.only_in_target.is_empty())
            })
            .collect();
        if !with_samples.is_empty() {
            s.push_str("<h2>Example rows</h2>");
            for r in with_samples {
                let _ = write!(s, "<details><summary><code>{}</code></summary><ul>", esc(&r.table));
                for c in &r.samples.changed {
                    let _ = write!(s, "<li>changed <code>{}</code><ul>", esc(&cut(&key_text(&c.key), 120)));
                    for (col, a, b) in &c.columns {
                        let _ = write!(
                            s,
                            "<li><code>{}</code>: <code>{}</code> → <code>{}</code></li>",
                            esc(col),
                            esc(&cut(&a.to_string(), 120)),
                            esc(&cut(&b.to_string(), 120))
                        );
                    }
                    s.push_str("</ul></li>");
                }
                for k in &r.samples.only_in_source {
                    let _ = write!(s, "<li>only in source <code>{}</code></li>", esc(&cut(&key_text(k), 120)));
                }
                for k in &r.samples.only_in_target {
                    let _ = write!(s, "<li>only in target <code>{}</code></li>", esc(&cut(&key_text(k), 120)));
                }
                s.push_str("</ul></details>");
            }
        }
        if !self.notes.is_empty() {
            s.push_str("<h2>Notes</h2><ul>");
            for n in &self.notes {
                let _ = write!(s, "<li>{}</li>", esc(n));
            }
            s.push_str("</ul>");
        }
        let _ = writeln!(
            s,
            "<p class=\"meta\">{}</p></body></html>",
            esc(if self.generator.is_empty() { "trueup" } else { &self.generator })
        );
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Totals;
    use trueup_core::Profile;
    use trueup_plan::Endpoint;

    #[test]
    fn database_text_cannot_inject_markup() {
        let mut t = TableReport::new("<script>alert(1)</script>".into(), TableStatus::Compared);
        t.changed = 1;
        t.column_changes = vec![("\"><img src=x onerror=1>".into(), 1)];
        let mut r = Report {
            format: "trueup.report/1".into(),
            started_at: "2026-12-07T00:00:00Z".into(),
            source: Endpoint { engine: "sqlite".into(), display: "a.db".into() },
            target: Endpoint { engine: "sqlite".into(), display: "b.db".into() },
            profile: Profile::default(),
            tables: vec![t],
            totals: Totals::default(),
            elapsed_ms: 1,
            notes: vec!["<b>note</b>".into()],
            generator: "trueup test".into(),
            expectation: None,
        };
        r.finish();
        let html = r.to_html();
        assert!(!html.contains("<script>") && !html.contains("<img") && !html.contains("<b>note"));
        assert!(html.contains("&lt;script&gt;") && html.contains("default-src 'none'"));
        assert!(html.contains("verdict bad"));
    }
}
