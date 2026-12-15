# Rust crates in pg_wildcard

## libwildcard

Searches for byte patterns using selectable Antalya or Quickwit backends and Iceberg indexes. Select the backend matching the storage location.

Library target `libwildcard`. Executable `wc-lake` (features `cold`). [Manifest](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/libwildcard/Cargo.toml) · [Library source](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/libwildcard/src/lib.rs) · [Command source](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/libwildcard/src/bin/wc-lake/main.rs) · [User guide](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/libwildcard/README.md)

## libwildcard-antalya

Generates Antalya and ClickHouse SQL for libwildcard searches. Use the adapter when the target tables are in a supported SQL backend.

Library target `libwildcard_antalya`. [Manifest](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/libwildcard/crates/libwildcard-antalya/Cargo.toml) · [Library source](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/libwildcard/crates/libwildcard-antalya/src/lib.rs) · [User guide](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/libwildcard/crates/libwildcard-antalya/README.md)

## libwildcard-core

Matches wildcard patterns against bytes and plans conservative gram filters. Verify candidates with the exact matcher before reporting a hit.

Library target `libwildcard_core`. [Manifest](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/libwildcard/crates/libwildcard-core/Cargo.toml) · [Library source](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/libwildcard/crates/libwildcard-core/src/lib.rs) · [User guide](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/libwildcard/crates/libwildcard-core/README.md)

## libwildcard-quickwit

Plans Quickwit candidates for exact wildcard search over hot data. Verify returned candidates using the original byte pattern.

Library target `libwildcard_quickwit`. [Manifest](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/libwildcard/crates/libwildcard-quickwit/Cargo.toml) · [Library source](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/libwildcard/crates/libwildcard-quickwit/src/lib.rs) · [User guide](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/libwildcard/crates/libwildcard-quickwit/README.md)

## pg_wildcard

Exposes wildcard search, indicators, SQL generation and data-lake pruning inside PostgreSQL. Install the extension built for the target PostgreSQL version.

Library target `pg_wildcard`. [Manifest](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/pg_wildcard/Cargo.toml) · [Library source](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/pg_wildcard/src/lib.rs) · [User guide](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/pg_wildcard/README.md)

## wildcard-ch

Generates ClickHouse SQL for wildcard predicates, views, indicator sweeps and watchlists. The caller supplies the target schema and runs the SQL.

Library target `wildcard_ch`. [Manifest](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/crates/wildcard-ch/Cargo.toml) · [Library source](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/crates/wildcard-ch/src/lib.rs)

## wildcard-core

Defines wildcard pattern planning, indicators and portable verification for the PostgreSQL extension and its backends.

Library target `wildcard_core`. [Manifest](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/crates/wildcard-core/Cargo.toml) · [Library source](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/crates/wildcard-core/src/lib.rs)

## wildcard-lake

Builds Puffin n-gram indexes for Iceberg or Parquet and uses them to prune lake searches. Use the wc-lake workflow for the corresponding snapshot.

Library target `wildcard_lake`. [Manifest](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/crates/wildcard-lake/Cargo.toml) · [Library source](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/crates/wildcard-lake/src/lib.rs)

## wildcard-puffin

Reads and writes Iceberg Puffin files carrying wildcard n-gram indexes. Use the supported blob format when exchanging indexes.

Library target `wildcard_puffin`. [Manifest](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/crates/wildcard-puffin/Cargo.toml) · [Library source](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/crates/wildcard-puffin/src/lib.rs)

## wildcard-quickwit-client

Connects the wildcard hot-search adapter to Quickwit 0.9.1. Bind the native client to the intended index before querying.

Library target `wildcard_quickwit_client`. [Manifest](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/crates/wildcard-quickwit-client/Cargo.toml) · [Library source](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/crates/wildcard-quickwit-client/src/lib.rs) · [User guide](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/crates/wildcard-quickwit-client/README.md)

## wildcard-transport-format

Benchmarks transport and bounded result decoding with a shared HTTP pool. Use its worker binaries for comparable client-format measurements.

Library target `wildcard_transport_format`. Executable `wildcard-transport-format`. [Manifest](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/tests/transport/Cargo.toml) · [Library source](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/tests/transport/src/lib.rs) · [Command source](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/tests/transport/src/main.rs) · [User guide](https://github.com/f1b0-gh/pg_wildcard/blob/3a321d7ad69026eda470fe9c4b99fd7e52493309/tests/transport/README.md)
