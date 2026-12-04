# Contributing

Thank you for helping. The most valuable contributions, in order:

1. **A reproduction of a wrong diff.** Two `CREATE TABLE` + `INSERT` scripts and
   the command. A wrong "equal" is the worst bug trueup can have.
2. **Engine and type coverage.** New adapters live in `crates/trueup-connect`;
   each must pass the end-to-end round trip (diff → apply → re-diff = 0,
   inverse restores) before it is listed as supported.
3. **Docs and examples.**

## Ground rules

* `ARCHITECTURE.md` is the contract. A change to the value model, the
  canonical encoding, plan semantics or the file formats updates it in the
  same pull request.
* The canonical encoding is frozen by golden vectors
  (`crates/trueup-core/tests/golden.rs`). Changing them means bumping
  `CODEC_VERSION`.
* `trueup-core` stays free of I/O and async so it keeps building for
  `wasm32-unknown-unknown`.
* No `unsafe`. No `unwrap()` outside tests.

## Running the tests

```sh
cargo test --workspace                      # unit, property, SQLite end-to-end
docker run -d -e POSTGRES_PASSWORD=pw -p 5432:5432 postgres:17
TRUEUP_TEST_PG=postgres://postgres:pw@localhost:5432 cargo test -p trueup-engine --test postgres_e2e
```

Run the MySQL and MariaDB suite against disposable servers. Each test creates
its own databases and removes them after a successful run. Set
`TRUEUP_TEST_PG` as above to include PostgreSQL in the cross-engine cases.

```sh
docker run --rm -d --name trueup-mysql-test -p 127.0.0.1:33061:3306 \
  -e MYSQL_ROOT_PASSWORD=pw -e MYSQL_ROOT_HOST=% mysql:8.4
docker run --rm -d --name trueup-mariadb-test -p 127.0.0.1:33062:3306 \
  -e MARIADB_ROOT_PASSWORD=pw -e MARIADB_ROOT_HOST=% mariadb:11.4
# Run once both servers accept connections.
TRUEUP_TEST_MYSQL=mysql://root:pw@127.0.0.1:33061 \
TRUEUP_TEST_MARIADB=mariadb://root:pw@127.0.0.1:33062 \
  cargo test --locked -p trueup-engine --test mysql_e2e
docker stop trueup-mysql-test trueup-mariadb-test
```

Commits follow Conventional Commits (`feat(connect): …`, `fix(core): …`).
