# Design: in-database fingerprints and bisection

Status: fingerprints and the conformance suite are implemented (v0.3.0-dev);
the `bisect` strategy builds on them.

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

## Bisection (next)

1. `count` and boundaries: every *k*-th key from the source
   (`row_number() OVER (ORDER BY key)`, an index-only scan), *k* chosen so a
   level has ~32 segments.
2. Fingerprint each segment on both sides; equal segments are counted as
   equal rows without transferring them.
3. A differing segment either streams (≤ `--segment-rows`, default 10 000
   rows on the larger side) through the existing merge-join, which keeps the
   order verification and builds plan rows, or is split again.
4. Key ranges use the same binary ordering as the merge (`COLLATE "C"`,
   `BINARY`); keys of other types disable bisection for that table.
5. The report records, per table, the strategy used and rows transferred
   versus rows compared.
