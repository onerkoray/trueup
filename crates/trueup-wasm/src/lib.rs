//! # trueup-wasm
//!
//! trueup in the browser. Two dropped files, SQLite databases or CSV
//! tables, are opened as in-memory SQLite databases inside WebAssembly and
//! compared by the same engine the CLI runs: same report, same plan, same
//! SQL. Applying the plan returns the patched target file. Nothing leaves
//! the machine; there is no server.
//!
//! The Rust API ([`compare`], [`apply`]) is target-independent so it can be
//! tested natively; the `wasm_bindgen` exports wrap it for JavaScript.

use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use trueup_connect::Connection;
use trueup_core::{Profile, TableName};
use trueup_engine::{ApplyOptions, DiffOptions, Strategy};
use trueup_plan::Plan;
use trueup_sql::{Dialect, render_script};

/// What the page asks for.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Options {
    /// `cross-engine` (default) or `strict`.
    pub profile: Option<String>,
    /// Only these tables.
    pub tables: Vec<String>,
    /// Key columns of a CSV file (default: its first column).
    pub csv_key: Vec<String>,
    /// Table name a CSV file is loaded as (default `data`), so that a CSV
    /// file can be compared with a table of a database.
    pub csv_table: Option<String>,
    pub ignore_case: bool,
    pub empty_string_null: bool,
    pub park_unique_swaps: bool,
    /// Example rows per category (default 5).
    pub sample: Option<usize>,
}

/// One side, as dropped on the page.
#[derive(Clone, Debug)]
pub struct Input<'a> {
    pub name: &'a str,
    pub bytes: &'a [u8],
}

impl Input<'_> {
    fn is_csv(&self) -> bool {
        let lower = self.name.to_ascii_lowercase();
        lower.ends_with(".csv") || lower.ends_with(".tsv")
    }
}

/// Everything the page shows after a comparison.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    pub differs: bool,
    pub text: String,
    pub markdown: String,
    pub html: String,
    pub report: serde_json::Value,
    /// The plan file, when the target can be brought in line.
    pub plan: Option<serde_json::Value>,
    /// The reviewable SQL script of the plan.
    pub sql: Option<String>,
    /// Why there is no plan.
    pub plan_note: Option<String>,
}

/// The patched target and what was done to it.
#[derive(Debug)]
pub struct Applied {
    pub file: Vec<u8>,
    pub statements: u64,
    pub rows: u64,
}

const MAX_CSV_COLUMNS: usize = 1024;

/// Opens a dropped file as an in-memory SQLite database. CSV becomes one
/// table: integer columns as `INTEGER` (no leading zeros), the rest as
/// `TEXT`, empty cells as `NULL`, the key as `PRIMARY KEY`.
fn open(input: &Input<'_>, options: &Options) -> Result<Connection, String> {
    let label = format!("browser://{}", input.name.replace(['\r', '\n'], " "));
    if !input.is_csv() {
        if !input.bytes.starts_with(b"SQLite format 3\0") {
            return Err(format!("{}: not a SQLite database or a .csv/.tsv file", input.name));
        }
        return Connection::sqlite_from_bytes(input.bytes, &label)
            .map_err(|e| format!("{}: not a SQLite database ({e})", input.name));
    }
    let delimiter = if input.name.to_ascii_lowercase().ends_with(".tsv") { b'\t' } else { b',' };
    let mut reader = csv::ReaderBuilder::new().delimiter(delimiter).flexible(false).from_reader(input.bytes);
    let header: Vec<String> =
        reader.headers().map_err(|e| format!("{}: {e}", input.name))?.iter().map(str::to_owned).collect();
    if header.is_empty() || header.len() > MAX_CSV_COLUMNS {
        return Err(format!("{}: expected 1 to {MAX_CSV_COLUMNS} columns", input.name));
    }
    if header.iter().collect::<BTreeSet<_>>().len() != header.len() || header.iter().any(String::is_empty) {
        return Err(format!("{}: column names must be present and distinct", input.name));
    }
    let rows: Vec<Vec<String>> = reader
        .records()
        .map(|r| r.map(|r| r.iter().map(str::to_owned).collect()))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{}: {e}", input.name))?;
    let key: Vec<usize> = if options.csv_key.is_empty() {
        vec![0]
    } else {
        options
            .csv_key
            .iter()
            .map(|k| header.iter().position(|h| h == k).ok_or_else(|| format!("{}: no key column {k:?}", input.name)))
            .collect::<Result<_, _>>()?
    };
    let integer = |s: &str| {
        let digits = s.strip_prefix('-').unwrap_or(s);
        !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
            && (digits == "0" || !digits.starts_with('0'))
            && s.parse::<i64>().is_ok()
            && s != "-0"
    };
    let types: Vec<&str> = (0..header.len())
        .map(|i| {
            let mut cells = rows.iter().map(|r| r[i].as_str()).filter(|c| !c.is_empty()).peekable();
            if cells.peek().is_some() && cells.all(integer) { "INTEGER" } else { "TEXT" }
        })
        .collect();
    let mut seen = BTreeSet::new();
    for (n, row) in rows.iter().enumerate() {
        let k: Vec<&str> = key.iter().map(|&i| row[i].as_str()).collect();
        if k.iter().any(|c| c.is_empty()) {
            return Err(format!("{}: row {} has an empty key", input.name, n + 2));
        }
        if !seen.insert(k.clone()) {
            return Err(format!("{}: key {} appears twice (row {})", input.name, k.join(", "), n + 2));
        }
    }
    let d = Dialect::Sqlite;
    let table = options.csv_table.clone().unwrap_or_else(|| "data".to_owned());
    let columns: Vec<String> = header
        .iter()
        .zip(&types)
        .enumerate()
        .map(|(i, (h, t))| format!("{} {t}{}", d.ident(h), if key.contains(&i) { " NOT NULL" } else { "" }))
        .collect();
    let pk: Vec<String> = key.iter().map(|&i| d.ident(&header[i])).collect();
    let ddl = format!("CREATE TABLE {} ({}, PRIMARY KEY ({}))", d.ident(&table), columns.join(", "), pk.join(", "));
    let mut db = rusqlite::Connection::open_in_memory().map_err(|e| e.to_string())?;
    db.execute_batch(&ddl).map_err(|e| e.to_string())?;
    {
        let placeholders = vec!["?"; header.len()].join(", ");
        let mut insert = db
            .prepare(&format!("INSERT INTO {} VALUES ({placeholders})", d.ident(&table)))
            .map_err(|e| e.to_string())?;
        for row in &rows {
            let values: Vec<rusqlite::types::Value> = row
                .iter()
                .zip(&types)
                .map(|(cell, t)| match (cell.as_str(), *t) {
                    ("", _) => rusqlite::types::Value::Null,
                    (c, "INTEGER") => c.parse().map_or_else(|_| c.to_owned().into(), rusqlite::types::Value::Integer),
                    (c, _) => rusqlite::types::Value::Text(c.to_owned()),
                })
                .collect();
            insert.execute(rusqlite::params_from_iter(values)).map_err(|e| e.to_string())?;
        }
    }
    let bytes = db.serialize(rusqlite::MAIN_DB).map_err(|e| e.to_string())?.to_vec();
    Connection::sqlite_from_bytes(&bytes, &label).map_err(|e| e.to_string())
}

fn diff_options(options: &Options) -> Result<DiffOptions, String> {
    let mut profile = match options.profile.as_deref() {
        None | Some("cross-engine") => Profile::cross_engine(),
        Some("strict") => Profile::strict(),
        Some(other) => return Err(format!("unknown profile {other:?}")),
    };
    profile.case_insensitive_text |= options.ignore_case;
    profile.empty_string_is_null |= options.empty_string_null;
    Ok(DiffOptions {
        profile,
        tables: options.tables.iter().map(|t| TableName::new(None, t)).collect(),
        keys: HashMap::new(),
        sample: options.sample.unwrap_or(5),
        plan: true,
        // One thread, no snapshot-sharing connections: stream.
        strategy: Strategy::Stream,
        jobs: 1,
        park_unique_swaps: options.park_unique_swaps,
        ..DiffOptions::default()
    })
}

/// Compares `source` with `target` and plans the target's changes.
pub async fn compare(source: Input<'_>, target: Input<'_>, options: &Options) -> Result<Outcome, String> {
    let mut s = open(&source, options)?;
    let mut t = open(&target, options)?;
    let outcome = trueup_engine::diff(&mut s, &mut t, &diff_options(options)?).await.map_err(|e| e.to_string())?;
    let report = &outcome.report;
    let plan_note = outcome.plan.is_none().then(|| {
        report.notes.iter().find(|n| n.contains("plan")).cloned().unwrap_or_else(|| "no plan was produced".into())
    });
    Ok(Outcome {
        differs: report.has_differences(),
        text: report.to_text(),
        markdown: report.to_markdown(),
        html: report.to_html(),
        report: serde_json::from_str(&report.to_json()).map_err(|e| e.to_string())?,
        sql: outcome.plan.as_ref().map(|p| render_script(p, Dialect::Sqlite)),
        plan: outcome
            .plan
            .as_ref()
            .map(|p| serde_json::from_str(&p.to_json()))
            .transpose()
            .map_err(|e| e.to_string())?,
        plan_note,
    })
}

/// Applies a plan from [`compare`] to the same target file. Returns the
/// patched file: SQLite bytes, or CSV text when the target was CSV.
pub async fn apply(target: Input<'_>, plan_json: &str, options: &Options) -> Result<Applied, String> {
    let plan = Plan::from_json(plan_json).map_err(|e| format!("plan: {e}"))?;
    let mut t = open(&target, options)?;
    let report = trueup_engine::apply(&plan, &mut t, ApplyOptions::default()).await.map_err(|e| e.to_string())?;
    let bytes = t.sqlite_bytes().map_err(|e| e.to_string())?;
    let file = if target.is_csv() { export_csv(&bytes, &target, options)? } else { bytes };
    Ok(Applied { file, statements: report.statements, rows: report.rows })
}

/// The SQLite script for a plan given as JSON.
pub fn plan_sql(plan_json: &str) -> Result<String, String> {
    let plan = Plan::from_json(plan_json).map_err(|e| format!("plan: {e}"))?;
    Ok(render_script(&plan, Dialect::Sqlite))
}

/// Which planned rows to keep, per table, by position in the plan's lists.
#[derive(Debug, Default, Deserialize)]
pub struct Keep {
    pub table: String,
    #[serde(default)]
    pub inserts: Vec<usize>,
    #[serde(default)]
    pub updates: Vec<usize>,
    #[serde(default)]
    pub deletes: Vec<usize>,
}

/// A verified plan narrowed to the rows in `keep`, re-hashed as a new plan.
/// Tables not named in `keep` lose all their rows.
pub fn narrow_plan(plan_json: &str, keep_json: &str) -> Result<String, String> {
    use std::collections::BTreeSet;
    use trueup_plan::RowKind;
    let mut plan = Plan::from_json(plan_json).map_err(|e| format!("plan: {e}"))?;
    let keep: Vec<Keep> = serde_json::from_str(keep_json).map_err(|e| format!("keep: {e}"))?;
    let sets: Vec<Option<[BTreeSet<usize>; 3]>> = plan
        .tables
        .iter()
        .map(|t| {
            keep.iter().find(|k| k.table == t.table.to_string() || k.table == t.table.name).map(|k| {
                [
                    k.inserts.iter().copied().collect(),
                    k.updates.iter().copied().collect(),
                    k.deletes.iter().copied().collect(),
                ]
            })
        })
        .collect();
    plan.narrow(&|t, kind, i| {
        sets[t].as_ref().is_some_and(|s| {
            s[match kind {
                RowKind::Insert => 0,
                RowKind::Update => 1,
                RowKind::Delete => 2,
            }]
            .contains(&i)
        })
    })
    .map_err(|e| e.to_string())?;
    Ok(plan.to_json())
}

/// The CSV table back as CSV, in key order, with the original header.
fn export_csv(bytes: &[u8], target: &Input<'_>, options: &Options) -> Result<Vec<u8>, String> {
    let mut db = rusqlite::Connection::open_in_memory().map_err(|e| e.to_string())?;
    db.deserialize_read_exact(rusqlite::MAIN_DB, bytes, bytes.len(), true).map_err(|e| e.to_string())?;
    let table = Dialect::Sqlite.ident(options.csv_table.as_deref().unwrap_or("data"));
    let mut stmt = db.prepare(&format!("SELECT * FROM {table} ORDER BY 1")).map_err(|e| e.to_string())?;
    let header: Vec<String> = stmt.column_names().map(str::to_owned).collect();
    let delimiter = if target.name.to_ascii_lowercase().ends_with(".tsv") { b'\t' } else { b',' };
    let mut out = csv::WriterBuilder::new().delimiter(delimiter).from_writer(Vec::new());
    out.write_record(&header).map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let mut record = Vec::with_capacity(header.len());
        for i in 0..header.len() {
            record.push(match row.get_ref(i).map_err(|e| e.to_string())? {
                rusqlite::types::ValueRef::Null => String::new(),
                rusqlite::types::ValueRef::Integer(n) => n.to_string(),
                rusqlite::types::ValueRef::Real(x) => x.to_string(),
                rusqlite::types::ValueRef::Text(t) | rusqlite::types::ValueRef::Blob(t) => {
                    String::from_utf8_lossy(t).into_owned()
                }
            });
        }
        out.write_record(&record).map_err(|e| e.to_string())?;
    }
    out.into_inner().map_err(|e| e.to_string())
}

#[cfg(target_family = "wasm")]
mod js {
    use wasm_bindgen::prelude::*;

    use super::{Input, Options};

    fn options(json: &str) -> Result<Options, JsValue> {
        if json.trim().is_empty() {
            return Ok(Options::default());
        }
        serde_json::from_str(json).map_err(|e| JsValue::from_str(&format!("options: {e}")))
    }

    /// `diff(sourceBytes, sourceName, targetBytes, targetName, optionsJson)`
    /// resolves to the outcome as JSON text.
    #[wasm_bindgen]
    pub fn diff(
        source: Vec<u8>,
        source_name: String,
        target: Vec<u8>,
        target_name: String,
        options_json: String,
    ) -> js_sys::Promise {
        wasm_bindgen_futures::future_to_promise(async move {
            let options = options(&options_json)?;
            let source = Input { name: &source_name, bytes: &source };
            let target = Input { name: &target_name, bytes: &target };
            let outcome = super::compare(source, target, &options).await.map_err(|e| JsValue::from_str(&e))?;
            let json = serde_json::to_string(&outcome).map_err(|e| JsValue::from_str(&e.to_string()))?;
            Ok(JsValue::from_str(&json))
        })
    }

    /// `apply(targetBytes, targetName, planJson, optionsJson)` resolves to
    /// `{ file: Uint8Array, statements, rows }`.
    #[wasm_bindgen]
    pub fn apply(target: Vec<u8>, target_name: String, plan_json: String, options_json: String) -> js_sys::Promise {
        wasm_bindgen_futures::future_to_promise(async move {
            let options = options(&options_json)?;
            let target = Input { name: &target_name, bytes: &target };
            let applied = super::apply(target, &plan_json, &options).await.map_err(|e| JsValue::from_str(&e))?;
            let out = js_sys::Object::new();
            js_sys::Reflect::set(&out, &"file".into(), &js_sys::Uint8Array::from(applied.file.as_slice()))?;
            js_sys::Reflect::set(&out, &"statements".into(), &JsValue::from_f64(applied.statements as f64))?;
            js_sys::Reflect::set(&out, &"rows".into(), &JsValue::from_f64(applied.rows as f64))?;
            Ok(out.into())
        })
    }

    /// `planSql(planJson)`: the SQLite script for a plan, for example one
    /// the page narrowed to the rows the user kept.
    #[wasm_bindgen(js_name = planSql)]
    pub fn plan_sql(plan_json: String) -> Result<String, JsValue> {
        super::plan_sql(&plan_json).map_err(|e| JsValue::from_str(&e))
    }

    /// `narrowPlan(planJson, keepJson)`: the plan with only the kept rows,
    /// as a new verified plan file.
    #[wasm_bindgen(js_name = narrowPlan)]
    pub fn narrow_plan(plan_json: String, keep_json: String) -> Result<String, JsValue> {
        super::narrow_plan(&plan_json, &keep_json).map_err(|e| JsValue::from_str(&e))
    }

    /// The trueup version compiled into this module.
    #[wasm_bindgen]
    pub fn version() -> String {
        env!("CARGO_PKG_VERSION").to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn csv(name: &str, text: &str) -> (String, Vec<u8>) {
        (name.to_owned(), text.as_bytes().to_vec())
    }

    #[tokio::test]
    async fn csv_files_diff_plan_and_apply() {
        let (sn, sb) = csv("new.csv", "id,name,qty\n1,Ankara,10\n2,İzmir,\n4,Van,7\n");
        let (tn, tb) = csv("old.csv", "id,name,qty\n1,Ankara,10\n2,izmir,3\n3,Kars,1\n");
        let options = Options::default();
        let out =
            compare(Input { name: &sn, bytes: &sb }, Input { name: &tn, bytes: &tb }, &options).await.expect("diff");
        assert!(out.differs);
        let totals = &out.report["totals"];
        assert_eq!((totals["only_in_source"].as_u64(), totals["only_in_target"].as_u64()), (Some(1), Some(1)));
        assert_eq!(totals["changed"].as_u64(), Some(1));
        let sql = out.sql.expect("sql");
        assert!(sql.contains("INSERT INTO \"data\""), "{sql}");
        let plan = serde_json::to_string(&out.plan.expect("plan")).expect("json");
        let applied = apply(Input { name: &tn, bytes: &tb }, &plan, &options).await.expect("apply");
        assert_eq!(applied.rows, 3);
        assert_eq!(
            String::from_utf8(applied.file.clone()).expect("utf8"),
            "id,name,qty\n1,Ankara,10\n2,İzmir,\n4,Van,7\n"
        );
        let again = compare(Input { name: &sn, bytes: &sb }, Input { name: &tn, bytes: &applied.file }, &options)
            .await
            .expect("re-diff");
        assert!(!again.differs, "{}", again.text);
    }

    #[tokio::test]
    async fn a_narrowed_plan_applies_only_the_kept_rows() {
        let (sn, sb) = csv("new.csv", "id,name,qty\n1,Ankara,10\n2,İzmir,\n4,Van,7\n");
        let (tn, tb) = csv("old.csv", "id,name,qty\n1,Ankara,10\n2,izmir,3\n3,Kars,1\n");
        let options = Options::default();
        let out =
            compare(Input { name: &sn, bytes: &sb }, Input { name: &tn, bytes: &tb }, &options).await.expect("diff");
        // Keep the insert, drop the update and the delete, as the page does when rows are excluded.
        let full = serde_json::to_string(&out.plan.expect("plan")).expect("json");
        let json = narrow_plan(&full, r#"[{"table":"data","inserts":[0]}]"#).expect("narrow");
        // Editing a plan by hand is still refused.
        let mut edited: serde_json::Value = serde_json::from_str(&full).expect("json");
        edited["tables"][0]["deletes"] = serde_json::json!([]);
        assert!(plan_sql(&edited.to_string()).is_err());
        let sql = plan_sql(&json).expect("sql");
        assert!(sql.contains("INSERT INTO \"data\""), "{sql}");
        assert!(!sql.contains("UPDATE \"") && !sql.contains("DELETE FROM"), "{sql}");
        let applied = apply(Input { name: &tn, bytes: &tb }, &json, &options).await.expect("apply");
        assert_eq!(applied.rows, 1);
        assert_eq!(
            String::from_utf8(applied.file).expect("utf8"),
            "id,name,qty\n1,Ankara,10\n2,izmir,3\n3,Kars,1\n4,Van,7\n"
        );
        assert!(plan_sql("{").is_err());
    }

    #[tokio::test]
    async fn sqlite_files_round_trip() {
        let make = |rows: &str| {
            let mut db = rusqlite::Connection::open_in_memory().expect("db");
            db.execute_batch(&format!(
                "CREATE TABLE parent (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
                 CREATE TABLE child (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES parent(id), note TEXT);
                 {rows}"
            ))
            .expect("fixture");
            db.serialize(rusqlite::MAIN_DB).expect("bytes").to_vec()
        };
        let src = make("INSERT INTO parent VALUES (1,'a'),(2,'b'); INSERT INTO child VALUES (10,2,'new');");
        let dst = make("INSERT INTO parent VALUES (1,'A');");
        let options = Options::default();
        let out = compare(Input { name: "a.sqlite", bytes: &src }, Input { name: "b.db", bytes: &dst }, &options)
            .await
            .expect("diff");
        let plan = serde_json::to_string(&out.plan.expect("plan")).expect("json");
        let applied = apply(Input { name: "b.db", bytes: &dst }, &plan, &options).await.expect("apply");
        let again =
            compare(Input { name: "a.sqlite", bytes: &src }, Input { name: "b.db", bytes: &applied.file }, &options)
                .await
                .expect("re-diff");
        assert!(!again.differs, "{}", again.text);
    }

    #[tokio::test]
    async fn bad_inputs_are_named() {
        let options = Options::default();
        let dup = b"id,v\n1,a\n1,b\n";
        let err = compare(Input { name: "x.csv", bytes: dup }, Input { name: "y.csv", bytes: dup }, &options)
            .await
            .expect_err("duplicate key");
        assert!(err.contains("appears twice"), "{err}");
        let err = compare(Input { name: "x.db", bytes: b"not sqlite" }, Input { name: "y.csv", bytes: dup }, &options)
            .await
            .expect_err("garbage");
        assert!(err.contains("x.db"), "{err}");
    }
}
