# trueup

<!-- project-logo -->
<img src="brand/logo.svg" alt="trueup logo" width="72">

**Compare databases row by row, review the SQL that closes the gap, and undo the changes with an inverse plan.** trueup is a single Rust CLI for PostgreSQL, SQLite, MySQL, MariaDB and SQL Server, and [runs in the browser](https://trueup.korayoner.dev) for SQLite and CSV files.

[![CI](https://github.com/onerkoray/trueup/actions/workflows/ci.yml/badge.svg)](https://github.com/onerkoray/trueup/actions/workflows/ci.yml)
[![trueup-cli on crates.io](https://img.shields.io/crates/v/trueup-cli)](https://crates.io/crates/trueup-cli)
[![Release](https://img.shields.io/github/v/release/onerkoray/trueup?include_prereleases&label=release)](https://github.com/onerkoray/trueup/releases)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

[Download](https://github.com/onerkoray/trueup/releases/tag/v0.8.2) · [Try it in the browser](https://trueup.korayoner.dev) · [Quickstart](examples/quickstart/README.md) · [Türkçe](README.tr.md)

[Cite v0.8.2](CITATION.cff) · [DOI 10.5281/zenodo.25832373](https://doi.org/10.5281/zenodo.25832373)

Use trueup to validate a migration, compare staging with a reference database, or reconcile selected tables across engines. A comparison reports rows found on only one side and shows which columns changed on matching rows. It can also produce a plan that brings the **target** into line with the **source**.

## Install

Download **v0.8.2**, extract the archive, and put `trueup` or `trueup.exe` on your PATH. GitHub Releases includes SHA-256 checksums and builds for Linux x64, Windows x64, and macOS Intel and Apple Silicon. [Release assets](https://github.com/onerkoray/trueup/releases/tag/v0.8.2)

Install [trueup-cli from crates.io](https://crates.io/crates/trueup-cli) with Rust 1.89 or later and a C toolchain for bundled SQLite. The executable is named `trueup`.

```sh
cargo install --locked trueup-cli --version 0.8.2
trueup --version
```

## In the browser

**[trueup.korayoner.dev](https://trueup.korayoner.dev)** is [`web/`](web/): trueup compiled to WebAssembly together with SQLite: drop two SQLite databases or CSV files on the page and work through the differences as a review queue: counts of matched, missing, extra and changed rows; every planned row listed per table with filters by kind and by changed column; a side-by-side view of each row with its exact SQL statement; and keyboard triage (↑ ↓ to move, Enter to open, X to exclude a row from the plan, Space to select). Excluded rows are dropped from the plan in Rust (`narrowPlan`), which re-orders the remaining steps and re-seals the plan's hash, so a narrowed plan applies exactly as `trueup apply` would; each decision is logged and can be undone. Download the plan, its SQL or the report, or apply the plan and download the patched target. The page has no server side and its Content-Security-Policy forbids network requests, so the files never leave the machine. CSV files become one table (integer columns typed, empty cells `NULL`, the first column or `CSV key columns` as the key); a CSV file can also be compared with a table of a database. The page is published with GitHub Pages by [`pages.yml`](.github/workflows/pages.yml). To run it locally:

```sh
rustup target add wasm32-unknown-unknown
cargo build --release -p trueup-wasm --target wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130   # the version in Cargo.lock
wasm-bindgen --target web --no-typescript --out-dir web/pkg target/wasm32-unknown-unknown/release/trueup_wasm.wasm
python3 -m http.server -d web 8000
```

## Compare, review, apply, undo

Try the [SQLite quickstart](examples/quickstart/README.md) to create two sample databases locally. For an existing pair, replace the URLs with your own. The first URL is the reference state, and the second is the database that `apply` would change.

```sh
trueup diff sqlite://prod.db sqlite://staging.db --plan sync.json
trueup plan show sync.json --sql
trueup plan inverse sync.json -o undo.json
trueup apply sync.json sqlite://staging.db
trueup diff sqlite://prod.db sqlite://staging.db
```

To restore the rows this plan changed, run `trueup apply undo.json sqlite://staging.db`. The inverse uses the same row guards as the forward plan. A conflicting change after the forward plan can prevent undo.

For a cross-engine report without writing a plan:

```sh
trueup diff 'postgres://app@localhost/source?sslmode=require'   'mariadb://app@localhost/target?require_ssl=true'   --table customers --format markdown --sample 0
```

| Option | Use |
| --- | --- |
| `--table sales.orders` | Compare selected tables. Repeat for multiple tables. |
| `--key audit_log=event_id` | Use a unique, non-null key for a table without a primary key. Include the table with `--table audit_log` when selecting specific tables. |
| `--format json` or `--format markdown` | Save machine-readable output or a report for a pull request. |
| `--sample 0` | Omit sample rows from the report. Plan files still contain row data. |
| `apply PLAN TARGET --dry-run` | Print the SQL without executing it. |

`diff` returns **0** when it finds no differences, **1** when differences are found, and **2** on error. Inspect the report for skipped tables before relying on a result. Supply connection URLs through `TRUEUP_SOURCE` and `TRUEUP_TARGET` to keep them out of command history. Treat reports with samples, plan files, and rendered SQL as sensitive data.

## Large tables: compare inside the databases

By default (`--strategy auto`) trueup does not pull every row across the
network. Both databases fingerprint key ranges themselves, at the same time;
only ranges whose fingerprints differ are split again, and only small
differing ranges are streamed and compared row by row.

On a 2-million-row PostgreSQL table with six differing rows, PostgreSQL sent
**278 MiB** to trueup with `--strategy stream` and **1 MiB** with the
default: 133 segments fingerprinted, 20 127 of 4 million rows transferred,
identical report and identical plan.

The fingerprint is specified in [`docs/design/bisect.md`](docs/design/bisect.md)
and checked by a conformance suite that runs every engine pair (PostgreSQL,
MySQL, MariaDB, SQLite) against a Rust reference. It is allowed to be
over-cautious, never over-confident: a table with a column whose SQL form
cannot match trueup's comparison exactly (floating point, JSON) streams
instead, and `--strategy bisect` says which column.

PostgreSQL rows are read with `COPY (SELECT …) TO STDOUT (FORMAT binary)`
inside the snapshot, which carries less protocol overhead than a result
set; set `TRUEUP_PG_SCAN=query` to fall back to an ordinary query.

With PostgreSQL, `--jobs N` (default 4) spreads the work over N
connections per side that all read the same exported snapshot, so a
parallel comparison is still a comparison of one point in time. Several
tables are handed out whole, one per connection pair as each frees up, for
both strategies; a single table under bisection splits its segments
instead. Reports and plans are identical to `--jobs 1` as long as the plan
fits `--max-plan-changes`. MySQL,
MariaDB and SQLite cannot share a snapshot across connections and use one.

On one machine with no network cost, streaming can still be faster; the
fingerprints trade database CPU for network transfer.

## Where do the differences come from?

A count of differing rows says *that* something is wrong; trueup also says
*where*. For every differing table it looks for column values that hold the
differences:

```text
orders        19957           0           0          43  DIFFERS
            · amount: 43 row(s) differ
            → country = DE: 40 of the differences (93 %), 7× the table's rate (40 of 2500 rows)
```

A value is named only when it holds at least a fifth of the differences, its
difference rate is at least twice the table's, and the excess is
statistically clear (z ≥ 3), so a slice that is simply large is not blamed.
The whole-table counts are one `GROUP BY` per candidate column, run inside
each database; `--no-attribution` skips them.

## Live replicas: separate lag from real differences

A replica that is a few seconds behind differs from its primary in the rows
written during those seconds. `--recheck` waits, then reads every differing
row again on both sides, in a fresh snapshot, and counts only the rows that
still differ:

```sh
trueup diff "$PRIMARY_URL" "$REPLICA_URL" --recheck 30s
```

```text
orders     1999870           4           0         126  ok
         ↻ recheck after 30.0 s: 130 of 130 converged (in flight), 0 persist
note: 130 differing row(s) agreed when read again after 30.0 s: they were in flight …
```

The second read fetches only the differing keys (`(key) = (…) OR …`, 200
per query), so it costs little even on large tables. Up to `--recheck-max`
rows per table (100 000) are read again; any beyond that still count as
differences. `--recheck` cannot be combined with `--plan`: a plan built from
the first read would also rewrite rows that had already caught up.

## Verify a masked copy

A masked or anonymised copy of production should differ from it in the
masked columns, in every row, and nowhere else. trueup checks exactly that:

```sh
trueup diff "$PROD_URL" "$MASKED_URL" \
  --expect-changed-columns users.email,users.phone,'*.ssn' --min-changed-share 0.99
```

```text
expectation BROKEN: only users.email, users.phone, *.ssn may change
  · public.users.email: 99 812 of 100 000 row(s) changed (99.8 %)
  · public.users.phone: 61 077 of 100 000 row(s) changed (61.1 %)
  ✗ public.users.plan changed in 3 row(s) but is not expected to change
  ✗ public.users.phone changed in 61.1 % of rows, below 99.0 %: real values may remain
```

The run passes (exit 0) only if every difference is a change in an expected
column. Rows added or removed, a change in any other column, a table that
could not be compared, and an expected column that changed in no row (the
masking did not run) all fail it. The share of rows each masked column
changed in is reported; values that are `NULL` on both sides count as
unchanged, so set `--min-changed-share` to what your data allows. `table.*`
allows a whole table to change without demanding it.

## Reports

`--format text` (default), `json`, `markdown` (pull-request comments) or
`html`: one self-contained page with no scripts or external assets, safe to
attach to a ticket. `--report-json` writes the JSON alongside any format.

## GitHub Action

Check a migration, a replica or a seeded staging database on every pull
request. The action downloads the release binary, verifies its checksum,
writes the report to the job summary and keeps **one** comment on the pull
request up to date.

```yaml
permissions:
  contents: read
  pull-requests: write

jobs:
  data:
    runs-on: ubuntu-latest
    steps:
      - uses: onerkoray/trueup@73ca493a880ae1f156307bfe42b103586b7567d1
        with:
          version: v0.8.2
          source: ${{ secrets.REFERENCE_DB_URL }}
          target: ${{ secrets.STAGING_DB_URL }}
          args: --table orders --table customers
```

| input | default | |
|---|---|---|
| `source`, `target` | required | connection strings; pass them from secrets, they are masked and never placed on a command line |
| `args` | | extra `trueup diff` arguments |
| `fail-on-difference` | `true` | fail the step when the databases differ |
| `comment` | `auto` | `auto`, `always` or `never` |
| `comment-id` | `default` | separate sticky comments for several checks in one PR |
| `show-rows` | `false` | include example keys, changed values and segment values; off because comments can be public |
| `plan` | | write a sync plan (upload it with `actions/upload-artifact`) |
| `version` / `binary` | action tag / | pin a release, or use a binary you built |

Outputs: `differences`, `exit-code`, `report-markdown`, `report-json`,
`comment-url`. Names and values in the comment are escaped, so database
content cannot format it or mention anyone. Pull requests from forks get a
read-only token; the action then reports in the job summary only.

## Supported engines

| Engine | Compare, plan, and apply |
| --- | --- |
| PostgreSQL 12+ | Use `postgres://…`. Append `?sslmode=require` for TLS with certificate and hostname verification against the system trust store. |
| SQLite 3 | Use `sqlite://path/to/file.db`. |
| MySQL 8.4 | Use `mysql://…/database`. InnoDB tables. |
| MariaDB 11.4 | Use `mariadb://…/database`. InnoDB tables. |
| SQL Server 2017+ | Use `sqlserver://user:password@host:1433/database`. The database must allow snapshot isolation. |

For MySQL and MariaDB, append `?require_ssl=true` for TLS with certificate and hostname verification. The URL database is the default scan scope. The adapter handles unsigned BIGINT, decimal values, binary columns, and microsecond timestamps. MariaDB exposes its JSON alias as text. Zero dates, extended or negative TIME durations, and unsupported types fail the scan explicitly.

For SQL Server, TLS with certificate verification is the default; add `?ca=/path/ca.pem` to trust a private CA or `?encrypt=false` for a plain connection (there is no option to skip verification). Reads run in one `SNAPSHOT` transaction, so run `ALTER DATABASE … SET ALLOW_SNAPSHOT_ISOLATION ON` once. Keys sort by code unit (`Latin1_General_100_BIN2`) whatever the column collation, so `Z` and `z`, or `ab` and `ab `, are different keys, as on every other engine. Apply guards compare text in binary and check lengths, because `=` in SQL Server ignores trailing spaces. `rowversion` columns are left out (they differ in every database), computed columns are compared but not written, and `IDENTITY` values are inserted with `IDENTITY_INSERT`. Tables with triggers or cascading foreign keys are outside the apply scope. On SQL Server 2019 and later, segment fingerprints are computed in the database (through a UTF-8 collation) and agree with every other engine in the conformance suite; but `HASHBYTES` costs more per row than streaming the row, so `auto` streams SQL Server tables and `--strategy bisect` uses fingerprints only when asked, for links where moving rows is the expensive part.

## How plans protect the target

- **Consistent reads.** Each side is scanned in its own snapshot. trueup streams rows in key order and checks that order as it reads.
- **Foreign-key ordering.** Inserts put parent rows first. Deletes put child rows first. Supported self-references are ordered within the table.
- **Guarded writes.** Updates and deletes check old values for supported writable columns and must affect the expected number of rows. A failed guard rolls back the transaction. PostgreSQL types without supported equality, such as `json`, cannot participate in this check.
- **Unique constraints.** A value is released before it is claimed. Rows that swap or rotate unique values have no statement order, so the plan is refused with the rows named; `--park-unique-swaps` moves one row of each swap to a temporary value first (`NULL` where allowed, else an unused value of the column's type) and gives it its final value last, all in the apply's transaction.
- **Review and undo.** The SQL preview uses the same renderer as `apply`. Run `trueup apply` to enforce the row-count checks and transaction rollback. Keep the inverse plan to restore the affected row values.
- **MySQL and MariaDB checks.** Apply revalidates target columns and keys under metadata locks and verifies written row values before committing. It requires all writable target columns and a unique, non-null writable key. Tables with triggers or cascading foreign-key actions are outside the supported apply scope.

The current strategy streams the table rows and retains generated plans in memory. Large tables can take time to scan. Check report notes for plan truncation before applying.

## Comparison profiles

The report and plan record the comparison profile. The default `cross-engine` profile uses microsecond timestamps, compares floats to 15 significant digits, and ignores insignificant decimal scale and fixed-width character padding. Use `--profile strict` for nanosecond timestamp comparison and bit-exact float comparison. Precision can only be as fine as what the source engine stores.

Use `--timestamp-precision millis`, `--float-digits 6`, `--empty-string-null`, or `--ignore-case` for specific comparisons. See [Architecture](ARCHITECTURE.md) for normalization, key ordering, and plan format details.

To rehearse a PostgreSQL migration before comparing rows, try [PgChangeProof](https://github.com/onerkoray/pgchangeproof). Its [interactive preview](https://pgchangeproof.korayoner.dev/#demo) shows how statement order changes the outcome on PostgreSQL 16, 17 and 18.

## Contribute

For a comparison bug, include a minimal schema, example rows and the command you ran. [Contributing](CONTRIBUTING.md) · [Discussions](https://github.com/onerkoray/trueup/discussions) · [Security reporting](SECURITY.md)

trueup is licensed under [Apache-2.0](LICENSE).
