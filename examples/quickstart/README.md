# Quickstart

Needs the `sqlite3` command-line shell.

```sh
sqlite3 prod.db    < schema.sql && sqlite3 prod.db    < prod.sql
sqlite3 staging.db < schema.sql && sqlite3 staging.db < staging.sql

trueup diff sqlite://prod.db sqlite://staging.db --plan sync.json
trueup plan show --sql sync.json     # review the exact SQL
trueup apply sync.json sqlite://staging.db
trueup diff sqlite://prod.db sqlite://staging.db   # exit code 0: identical
```
