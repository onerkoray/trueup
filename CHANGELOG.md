# Changelog

## v0.4.0

- GitHub Action (`uses: onerkoray/trueup@v0.4.0`): checksum-verified binary
  download, job summary, one sticky pull-request comment per `comment-id`,
  `fail-on-difference`, outputs for later steps. Self-tested on every pull
  request.
- Markdown reports escape every name and value (no formatting, HTML or
  `@mentions` from database content), show the comparison method per table
  and, when samples are on, example keys and changed values.
- `--report-json PATH` writes the JSON report alongside any `--format`.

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
