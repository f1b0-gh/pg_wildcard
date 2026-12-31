<!-- SPDX-License-Identifier: Apache-2.0 -->
# pg_wildcard

Search log messages and indicators in PostgreSQL with the `libwildcard` matcher.
The default build targets PostgreSQL 19 and supports Quickwit 0.9.1 over native
gRPC and REST. Quickwit supplies candidates. PostgreSQL stores and rechecks
every original message. Enable `antalya` for ClickHouse SQL and the Arrow FDW.

## Performance qualification

The PostgreSQL 19 trials compare native and REST Quickwit with Antalya on ordered
SQL cursors. The separate million-document sweep compares nine delivery routes.
[PostgreSQL timings and storage costs](https://github.com/f1b0-gh/pg_wildcard/blob/edebb80e9e9a4327966e0c09a73cec03a36819a7/docs/performance.md#postgresql-19) ·
[Nine-route sweep measurements](https://github.com/f1b0-gh/pg_wildcard/blob/edebb80e9e9a4327966e0c09a73cec03a36819a7/tests/benchmarks/README.md#november-2026-sweep-measurements)

## Build and install

This crate supplies extension source. It requires Rust 1.99.1, cargo-pgrx 0.19.4,
PostgreSQL server headers, a C compiler, Clang/libclang and ICU headers.
Extract the [0.2.4 archive](https://crates.io/api/v1/crates/pg_wildcard/0.2.4/download)
and run these commands from its directory for a fresh PostgreSQL 19 installation.
For upgrades, also enable `antalya` as described below.

```sh
export PGRX_PG_CONFIG_PATH=/path/to/postgresql-19.0/bin/pg_config
cargo pgrx init --pg19 "$PGRX_PG_CONFIG_PATH"
cargo pgrx install \
  --pg-config "$PGRX_PG_CONFIG_PATH" --cargo=--locked
```

For PostgreSQL 18.6, select its `pg_config`, initialize pgrx with `--pg18` and
add `--no-default-features --features pg18,quickwit-native` to the install command.

The installation user must be allowed to write PostgreSQL's extension directories.
Then enable the extension in the intended database:

```sql
CREATE EXTENSION pg_wildcard;
SELECT wc_match('https://example.org/admin', '*/admin', 'raw');
```

## Upgrading from 0.2.0 through 0.2.3

Keep the Antalya functions and FDW when installing the new library and SQL files.
Add `--features antalya` to the PostgreSQL 19 install command. On PostgreSQL 18,
use `--no-default-features --features pg18,quickwit-native,antalya`. Reconnect
and run the update.

```sql
ALTER EXTENSION pg_wildcard UPDATE TO '0.2.4';
SELECT wc_backend_enabled('antalya'), wc_backend_enabled('quickwit');
```

If you use domain searches, follow the [domain migration guide](https://github.com/f1b0-gh/pg_wildcard/blob/edebb80e9e9a4327966e0c09a73cec03a36819a7/docs/semantics.md#upgrading-domain-searches-in-the-024-checkout)
to refresh derived columns, indexes and indicator specifications.

The package also declares PostgreSQL 14–17 features; each server major requires its
own build and qualification. The Antalya FDW requires an Antalya endpoint and a bearer
user mapping. Compression is not exposed as a production FDW option.

See the repository's [build guide](https://github.com/f1b0-gh/pg_wildcard/blob/edebb80e9e9a4327966e0c09a73cec03a36819a7/docs/build.md),
[SQL API](https://github.com/f1b0-gh/pg_wildcard/blob/edebb80e9e9a4327966e0c09a73cec03a36819a7/docs/sql-api.md) and
[FDW guide](https://github.com/f1b0-gh/pg_wildcard/blob/edebb80e9e9a4327966e0c09a73cec03a36819a7/docs/fdw.md).
License and third-party notices are included in this package.

## Quickwit foreign scans

Use `--no-default-features --features pg19,quickwit` for REST alone. With the
same flag, select `pg19,antalya` for the Antalya functions and Arrow FDW, or
`pg19` for local matching and lake candidate functions.

The publisher loads original occurrence IDs and messages into a PostgreSQL hot projection for one snapshot. The Quickwit index stores `occurrence_id` as a stored `i64` fast field and `message` as stored, indexed `text` with the `raw` tokenizer. The native profile also requires stored candidate keys, an overflow flag and a sealed split inventory. Use a distinct generation when publishing another snapshot. The generation key binds one audited source projection to an index UID, mapping UID and complete published split inventory.

```sql
CREATE SERVER hot_qw FOREIGN DATA WRAPPER quickwit_fdw
  OPTIONS (url 'https://quickwit.example.org', grpc_url 'https://quickwit.example.org:7281');
CREATE USER MAPPING FOR CURRENT_USER SERVER hot_qw;
CREATE FOREIGN TABLE hot_logs (occurrence_id bigint, message text)
  SERVER hot_qw OPTIONS (index_id 'logs-20261205', generation 'snapshot-123', transport 'leaf');
-- The publisher loads the full authoritative projection, including any gaps.
INSERT INTO wildcard_qw.original (generation, occurrence_id, message)
VALUES ('snapshot-123', 1, 'net-example');
SELECT wc_quickwit_seal('hot_logs'::regclass);
SELECT occurrence_id FROM hot_logs WHERE wc_match(message, 'net-*', 'raw')
ORDER BY occurrence_id LIMIT 8;
```

The publisher owns the projection tables and the seal function. Sealing requires unrestricted row visibility on both coverage tables. The audit locks the projection during publication, checks each remote document against the original, and atomically publishes the covered rows and generation binding. Updated and newly inserted originals enter the uncovered scan. PostgreSQL dumps include original rows. After a restore, searches run locally until the publisher reseals the generation. The hot projection accepts up to 65,536 bytes per original message. Empty and over-255-byte values always receive local verification. Readers need SELECT on both projection tables as well as the foreign table and an appropriate user mapping. Grant each reader only the intended data, using PostgreSQL row-level security where needed. Source reads run as the invoking user. If row-level security is active on the projection, the FDW scans it locally and emits no remote query statistics. Writers should have only column-level privileges on generation, occurrence_id and message. Only the publisher should control the coverage flag, manifest and foreign-server options. Optional bearer credentials belong to the user mapping on a TLS-enabled service.

Raw constant wildcards may narrow the remote candidate stream. Unsupported quals, generic parameters and unsealed generations scan the local projection, and every original predicate remains a PostgreSQL qual. Cursors and rescans use bounded ascending ID pages. A split change or incomplete reply raises a PostgreSQL error. A scan stopped by SQL LIMIT confirms remote exhaustion at executor shutdown. Publish the new sealed generation or rerun the audit after rotation. [Quickwit search API](https://quickwit.io/docs/reference/es_compatible_api) · [Raw tokenizer and field mapping](https://quickwit.io/docs/configuration/index-config)

[Architecture](ARCHITECTURE.md)
