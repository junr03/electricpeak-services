# Transaction Import

A small Rust CLI for importing the 13-column financial transaction CSV export
shown in [examples/transactions.csv](examples/transactions.csv) into PostgreSQL.
The CSV parser and PostgreSQL driver are existing Rust libraries; the custom code
maps this export's fields and makes each file import atomic and repeatable.

```sh
PGHOST=localhost PGDATABASE=transactions PGUSER=transactions \
  PGPASSWORD_FILE=/path/to/password cargo run --locked -- export.csv
```

`transaction-import <file.csv>` also accepts `-` for standard input,
`--database-url`/`DATABASE_URL` for a PostgreSQL URL or connection string, and
`--password-file`/`PGPASSWORD_FILE` for a secret file. Without a URL, it uses
`PGHOST`, `PGPORT`, `PGUSER`, `PGDATABASE`, and `PGPASSWORD`. Defaults are
`localhost:5432` and user/database `transactions`. A password file overrides
other password settings; a trailing newline is removed. Connections have a
10-second timeout. This CLI uses plaintext PostgreSQL connections intended for
the isolated local container network (or an SSH tunnel); TLS is not implemented.

## Container use

From this directory, create a local password file, build, and start PostgreSQL:

```sh
install -d -m 700 secrets
(umask 077; openssl rand -hex 32 > secrets/database-password)
export IMPORT_UID="$(id -u)" IMPORT_GID="$(id -g)"
docker compose build importer
docker compose up -d --wait db
docker compose run --rm -T importer - < export.csv
```

Set `POSTGRES_PASSWORD_FILE` to use an existing host secret file instead.
PostgreSQL has no published ports and persists data in the `postgres-data`
volume. The importer exits after each file. `docker compose down` retains the
database; `docker compose down -v` deletes it. Password-file settings initialize
a new database only; changing the file does not rotate an existing role's
password. Coordinate rotation with `ALTER ROLE` in PostgreSQL.

Query imported rows or take a backup:

```sh
docker compose exec db psql -U transactions -d transactions \
  -c 'SELECT date, name, amount, excluded FROM transaction_import.transactions ORDER BY id;'
docker compose exec -T db pg_dump -U transactions -d transactions > transactions.sql
```

Protect backup files like the original financial CSV. Restore with `psql` into
an empty database before depending on a backup.

## Import behavior

- All 13 column names are required, in any order; extra or duplicate headers
  and rows with incorrect field counts fail the import.
- Dates become `DATE`, amounts become exact `NUMERIC` values, and `excluded`
  becomes `BOOLEAN`. Amounts must fit Rust Decimal's 96-bit coefficient and
  at most 28 fractional digits; values requiring rounding are rejected.
- Empty optional cells become SQL `NULL`. Account masks stay text, preserving
  leading zeroes. `tags` and `recurring` remain text because this export does
  not define their internal structure. Excluded and pending rows are retained.
- Schema initialization and all inserts commit together. Any error rolls back
  the file. SQL uses bound parameters. The database role needs permission to
  create the `transaction_import` schema and its tables on first use.
- SHA-256 of the original file bytes prevents importing the exact same file
  twice, even after renaming it.
- Overlapping exports of the same status are matched by **date, exact signed
  amount, merchant name, account name, and account mask**. Text fields match
  exactly; decimal scale does not matter (`12.34` matches `12.3400`). Matching
  CSV rows are skipped, preserving existing database edits.
- A posted row replaces a stored pending row when **date, signed amount,
  account, and mask** identify one unambiguous pair. The merchant description
  may change on settlement. The posted row keeps its banking details and import
  provenance; the pending row supplies its category, parent, subcategory,
  excluded and extraordinary flags, and any nonempty tags, notes or recurring
  annotation. A changed category clears an incompatible posted subcategory.
  Both original rows are archived in `transaction_import.pending_reconciliations`
  before the pending row is deleted. An already stored exact posted duplicate
  is retained rather than inserted again.
- Posted rows are processed before pending rows regardless of CSV order.
  An old pending snapshot cannot reintroduce a uniquely matched posted charge.
  Multiple possible matches, unknown statuses, changed dates and changed amounts
  are retained for review; there is no fuzzy or tip-adjusted matching.
- Matches are one for one: if the database has one matching transaction and
  the export contains two, one is skipped and one is inserted. Repeated purchases
  of the same status within an initial export are preserved. Concurrent imports
  are serialized. The CLI reports inserted, skipped and reconciled counts;
  reconciliation is counted separately and can accompany an insert or a skip.
- There is no stable transaction ID. Separate purchases with identical matching
  fields can only be distinguished by their occurrence count in an export;
  use exports that include all occurrences for overlapping dates. Exact-file
  reimports remain a no-op, including files imported before this change.
- `transaction_import.imports` records the source basename (`-` for stdin),
  source row count (including skipped rows), hash, and import time. An export
  containing only existing transactions is still recorded. Rows reference that import and their
  one-based data-record number. Files are read into memory before insertion;
  this tool targets small personal exports.

## Development and releases

```sh
cargo fmt --all -- --check
cargo test --locked
cargo clippy --all-targets --locked -- --deny warnings
# Point this at a disposable test database:
TEST_DATABASE_URL='host=localhost user=transactions dbname=transactions' \
  cargo test --locked -- --include-ignored
```

The PostgreSQL integration tests check exact values, duplicate files, overlapping
exports, repeated purchases, preservation of local edits, concurrent imports,
pending settlement, annotation archives, ambiguous matches, stale snapshots,
invalid CSV, and rollback after an insert fails. They write fixture rows into
the test database. The repository's `scripts/smoke-transaction-import.sh` tests
the actual container against an isolated PostgreSQL container without exposing
ports. CI builds and tests on PRs, then publishes an image on trusted pushes
and verifies an anonymous pull by digest.

Electricpeak deployment configuration lives in `electricpeak-sensitive`.
After publishing, promote the image's immutable digest there and enable the
optional deployment module with its 1Password password reference. No financial
exports or credentials belong in this application repository.
