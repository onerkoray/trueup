# Changelog

## Unreleased

### Changed

- The page follows the korayoner.dev site kit (scripts/kit/): one head with canonical address, theme colours, a favicon set (SVG, ICO, 96 px PNG, touch icon) and a social card (og.png); the family logo tile; a footer with the licence, the source and the other projects. CI checks that the page still matches the kit.

## v0.8.0

- **A review workspace in the browser.** The page at trueup.korayoner.dev
  now lists every planned row, not only the report's samples: counts of
  matched, missing (insert), extra (delete) and changed (update) rows;
  tables with their difference counts; filters by kind and by changed
  column; search by key or value; a side-by-side view of a row with the
  exact statement the plan runs for it; and keyboard triage (↑ ↓, Enter, X,
  Space, `/`). Rows can be excluded from the plan one by one or in bulk;
  each decision is logged and can be undone, and the plan, its SQL and the
  patched file follow the decisions. Light and dark themes; Inter and
  JetBrains Mono are served with the page.
- **`Plan::narrow`.** Keeps a chosen subset of a plan's row changes,
  orders the steps again and re-seals the hash, so the narrowed plan loads
  and applies like any other. Plans that park unique swaps are refused,
  since dropping one half of a swap would break the other. The WebAssembly
  build exposes it as `narrowPlan`, and `planSql` renders a plan as SQLite
  SQL.

## v0.7.0

- **Key lists as IN.** Point reads for a set of single-column keys
  (`--recheck`, and tools that read rows by key) render `col IN (…)` instead
  of an OR chain; PostgreSQL plans it as one `= ANY` probe. Composite keys
  keep the portable OR of row equalities. Measured with Stunt on a
  16-million-row PostgreSQL database: a 160,000-row subset read in 3.2 s
  instead of 5.5 s.
- **Declared column types.** Catalog columns carry `declared_type` when the
  engine records more than the bare type name: MySQL and MariaDB
  `COLUMN_TYPE` (`varchar(80)`, `decimal(24,6)`, `timestamp(6)`; display
  widths such as `bigint(20)` are dropped), SQL Server lengths in characters,
  `max`, precision and scale. PostgreSQL and SQLite already spell these in
  `type_name`. Nothing in comparison or SQL rendering reads the field; it is
  for tools that recreate a schema. Plans and reports omit it when empty, so
  their JSON is unchanged.

## v0.6.0

Every roadmap item is in: SQL Server, a browser build, faster PostgreSQL
scans and comparison, parallel tables, unique swaps and live-replica
rechecks. Plans written by v0.5.0 still load and apply.


- **trueup in the browser.** `trueup-wasm` compiles the engine and the
  SQLite adapter to WebAssembly (SQLite from `sqlite-wasm-rs`, no C
  toolchain). The page in `web/` opens two dropped SQLite or CSV files as
  in-memory databases, shows the HTML report, the SQL plan and the text
  report, applies the plan, and downloads the patched SQLite or CSV file.
  Nothing is uploaded: the page's CSP allows no network requests. CI builds
  the module and runs a Node smoke test; `pages.yml` deploys the page.
  Under the hood: tokio's multi-threaded runtime is now native-only, the
  SQLite adapter reads rows inline on wasm, `Instant` comes from
  `web-time`, and SQLite connections can be opened from and saved to bytes.

- **SQL Server.** `sqlserver://user:password@host/database` (or `mssql://`)
  for SQL Server 2017 and later: catalog from `sys.*` (primary keys, unique
  indexes, foreign keys, identity and computed columns), reads in one
  `SNAPSHOT` transaction, keys ordered by code unit under
  `Latin1_General_100_BIN2` with composite ranges expanded, and guarded
  apply in one `XACT_ABORT` transaction with `IDENTITY_INSERT` for
  identity columns. Guards compare text in binary and check lengths,
  because SQL Server's `=` ignores trailing spaces and the column
  collation's case rules. TLS verifies the certificate (`ca=` for a
  private CA, `encrypt=false` for none). Tested against SQL Server 2022 in
  CI, including SQLite ↔ SQL Server sync both ways. On SQL Server 2019+
  segment fingerprints run in the database (`HASHBYTES` over the row's
  UTF-8 text) and join the cross-engine conformance suite; because they
  cost more per row than streaming, `auto` streams SQL Server tables and
  `--strategy bisect` opts in.

- **Faster row comparison.** Identical raw values are prepared once
  instead of twice, integers no longer take four allocations on their way
  to the cross-engine decimal form, and decimal comparison no longer builds
  padded strings. Streaming 3 million integer rows went from 4.2 s to
  3.1 s and the profiled instruction count fell by 45 %, with identical
  reports.

- **PostgreSQL scans use binary `COPY`.** Rows stream as
  `COPY (SELECT …) TO STDOUT (FORMAT binary)` in the same snapshot, decoded
  straight from the wire format. Reports are identical; on 6 million
  narrow rows streamed from a local server, client CPU fell by about 9 %
  and wall time by 6–8 % (the comparison itself now dominates).
  `TRUEUP_PG_SCAN=query` restores the old path.

- **Unique swaps can be planned.** Rows that exchange or rotate unique
  values used to make the plan impossible. With `--park-unique-swaps`, one
  row of each cycle is parked on a temporary value first: `NULL` where the
  column allows it, otherwise the lowest integer of its type (highest when
  unsigned), a `~trueup.park.N` text within the declared length, or an
  `ff…` UUID, checked against every value of the plan. It then takes its
  final value once the others have moved. Each swap adds one guarded
  update; the plan file records `parked`, `plan show` and the SQL preview
  say so, and the inverse plan restores the original values in a valid
  order. Without the flag the refusal now names the option. Tested on
  SQLite, PostgreSQL, MySQL 8.4 and MariaDB 11.4.

- **Parallel tables.** With PostgreSQL and more than one table, `--jobs`
  now spreads whole tables over the connection pairs that share the
  exported snapshot, for streaming as well as bisection; each lane runs on
  its own thread, so decoding and comparing use several cores. Reports and
  plans are identical to `--jobs 1` (tables keep their order). The plan
  change budget (`--max-plan-changes`) is split between lanes, so when it
  runs out, which rows were kept can differ. On 8 tables of 400 000 rows,
  stream went from 12.3 s to 8.7 s on a 2-core machine.

- **`--recheck` for live replicas.** After the comparison, trueup waits
  (`--recheck 30s`), then reads every differing row again on both sides in a
  fresh snapshot. Rows that now agree were in flight (replication lag,
  concurrent writes) and no longer count; the report shows how many
  converged and how many persist. Point reads use the key list
  (`(key) = (…) OR …`), 200 keys per query, on PostgreSQL, MySQL/MariaDB and
  SQLite. `--recheck-max` caps the rows per table (100 000); rows beyond it
  still count. Not combinable with `--plan`.

- **Verify masked copies.** `--expect-changed-columns users.email,*.ssn`
  passes only if every difference is a change in those columns: rows added
  or removed, any other changed column, a table not compared, or an expected
  column that changed in no row fail the run. The share of rows each masked
  column changed in is reported; `--min-changed-share` fails below it. The
  result is in every report format, as `expectation` in JSON.
- **HTML report.** `--format html` writes one self-contained page (no
  scripts, no external assets, a restrictive Content-Security-Policy) with
  totals, tables, concentrations, example rows and the expectation.

## v0.5.0

- **Row-level plan ordering.** Every insert, update and delete is ordered by
  foreign keys *and* unique constraints: values are released before they are
  claimed (`a@ → b@` after `b@ → c@`; a deleted row's email can be reused by
  a new row), and tables that reference each other apply in one pass unless
  the rows themselves form a cycle. A genuine cycle (a unique swap) is
  refused before anything runs, the rows are named, and the diff report is
  still returned. Previously such plans failed half-way at apply time and
  rolled back.
- Catalogs read unique indexes (PostgreSQL `CREATE UNIQUE INDEX`, SQLite
  unique constraints and indexes) in addition to unique constraints.
- Plan format `trueup.plan/2` (steps carry row indices); `/1` plans must be
  re-created with `trueup diff --plan`.

## v0.4.1

- Shorten the GitHub Action description to meet Marketplace metadata requirements.

## v0.4.0

- GitHub Action (`uses: onerkoray/trueup@v0.4.0`): checksum-verified binary
  download, job summary, one sticky pull-request comment per `comment-id`,
  `fail-on-difference`, outputs for later steps. Self-tested on every pull
  request.
- Markdown reports escape every name and value (no formatting, HTML or
  `@mentions` from database content), show the comparison method per table
  and, when samples are on, example keys and changed values.
- `--report-json PATH` writes the JSON report alongside any `--format`.
- Segment attribution: reports name the column values that concentrate the
  differences (`country = DE: 40 of the differences (93 %), 7× the table's
  rate`). Values are counted over differing rows while comparing; whole-table
  counts come from one `GROUP BY` per candidate column inside each database.
  A slice is reported only if it holds ≥ 20 % of the differences, its rate is
  ≥ 2× the table's and the excess is significant (z ≥ 3), so large slices
  are not mistaken for causes. `--no-attribution` turns it off.

## v0.3.0

- Parallel bisection (`--jobs`, default 4): on PostgreSQL, extra connections
  import the main connection's snapshot (`pg_export_snapshot` / `SET
  TRANSACTION SNAPSHOT`), so every worker reads exactly the same data.
  MySQL/MariaDB and SQLite cannot share a snapshot between connections and
  stay on one.
- Tagged releases build and attach the Linux, macOS and Windows packages
  automatically.

- In-database row fingerprints (`FINGERPRINT_VERSION` 1): specification, Rust
  reference, SQL for PostgreSQL and MySQL/MariaDB, and a Rust-backed SQLite
  function. Key-range scans and segment boundaries in every connector.
- `--strategy auto|stream|bisect` and `--segment-rows`: compare large tables
  by fingerprinting key ranges inside both databases concurrently and
  streaming only differing ranges (278 MiB → 1 MiB on a 2 M-row PostgreSQL
  table with six differences). Reports show the strategy, segments and rows
  transferred per table.
- Cross-engine conformance suite: SQLite, PostgreSQL, MySQL and MariaDB, every
  pair, whole tables and segments, checked against the Rust reference.

## v0.2.0-beta.1

- MySQL 8.4 and MariaDB 11.4 support for InnoDB comparisons and reversible, guarded synchronization.
- Verified PostgreSQL TLS via `sslmode=require`.
- Schema and exact row-image checks for MySQL/MariaDB apply, with transactional rollback on failure.
- End-to-end coverage with PostgreSQL, SQLite, MySQL and MariaDB.
- On-demand binary packaging for Linux, Windows and macOS.

## v0.1.0 foundation

### Added
- Engine-neutral value model, `strict` and `cross-engine` comparison profiles,
  versioned canonical encoding with golden vectors.
- Streaming merge-join diff with run-time verification of key order.
- Column type unification across engines (e.g. SQLite TEXT timestamps vs
  PostgreSQL `timestamptz`).
- Synchronisation plans: FK-ordered steps (Tarjan SCC), row-level ordering for
  self-referencing tables, guarded UPDATE/DELETE, exact inverse, BLAKE3-sealed
  plan files.
- PostgreSQL and SQLite adapters.
- CLI: `diff`, `plan show`, `plan inverse`, `apply`; text, JSON and Markdown
  reports; diff(1)-style exit codes.
