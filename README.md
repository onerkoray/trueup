# trueup

<!-- project-logo -->
<img src="brand/logo.svg" alt="trueup logo" width="72">

**Diff two databases row by row, even across engines, and close the gap with
a plan you can review, that refuses to overwrite concurrent changes, and that
can be undone.**

[![CI](https://github.com/onerkoray/trueup/actions/workflows/ci.yml/badge.svg)](https://github.com/onerkoray/trueup/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

```text
$ trueup diff sqlite://prod.db sqlite://staging.db --plan sync.json

table          equal     +source     +target     changed  status
customer           1           1           1           1  DIFFERS
            · vip: 1 row(s) differ
employee           1           2           2           0  DIFFERS
region             1           1           1           1  DIFFERS
            · name: 1 row(s) differ

plan written to sync.json (4 insert(s), 2 update(s), 4 delete(s))

$ trueup plan show sync.json
execution order:
   1. insert        1 row(s)  region       ← parents first
   2. insert        1 row(s)  customer
   3. insert        2 row(s)  employee     ← rows ordered: manager before report
   4. update        1 row(s)  region
   5. update        1 row(s)  customer
   6. delete        2 row(s)  employee     ← children first
   7. delete        1 row(s)  customer
   8. delete        1 row(s)  region

$ trueup apply sync.json sqlite://staging.db
applied 8 statement(s), 10 row(s); committed
```

## Why another data-diff tool

Open-source data diffing lost its best-known tool when Datafold archived
`data-diff` in May 2024. The tools that remain **report** differences. trueup
also **resolves** them, safely:

| | trueup | data-diff forks | pgCompare | Google DVT |
|---|---|---|---|---|
| Runtime | single Rust binary | Python | Java + a Postgres repository DB | Python |
| Cross-engine | ✅ | ✅ | ✅ | ✅ |
| Timestamp precision | ns, declared in a profile | — | seconds | — |
| `bytea` / BLOB columns | ✅ | — | not supported | — |
| Sync plan ordered by foreign keys | ✅ | not offered | not offered | not offered |
| UPDATE/DELETE guarded by the old row | ✅ | — | — | — |
| Exact inverse plan (undo) | ✅ | — | — | — |

See [`docs/landscape.md`](docs/landscape.md) for the details and sources.

## What "equal" means is explicit

Comparing PostgreSQL to SQLite (or MySQL to SQL Server) forces decisions: is
`1` equal to `1.00`? `TRUE` to `1`? a `timestamptz` to a `TEXT` timestamp?
trueup puts every such decision in a named **profile** that is recorded in the
report and in the plan:

| | `strict` | `cross-engine` (default) |
|---|---|---|
| timestamps compared to | nanoseconds | microseconds |
| floats | bit-exact | 15 significant digits |
| `1` vs `1.00` | different | equal |
| `TRUE` vs `1` | different | equal |
| `CHAR(n)` padding | significant | ignored |
| JSON key order | ignored | ignored |

Override any knob: `--timestamp-precision millis`, `--float-digits 6`,
`--empty-string-null`, `--ignore-case`.

## Safety model

* **Snapshot reads.** Each side is read inside one read-only snapshot.
* **Order verification.** Keys are sorted with a binary collation on every
  engine and the merge verifies the order as it streams; a collation surprise
  aborts with an explanation instead of a wrong diff.
* **Guards.** Every `UPDATE`/`DELETE` names the full old row with null-safe
  equality and must affect exactly one row. If the target changed after the
  diff, the whole transaction rolls back.
* **What you review is what runs.** `plan show --sql` and `apply` use the same
  renderer. Plan files carry a BLAKE3 hash; edited plans are rejected.
* **Undo.** `trueup plan inverse sync.json -o undo.json` restores the target.

## Install

```sh
cargo install --git https://github.com/onerkoray/trueup trueup-cli
```

The **Build binaries** GitHub Actions workflow packages a locked release build
with a SHA-256 checksum for Linux x64, macOS arm64 and x64, and Windows x64.
Download the archive and checksum from the workflow run's artifacts.

Prebuilt binaries for Linux, macOS and Windows arrive with v0.2.

## Usage

```sh
# compare everything; exit code 0 = identical, 1 = differences, 2 = error
trueup diff postgres://user@prod/app postgres://user@staging/app

# only some tables; a key for a table without a primary key
trueup diff $SRC $DST -t sales.orders -t customers --key audit_log=event_id

# cross-engine, Markdown for a pull-request comment
trueup diff postgres://user@db/app sqlite://snapshot.db -f markdown

# plan, review, apply, undo
trueup diff $SRC $DST --plan sync.json
trueup plan show --sql sync.json
trueup apply sync.json $DST
trueup plan inverse sync.json -o undo.json
```

Connection strings can come from `TRUEUP_SOURCE` / `TRUEUP_TARGET` to keep
passwords out of shell history. Passwords are never written to reports or
plans.

## Engines

| Engine | Status |
|---|---|
| PostgreSQL 12+ | ✅ diff, plan, apply, TLS |
| SQLite 3 | ✅ diff, plan, apply |
| MySQL 8.4 / MariaDB 11.4 | ✅ diff, plan, apply on InnoDB |
| SQL Server | v0.2 |

For PostgreSQL TLS, append `?sslmode=require` to the connection URL. trueup
requires encryption and verifies the server hostname and certificate chain
against the system trust store. Install your database CA there if it is private.
Omitting `sslmode`, or using `sslmode=prefer` or `sslmode=disable`, keeps
the existing plaintext connection behavior.

Use `mysql://USER@HOST/DATABASE` or `mariadb://USER@HOST/DATABASE` for
MySQL and MariaDB. The URL database is the default scan scope. Append
`?require_ssl=true` to require TLS with certificate and hostname verification.
Both engines use the same SQL dialect in plan files. Example:

```sh
trueup diff 'mysql://app@localhost/source' 'mariadb://app@localhost/target' --plan sync.json
trueup plan show sync.json --sql
trueup apply sync.json 'mariadb://app@localhost/target'
```

MySQL/MariaDB scans use InnoDB repeatable-read snapshots, UTF-8 byte order
for text keys, and UTC for `TIMESTAMP`. The adapter supports integers
(including unsigned BIGINT), DECIMAL, floating-point values, strings, binary
data, dates, clock times, timestamps, MySQL JSON and MariaDB UUID. MariaDB's
JSON alias is read as text, as exposed by its catalog. Zero dates, extended
or negative TIME durations and unimplemented types fail the scan explicitly.

Plan generation requires every writable target column and a non-null,
unique writable key. Apply validates the target schema, guards old writable
values and verifies written row images before committing. Apply supports
ordinary foreign keys and rejects cascading foreign keys and visible triggers
on affected tables. Use an account that can inspect the relevant dependency
and trigger metadata. Trigger-bearing tables are outside the supported apply
scope. Generated columns are compared and omitted from writes.

## Architecture

Six crates with a strict dependency direction; the core does no I/O and
builds for WebAssembly. Read [`ARCHITECTURE.md`](ARCHITECTURE.md) — it is the
contract the code is tested against — and [`ROADMAP.md`](ROADMAP.md).

## Contributing

Bug reports with a minimal `CREATE TABLE` + `INSERT` reproduction are the
most valuable contribution. See [`CONTRIBUTING.md`](CONTRIBUTING.md).
Questions go to [Discussions](https://github.com/onerkoray/trueup/discussions).

## License

Apache-2.0. Türkçe özet: [README.tr.md](README.tr.md).
