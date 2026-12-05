<!-- SPDX-License-Identifier: Apache-2.0 -->
# pg_wildcard

PostgreSQL extension for wildcard security-string searches, indicator handling,
ClickHouse/Antalya SQL generation, Arrow FDW scans and conservative lake pruning.
The `libwildcard 0.2.4` facade supplies the matcher and optional backend code. The Antalya profile uses the qualified `antalya-rs 0.1.1` transport.

## Performance qualification

The repository's [single performance table](https://github.com/f1b0-gh/pg_wildcard/blob/main/README.md#measured-performance)
compares nine native Antalya, antalya-rs, PostgreSQL and Elasticsearch routes.
Opt-in batching and staging run outside the FDW; the FDW does not parallelize
queries automatically. See the [benchmark protocol](https://github.com/f1b0-gh/pg_wildcard/blob/main/tests/benchmarks/README.md#current-requalification)
for exact-result checks and shared-host measurement limits.

## Build and install

This crate supplies extension source. It requires Rust 1.99.1, cargo-pgrx 0.19.4,
PostgreSQL server headers, a C compiler, Clang/libclang and ICU headers.
The default Cargo feature in this source tree targets PostgreSQL 19.0.
From the `pg_wildcard` crate directory, run the following commands.

```sh
export PGRX_PG_CONFIG_PATH=/path/to/postgresql-19.0/bin/pg_config
cargo pgrx init --pg19 "$PGRX_PG_CONFIG_PATH"
cargo pgrx install \
  --pg-config "$PGRX_PG_CONFIG_PATH" --cargo=--locked
```

When building the published 0.2.3 archive for PostgreSQL 19, add
`--no-default-features --features pg19` to the install command.
For PostgreSQL 18.6, select its `pg_config`, initialize pgrx with `--pg18` and
add `--no-default-features --features pg18,antalya` to the install command.

The installation user must be allowed to write PostgreSQL's extension directories.
Then enable the extension in the intended database:

```sql
CREATE EXTENSION pg_wildcard;
SELECT wc_match('https://example.org/admin', '*/admin', 'raw');
```

To upgrade a 0.2.0–0.2.3 installation, install the 0.2.4 library and SQL files built with `antalya`, reconnect and run the update. Include both `antalya,quickwit` in the build to add Quickwit to that database. A fresh Quickwit-only installation can use a separate PostgreSQL installation or container.

```sql
ALTER EXTENSION pg_wildcard UPDATE TO '0.2.4';
SELECT wc_backend_enabled('antalya'), wc_backend_enabled('quickwit');
```

The package also declares PostgreSQL 14–17 features; each server major requires its
own build and qualification. The FDW requires an Antalya endpoint and a bearer
user mapping. Compression is not exposed as a production FDW option.

See the repository's [build guide](https://github.com/f1b0-gh/pg_wildcard/blob/main/docs/build.md),
[SQL API](https://github.com/f1b0-gh/pg_wildcard/blob/main/docs/sql-api.md) and
[FDW guide](https://github.com/f1b0-gh/pg_wildcard/blob/main/docs/fdw.md).
License and third-party notices are included in this package.

## Quickwit foreign scans

Build the PG19 extension with `--no-default-features --features pg19,quickwit` for Quickwit. Select `pg19,antalya` for the existing Antalya functions and Arrow FDW. A `pg19`-only build provides the local matcher and lake candidate functions. The Quickwit build uses the official JSON/HTTP search API with bounded, interruptible requests.

The publisher loads original occurrence IDs and messages into a PostgreSQL hot projection for one snapshot. The Quickwit index stores `occurrence_id` as a stored `i64` fast field and `message` as stored, indexed `text` with the `raw` tokenizer. Use a distinct generation when publishing another snapshot. The generation key binds one audited source projection to an index UID, mapping UID and complete published split inventory.

```sql
CREATE SERVER hot_qw FOREIGN DATA WRAPPER quickwit_fdw
  OPTIONS (url 'https://quickwit.example.org');
CREATE USER MAPPING FOR CURRENT_USER SERVER hot_qw;
CREATE FOREIGN TABLE hot_logs (occurrence_id bigint, message text)
  SERVER hot_qw OPTIONS (index_id 'logs-20261205', generation 'snapshot-123', page_size '128');
-- The publisher loads the full authoritative projection, including any gaps.
INSERT INTO wildcard_qw.original (generation, occurrence_id, message)
VALUES ('snapshot-123', 1, 'net-example');
SELECT wc_quickwit_seal('hot_logs'::regclass);
SELECT occurrence_id FROM hot_logs WHERE wc_match(message, 'net-*', 'raw')
ORDER BY occurrence_id LIMIT 8;
```

The publisher owns the projection tables and the seal function. Sealing requires unrestricted row visibility on both coverage tables. The audit locks the projection during publication, checks each remote document against the original, and atomically publishes the covered rows and generation binding. Updated and newly inserted originals enter the uncovered scan. PostgreSQL dumps include original rows; after a restore they are searched locally until the publisher reseals the generation. The hot projection accepts up to 65,536 bytes per original message. Empty and over-255-byte values always receive local verification. Readers need SELECT on both projection tables as well as the foreign table and an appropriate user mapping. Grant each reader only the intended data, using PostgreSQL row-level security where needed. Source reads run as the invoking user. If row-level security is active on the projection, the FDW scans it locally and emits no remote query statistics. Writers should have only column-level privileges on generation, occurrence_id and message. Only the publisher should control the coverage flag, manifest and foreign-server options. Optional bearer credentials belong to the user mapping on a TLS-enabled service.

Raw constant wildcards may narrow the remote candidate stream. Unsupported quals, generic parameters and unsealed generations scan the local projection, and every original predicate remains a PostgreSQL qual. Cursors and rescans use bounded ascending ID pages. A split change or incomplete reply raises a PostgreSQL error. A scan stopped by SQL LIMIT confirms remote exhaustion at executor shutdown. Publish the new sealed generation or rerun the audit after rotation. [Quickwit search API](https://quickwit.io/docs/reference/es_compatible_api) · [Raw tokenizer and field mapping](https://quickwit.io/docs/configuration/index-config)
