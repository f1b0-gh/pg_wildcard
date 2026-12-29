<!-- SPDX-License-Identifier: Apache-2.0 -->
# pg_wildcard

**GitHub checkout 0.2.4** defaults to PostgreSQL 19 with native Quickwit and REST.
Use the [source installation guide](SOURCE.md) for that build or to keep Antalya enabled.

## Published 0.2.3 extension

PostgreSQL extension for wildcard security-string searches, indicator handling,
ClickHouse/Antalya SQL generation, Arrow FDW scans and conservative lake pruning.
The canonical matcher and query generator are provided by `libwildcard 0.2.3`;
release 0.2.3 uses the qualified `antalya-rs 0.1.1` transport.

## Performance qualification

The repository's [single performance table](https://github.com/f1b0-gh/pg_wildcard/blob/v0.2.3/README.md#measured-performance)
compares nine native Antalya, antalya-rs, PostgreSQL and Elasticsearch routes.
Opt-in batching and staging run outside the FDW; the FDW does not parallelize
queries automatically. See the [benchmark protocol](https://github.com/f1b0-gh/pg_wildcard/blob/v0.2.3/tests/benchmarks/README.md#current-requalification)
for exact-result checks and shared-host measurement limits.

## Build and install the 0.2.3 archive

This crate supplies extension source. It requires Rust 1.99.1, cargo-pgrx 0.19.4,
PostgreSQL server headers, a C compiler, Clang/libclang and ICU headers. PostgreSQL 18.6 and 19.0 are
qualified targets; `pg18` remains the default feature. From an extracted `pg_wildcard` crate directory:

```sh
export PGRX_PG_CONFIG_PATH=/path/to/postgresql-18.6/bin/pg_config
cargo pgrx init --pg18 "$PGRX_PG_CONFIG_PATH"
cargo pgrx install --no-default-features --features pg18 \
  --pg-config "$PGRX_PG_CONFIG_PATH" --cargo=--locked
```

For PostgreSQL 19.0, select its `pg_config` and replace `pg18` with `pg19` in
both commands, retaining `--no-default-features`.

The installation user must be allowed to write PostgreSQL's extension directories.
Then enable the extension in the intended database:

```sql
CREATE EXTENSION pg_wildcard;
SELECT wc_match('https://example.org/admin', '*/admin', 'raw');
```

To upgrade an existing 0.2.0, 0.2.1 or 0.2.2 installation, install the 0.2.3 shared library and
SQL files, reconnect so the backend loads the new library, then run:

```sql
ALTER EXTENSION pg_wildcard UPDATE TO '0.2.3';
```

SQL signatures are unchanged. The update records the new extension version.

The package also declares PostgreSQL 14–17 features; each server major requires its
own build and qualification. The FDW requires an Antalya endpoint and a bearer
user mapping. Compression is not exposed as a production FDW option.

See the repository's [build guide](https://github.com/f1b0-gh/pg_wildcard/blob/v0.2.3/docs/build.md),
[SQL API](https://github.com/f1b0-gh/pg_wildcard/blob/v0.2.3/docs/sql-api.md) and
[FDW guide](https://github.com/f1b0-gh/pg_wildcard/blob/v0.2.3/docs/fdw.md).
License and third-party notices are included in this package.

[0.2.3 archive checksum](https://crates.io/api/v1/crates/pg_wildcard/0.2.3) · [0.2.4 source-checkout guide](SOURCE.md)
