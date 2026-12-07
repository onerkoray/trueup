# trueup architecture

trueup compares two relational databases row by row, even when they run on
different engines, and turns the difference into a **reviewable, guarded,
reversible synchronisation plan** that respects foreign keys.

This document is the contract the code is written against. When the code and
this document disagree, one of them is a bug.

## 1. Goals and non-goals

Goals

1. **Exactness first.** A reported "equal" must mean equal under a declared
   comparison profile. No silent truncation (pgCompare compares timestamps to
   the second; we compare to the nanosecond unless the profile says otherwise).
2. **Cross-engine.** PostgreSQL, SQLite, MySQL/MariaDB, SQL Server. The value
   model is engine-neutral; engines are adapters.
3. **Close the gap, safely.** Every diff can become a plan. Plans are ordered by
   the foreign-key graph, every `UPDATE`/`DELETE` is guarded by the old row
   value, and every plan carries its own inverse.
4. **One static binary.** No JVM, no Python environment, no repository database.
5. **Library first.** The CLI is a thin shell over crates others can embed.
   `trueup-core` does no I/O so it can be compiled to WebAssembly.

Non-goals (for now)

* Schema diff/migration (sqldiff, migra, Atlas already do this well). trueup
  reads the schema; it does not change it.
* Continuous CDC replication. trueup is a reconciliation tool, not a
  replication engine.

## 2. Crate layout

```
crates/
  trueup-core     value model, comparison profiles, canonical encoding,
                  digests, key ordering, row comparison, catalog model.
                  No I/O, no async runtime. WASM-compatible.
  trueup-plan     foreign-key graph, SCC-aware ordering, plan model,
                  inverse plans, plan file format and integrity hash.
  trueup-sql      SQL dialects: identifier quoting, literal rendering with
                  explicit casts, guarded DML statements.
  trueup-connect  engine adapters: catalog introspection, snapshot-consistent
                  sorted scans, transactional plan execution.
                  Features: `postgres`, `mysql`, `sqlserver`, `sqlite`.
  trueup-engine   orchestration: table matching, column type unification,
                  async merge-join diff, report building, plan building, apply.
  trueup-cli      the `trueup` binary.
  trueup-wasm     the browser build: the engine with the SQLite adapter on
                  wasm32-unknown-unknown (SQLite from `sqlite-wasm-rs`),
                  dropped files opened as in-memory databases, CSV loaded
                  into one table. `web/` is its page.
```

Dependency direction is strictly downward:
`cli → engine → connect → sql → plan → core`.

## 3. The value model (`trueup-core::value`)

Every cell read from any engine becomes a `Value`:

| Variant        | Representation                                   |
|----------------|--------------------------------------------------|
| `Null`         |                                                  |
| `Bool`         | `bool`                                           |
| `Int`          | `i128`                                           |
| `Decimal`      | sign + digit string + scale (arbitrary precision)|
| `Float`        | `f64`                                            |
| `Text`         | `String` (UTF-8)                                 |
| `Bytes`        | `Vec<u8>`                                        |
| `Date`         | days since 1970-01-01 (`i32`)                    |
| `Time`         | nanoseconds since midnight (`i64`)               |
| `Timestamp`    | nanoseconds since epoch, no zone (`i128`)        |
| `TimestampTz`  | nanoseconds since epoch, UTC (`i128`)            |
| `Uuid`         | `[u8; 16]`                                       |
| `Json`         | `serde_json::Value`                              |
| `Other`        | engine type name + text form (lossless fallback) |

Two rules:

* **Raw values are kept.** Normalisation (below) produces a *comparison* value;
  the raw value read from the engine is what goes into plans and guards. A
  guard therefore always matches the stored value byte for byte, even when the
  profile ignores, say, sub-microsecond differences.
* **Unknown types are never dropped.** Anything without a native mapping is read
  as text and wrapped in `Other`, so it is still compared and still
  synchronised.

## 4. Comparison profiles (`trueup-core::profile`)

Cross-engine comparison is impossible without explicit decisions. trueup makes
them visible and puts them in the report and in the plan file.

| Knob                     | `strict` | `cross-engine` (default) |
|--------------------------|----------|--------------------------|
| timestamp precision      | ns       | µs                       |
| float                    | exact    | 15 significant digits    |
| unify int/decimal        | no       | yes (`1` = `1.0`)        |
| decimal trailing zeros   | significant | ignored               |
| bool as int              | no       | yes (MySQL `TINYINT(1)`) |
| empty string is NULL     | no       | no (Oracle needs yes)    |
| trim CHAR padding        | no       | yes                      |
| Unicode normalisation    | none     | none (NFC available)     |
| JSON                     | canonical (sorted keys) | canonical |
| naive timestamp as UTC   | no       | yes                      |

Every knob is individually overridable. Normalisation is a pure function
`normalize(&Value, &Profile) -> Value`; equality is defined on the canonical
encoding of normalised values.

### Column type unification

Before comparing, the engine pairs columns by name and computes a
*comparison type* for each pair from the two catalogs. Where the logical types
differ (SQLite stores timestamps as `TEXT`; MySQL stores booleans as
`TINYINT`), values from the weaker side are coerced into the stronger type.
Failed coercions are reported as differences, never swallowed.

## 5. Canonical encoding and digests (`trueup-core::codec`)

Each normalised value is encoded as `tag byte ‖ payload`, variable-length
payloads length-prefixed (LEB128). A row digest is the first 16 bytes of
BLAKE3 over the encodings of its columns in pair order. A set fingerprint is
`(row count, Σ digests mod 2¹²⁸)`: order-independent and cheap to combine,
which is what segment bisection (§7) needs.

The encoding is versioned (`CODEC_VERSION`). Golden vectors in
`crates/trueup-core/tests/golden.rs` freeze it.

## 6. Ordering: the merge-join invariant

Streaming diff is a merge-join of two key-sorted streams. It is only correct
if both engines sort keys **exactly** as trueup's comparator does. Text
collations are the classic trap (`en_US` in PostgreSQL vs `utf8mb4_0900_ai_ci`
in MySQL). trueup therefore:

1. orders with a **binary collation** on every engine
   (`COLLATE "C"` on PostgreSQL, `BINARY` on SQLite/MySQL, `*_BIN2` on SQL
   Server), which equals Rust's byte-wise UTF-8 order, and
2. **verifies** the invariant at run time: each stream must be strictly
   increasing under trueup's key comparator. A violation aborts the table with
   an explanatory error instead of producing a wrong diff.

SQL Server orders by UTF-16 code unit under `Latin1_General_100_BIN2`
(non-Unicode columns are widened to `nvarchar` first). That equals UTF-8
byte order except between characters outside the Basic Multilingual Plane
and U+E000–U+FFFF; a key mixing the two is caught by the check above.
`uniqueidentifier` keys are ordered by their text, since the native order
starts at byte 10. SQL Server has no row-value comparison, so composite
ranges are expanded (`a > x OR (a = x AND b >= y)`).

Composite keys are supported. Tables without a primary key may name a unique,
non-null key with `--key`; otherwise they are reported as not comparable.

## 7. Diff strategies

* **stream** (implemented): both sides stream every row in key order inside a
  read-only snapshot; trueup merges, normalises and compares in Rust. Exact,
  works on every engine, cost linear in table size.
* **bisect**: each side computes segment fingerprints *inside the
  database*; only segments whose fingerprints differ are streamed. The
  fingerprint is specified in `docs/design/bisect.md`
  (`trueup_core::fingerprint`, `FINGERPRINT_VERSION` 1): a text-canonical,
  length-prefixed row string, MD5, and exact 32-bit half sums. PostgreSQL and
  MySQL/MariaDB compute it in SQL; SQLite runs the Rust reference as a
  registered function. A cross-engine conformance suite proves SQL and Rust
  agree for every engine pair. A fingerprint may report a false difference
  (costing a segment scan) but never a false equality, so columns whose SQL
  text cannot mirror trueup's normalisation (floats, JSON, unmapped types)
  make the table fall back to `stream`. All segments of a range are
  fingerprinted in one pass per side, both sides concurrently; only
  differing segments are split again or streamed. `--strategy auto` (the
  default) bisects wherever possible.

Snapshot consistency: PostgreSQL uses `REPEATABLE READ READ ONLY`. MySQL and
MariaDB use InnoDB with `REPEATABLE READ` and
`START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY`. For live replicas a
`--recheck` pass (roadmap) re-reads differing keys to drop in-flight changes.

## 8. Plans (`trueup-plan`)

Direction: a plan makes **target** equal to **source**.

* Rows only in source → `INSERT`.
* Rows only in target → `DELETE`.
* Changed rows → `UPDATE … SET <changed columns>`.

### Ordering

Ordering is decided per **row operation**, not per table
(`trueup_plan::order`). Every insert, update and delete is a node; an edge
means "must run before":

* **Foreign keys** (target catalog, including self-references): a parent
  row is inserted before rows that point to it; a row stops pointing at a
  parent (update or delete) before that parent is deleted.
* **Unique constraints and unique indexes** (non-partial, on plain
  columns): the operation that releases a value (a delete, or an update
  moving away from it) runs before the operation that claims it (an insert,
  or an update moving to it). Chains such as `a → b, b → c` therefore apply
  in the right order, and a deleted row's value can be reused by a new row.

Ready operations are taken in phase order (inserts, updates, deletes), then
by the table-level foreign-key order, then by key, so a plan without
conflicts has the familiar shape; consecutive operations on the same table
and kind form one step (inserts are batched within it). Deletes run as late
as their edges allow, which keeps `ON DELETE CASCADE` from reaching rows
that are still to be repointed.

A **real cycle** — two rows swapping a unique value, or two new rows that
reference each other — is executed with deferred checks when every
constraint in it is deferrable. Otherwise the plan is refused before
anything runs, with the rows named; the diff report is still produced and
carries the reason. (Unique constraints are treated as non-deferrable.)

With `--park-unique-swaps`, a cycle made only of unique constraints is
broken instead: one update of the cycle is split into a move to a temporary
value (`NULL` where the column allows it, otherwise an out-of-range integer,
a `~trueup.park.N` text that fits the declared length, or an `ff…` UUID,
checked against every value in the plan), and a move from it to the final
value. Two updates of one row are ordered by their images (the one whose new
row is the other's old row runs first), so the inverse needs no new parking.
The plan records how many rows were parked (`parked`). A row outside the plan
already holding the temporary value makes the apply fail on the constraint,
and the transaction rolls back.

Plan files are format `trueup.plan/2`: steps list the row indices they run.

### Guards

Every `UPDATE` and `DELETE` carries the full old row in its `WHERE` clause
using null-safe equality (`IS NOT DISTINCT FROM` on PostgreSQL, `IS` on
SQLite, `<=>` on MySQL). Execution checks that each guarded statement affects
exactly one row; otherwise the whole transaction rolls back and the failing
key is reported. A plan can never overwrite a change made after the diff.

### Inverse

Because both sides' raw values are in the plan, its inverse is exact:
inserts become deletes, deletes become inserts, updates swap old and new, and
the order is reversed. `trueup plan show --inverse` renders it.

### Plan file

JSON, versioned (`format: "trueup.plan/1"`), containing the profile, source
and target identities (credentials stripped), per-table operations with raw
values, and a BLAKE3 hash of its canonical content. `trueup apply` refuses a
plan whose hash does not match. What you review (`plan show --sql`) is
rendered by the same code that executes.

## 9. Execution

Plans execute in a single transaction by default, statement by statement,
with literal values rendered for the target dialect. MySQL and MariaDB acquire
metadata locks on affected tables before validating the storage engine,
writable columns and unique keys. Their executor checks old values with
null-safe equality and compares text as UTF-8 bytes. It checks statement
warnings and verifies inserted and updated row images before commit.

## 10. Output

* Terminal summary per table (equal / only-in-source / only-in-target /
  changed / per-column change counts).
* `--format json`: versioned report schema (`trueup.report/1`).
* `--format markdown`: for pull-request comments (GitHub Action on roadmap).
* Exit codes follow `diff(1)`: `0` equal, `1` differences, `2` error.

### Attribution

For differing tables, low-cardinality columns (text, boolean, integer,
date; not a single-column key) are counted over the differing rows during
the comparison and over the whole table by `GROUP BY` inside each database.
A value is reported when it holds ≥ 20 % of the differences, its rate is
≥ 2× the table's, and z ≥ 3 against a binomial with the table's rate
(`trueup_engine::attribution`).

## 11. Testing strategy

* Unit and property tests in `core`, `plan`, `sql` (no database needed).
* Golden vectors freeze the canonical encoding.
* End-to-end tests run real engines in Docker: diff → plan → apply → re-diff
  must report zero differences, and apply of the inverse must restore the
  original target.
