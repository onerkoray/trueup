# Roadmap

Milestones are cut when their exit criteria pass in CI, not by date.

## v0.1 — foundation

- [x] Engine-neutral value model, comparison profiles, canonical encoding
- [x] Streaming merge-join diff with run-time ordering verification
- [x] Column type unification across engines
- [x] FK-graph ordering (Tarjan SCC), self-referencing row ordering
- [x] Guarded, reversible plans; plan file with integrity hash
- [x] PostgreSQL and SQLite adapters
- [x] CLI: `diff`, `plan show`, `apply`; text / JSON / Markdown output
- Exit: PG→PG and PG→SQLite end-to-end (diff → apply → re-diff = 0,
  inverse restores the original) green in CI.

## v0.2 — more engines (beta)

- [x] PostgreSQL TLS with server certificate and hostname verification
- [x] MySQL 8.4 / MariaDB 11.4 adapter, InnoDB snapshots and guarded apply
- [x] MySQL ↔ MariaDB and MySQL/MariaDB ↔ PostgreSQL and SQLite integration tests
- [x] SQL Server adapter (`tiberius`): snapshot reads, binary key order, guarded apply, in-database fingerprints on 2019+ (opt-in bisect)
- [x] Cross-engine conformance suite: one fixture, every engine pair (fingerprints)
- [x] On-demand CI binary packages for Linux, macOS, and Windows
- [x] Attach the packages to tagged releases

## v0.3 — scale

- [x] `bisect` strategy: in-database segment fingerprints per dialect, gated by
  the conformance suite
- [x] Parallel segment workers sharing one exported snapshot (PostgreSQL)
- [x] Parallel tables: whole tables spread over the same snapshot-sharing connection pairs
- [x] PostgreSQL `COPY … (FORMAT binary)` scan path
- [x] `--recheck` for live replicas: differing rows read again after a delay

## v0.4 — workflow

- [x] GitHub Action: diff on pull request, Markdown summary as a sticky comment
- [x] Segment attribution: which slices (`country = 'DE'`) concentrate changes
- [x] HTML report: one self-contained page, no scripts
- [x] Row-level ordering: multi-table foreign-key cycles without a row-level cycle apply in one pass
- [x] Unique constraints: release before claim; swaps detected and refused with the rows named
- [x] Unique swaps via a temporary value (opt-in, `--park-unique-swaps`)

## v0.5 — browser

- [x] The engine + SQLite compiled to WebAssembly: drop two `.sqlite` or CSV
  files on a page, get the diff and the plan, apply it and download the
  patched file; nothing leaves the machine (`web/`, deployed by `pages.yml`)

## Integrations

- [x] Masked copies: verify that a copy differs from production only in the
  masked columns, in every row (`--expect-changed-columns`, `--min-changed-share`)
