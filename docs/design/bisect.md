# Design: in-database fingerprints and bisection

Status: implemented (v0.3.0-dev): fingerprints, conformance suite and the
`bisect` strategy, which `--strategy auto` (the default) uses where possible.

## Problem

`stream` moves every row of both tables to trueup. For a 200 M-row table
with 30 changed rows that is 400 M rows over the network to find 30. Datafold's
data-diff showed the fix: let each database checksum key ranges itself and
only descend into ranges whose checksums differ. Its weak spot was keeping the
checksums of *different engines* in agreement; its forks are still fixing
normalisation bugs there. trueup's answer is a written specification, a Rust
reference implementation, and a suite that proves every engine against it.

## Fingerprint specification (`FINGERPRINT_VERSION` 1)

Defined on values *after* coercion to the column pair's comparison type and
the profile's normalisation (`trueup_core::normalize::prepare`):

| comparison type | `text(v)` |
|---|---|
| bool | `1` / `0` |
| int, decimal | plain decimal, no exponent; scale trimmed when the profile ignores it |
| text | the string (CHAR padding trimmed when the profile says so) |
| bytes | lowercase hex |
| date | days since 1970-01-01 |
| time | nanoseconds since midnight, floored to the profile precision |
| timestamp, timestamptz | nanoseconds since the epoch (UTC), floored to the profile precision |
| uuid | 32 lowercase hex digits |
| float, JSON, other | **not fingerprintable** → the table streams |

```
field(v)  = "N" if NULL, else "V" ‖ byte_length(text(v)) ‖ ":" ‖ text(v)
row       = field(c1) ‖ … ‖ field(cn)
digest64  = first 8 bytes of MD5(row), big-endian
segment   = (count, Σ digest64 >> 32, Σ digest64 & 0xffffffff)
```

The length prefix makes column boundaries unambiguous; splitting the 64-bit
digest into two 32-bit sums keeps every engine's `SUM` exact.

### Safety rule

A fingerprint may disagree where the row comparison would agree (a false
positive costs one segment scan). It must **never** agree where the row
comparison would disagree. Hence:

* only conversions SQL can mirror exactly are allowed per side
  (`fingerprint::side_supported`): e.g. a zoned/naive timestamp pair is
  fingerprintable only when the profile treats naive timestamps as UTC,
  because otherwise trueup reports such rows as changed;
* PostgreSQL `CHAR(n)` under a profile that keeps padding is not pushed
  down, because `bpchar::text` drops the padding trueup keeps;
* case-insensitive and Unicode-normalising profiles are not pushed down,
  because engines and Rust case-fold differently.

### Engines

* **PostgreSQL** and **MySQL/MariaDB** compute `text(v)` in SQL
  (`trueup_sql::fingerprint`), `md5()` / `MD5()` and exact `SUM`s.
* **SQLite** has no MD5; the connector registers `trueup_fp(…)`, a scalar
  function that runs the Rust reference inside SQLite, so parity holds by
  construction.

### Conformance

`crates/trueup-engine/tests/conformance.rs` loads the same 3 000 rows
(pre-epoch timestamps, empty strings vs NULL, multibyte text, 2038 edge,
empty bytes, nil and max UUIDs) into every engine and checks, for every
ordered engine pair under the `cross-engine` profile and every engine against
itself under `strict`, that

1. each side's SQL fingerprint equals the Rust reference over the rows it
   streams,
2. both sides agree for the whole table and for every segment between
   source-proposed boundaries, and the segments partition the table,
3. a single one-microsecond change is detected.

It already caught one real bug while being written: `CASE WHEN b THEN '1'
ELSE '0' END` maps NULL to `0`, which would have made `NULL` and `false` equal.

## Bisection

1. Count both sides of the table (concurrently).
2. If the larger side has at most `--segment-rows` rows (default 10 000),
   stream the range through the merge-join, which keeps the order
   verification and builds plan rows.
3. Otherwise take every *k*-th key from the larger side
   (`row_number() OVER (ORDER BY key)`, an index-only scan), *k* chosen for
   about 32 segments, and fingerprint **all** segments in one pass per side
   (`GROUP BY` over a `CASE` bucket), both databases at the same time.
4. Equal segments count as equal rows without transferring them; differing
   segments go back to step 2 with the counts their fingerprints carry.

Range bounds are kept in source terms and coerced to the target's key types
per query. Key ranges use the merge's binary order (`COLLATE "C"`, `BINARY`);
tables whose key columns cannot be range-restricted, or whose columns cannot
be fingerprinted, stream.

Each value expression is computed once in a derived table that the planner
may not flatten (`OFFSET 0` on PostgreSQL, a `LIMIT` on MySQL/MariaDB);
without it PostgreSQL inlined every expression three times and the pass took
almost three times as long.

### Measured

PostgreSQL 17, one 2-core machine, `orders` with 2 000 000 rows (bigint key,
text, numeric, timestamptz, boolean), target differing in 3 updates,
2 deletes and 1 insert:

| | stream | auto / bisect |
|---|---|---|
| bytes sent by PostgreSQL | 278 MiB | 1 MiB |
| rows transferred | 3 999 999 | 20 127 |
| report and plan | | identical |

On this machine both databases share two cores and the network is free, so
streaming finishes first (7 s vs 10.6 s). Bisection pays off when the
network, not the database, is the bottleneck.

### Parallel segments

Each level of the bisection cuts its segments into jobs of adjacent
segments and runs them on `--jobs` connection pairs at once. On PostgreSQL
the extra connections import the main connection's snapshot with
`SET TRANSACTION SNAPSHOT`, so all of them read the same data; a test
commits a row after the snapshot and checks that no worker sees it.
MySQL/MariaDB (no snapshot export) and SQLite run one job.

The machine these numbers come from has two cores shared by both servers
and trueup, so `--jobs 4` measured the same as `--jobs 1` there; the
benefit needs database servers with idle cores. No speed-up is claimed
until it is measured on such a server.

### Tests

`crates/trueup-engine/tests/bisect.rs` compares `stream` and `bisect` on a
40 000-row table with a composite text/integer key across SQLite, PostgreSQL,
MySQL and MariaDB pairs: identical counts, column changes and plans, under
10 % of the rows transferred, a clean re-diff after applying the plan, and a
reasoned fallback for unfingerprintable tables.
