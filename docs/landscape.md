# Landscape (December 2026)

Why trueup exists, and what it learned from the tools before it. Facts below
are from each project's own documentation; corrections are welcome.

## Datafold `data-diff` (archived)

Python, cross-database, hash-based bisection: segments are checksummed inside
each database and only mismatching segments are drilled into. Datafold stopped
developing it on 17 May 2024 to focus on its commercial cloud product; the
repository is read-only. Community forks continue (`reladiff`, and
`namidiff` which adds cross-database normalisation fixes for empty-string/NULL
handling and timestamp precision).

**Taken:** bisection is the right strategy at scale (trueup `bisect`, v0.3).
**Different:** trueup produces a sync plan, and gates in-database hashing per
engine pair behind a conformance suite, because normalisation mismatches are
exactly where the forks are still fixing bugs.

## Crunchy Data `pgCompare`

Java, Apache-2.0. Compares Oracle, PostgreSQL, DB2, MariaDB, MySQL and SQL
Server; stores results in a separate PostgreSQL "repository" database;
parallel, hash-based, with a re-check pass for out-of-sync rows. Documented
limits: timestamps compared to the second, no `blob`/`bytea`, boolean
limitations across platforms, low- vs high-precision floats not comparable.

**Taken:** re-checking differing keys on live systems (`--recheck`, v0.3).
**Different:** no repository database; nanosecond-capable comparison with a
declared profile; binary columns supported.

## Google `data-validation-tool` (DVT)

Python on Ibis; broad connector list aimed at warehouse migrations. Strong at
aggregate validation (counts, sums, group-by) and schema validation; row-hash
validation on a subset of engines.

**Different:** trueup is row-exact first and produces a plan.

## `datadiffer` (2026)

Python, MIT, v0.1 (July 2026). Pulls both sides into local DuckDB (capped at
50M rows / 10 GiB per side), reports per-column change rates and **segment
attribution** (which slices concentrate the changes), ships a GitHub Action
that comments on pull requests and an MCP server.

**Taken:** segment attribution and PR comments are good ideas (v0.4).
**Different:** streaming merge with no row cap; sync plans.

## Engine-specific sync tools

`pt-table-sync` (Percona, MySQL) and `pg_comparator` (PostgreSQL/MySQL, Perl)
can synchronise, but each is tied to its engines and neither orders work by
foreign keys or guards updates against concurrent change.

## Commercial

Redgate SQL Data Compare and dbForge Data Compare generate sync scripts for
SQL Server and others. trueup aims at the same outcome as open source, in CI,
across engines.
