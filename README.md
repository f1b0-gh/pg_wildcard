<!-- SPDX-License-Identifier: Apache-2.0 -->
# pg_wildcard

A search for `/wp-admin/` can miss a request logged as `GET /%77p-ADMIN/a.PHP`.
pg_wildcard decodes the search view and folds ASCII case while preserving the
original log line. The same matcher verifies candidate rows in Rust and PostgreSQL.

| Version | Rust default | PostgreSQL default |
|---|---|---|
| [GitHub checkout 0.2.4](docs/build.md) | Matcher and Quickwit | PostgreSQL 19 with native Quickwit and REST |
| [Published 0.2.3 packages](docs/releases.md) | Matcher only | PostgreSQL 18 with Antalya |

## Choosing a search path

- For plain `LIKE` on local PostgreSQL text, start with [pg_trgm](docs/performance.md#local-postgresql-trigrams).
  Constant raw `wc_match` and `wc_like` calls can use the same indexes.
- Choose pg_wildcard for decoded searches, indicator sweeps or exact rechecks
  across [indexed archives](docs/lake.md). The [Quickwit wrapper](docs/fdw.md#postgresql-quickwit-candidate-scans)
  requires every original message in PostgreSQL, including indexed messages.
- For general ClickHouse analytics, consider pg_clickhouse. For exact search
  predicates and file pruning on ClickHouse, enable [Antalya](docs/fdw.md).
  Keep that feature enabled when upgrading an existing Antalya installation.

## Quick start with the published 0.2.3 library

Add the matcher to a Rust project.

```toml
[dependencies]
libwildcard = "=0.2.3"
```

```rust
use libwildcard::core::{Matcher, View};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let request = b"GET /%77p-ADMIN/a.PHP";
    let pattern = "*/wp-admin/*.php";
    assert!(!Matcher::wildcard(pattern, View::Raw)?.is_match(request));
    assert!(Matcher::wildcard(pattern, View::Decoded)?.is_match(request));
    Ok(())
}
```

The 0.2.3 library enables only the matcher by default. Select `hot` for Antalya
SQL, `puffin` for indexes or `cold` for Parquet and the `wc-lake` CLI. The extension
defaults to PostgreSQL 18. Build with the matching PostgreSQL headers and cargo-pgrx.
[Extension installation](https://github.com/f1b0-gh/pg_wildcard/blob/v0.2.3/pg_wildcard/README.md) ·
[0.2.3 SQL API](https://github.com/f1b0-gh/pg_wildcard/blob/v0.2.3/docs/sql-api.md) ·
[0.2.3 library integration](https://github.com/f1b0-gh/pg_wildcard/blob/v0.2.3/libwildcard/INTEGRATION.md)

## Measured performance

Median milliseconds to the **first eight verified matches / all matches**.
The first three rows measure search engines with one warm client and 98,304
NASA logs. Only the last row measures a PostgreSQL cursor. These are separate
trials with different data and indexes. A dash marks an engine outside a trial.

For `*images*`, Quickwit delivered eight hits in 52.7 ms and finished in
893.5 ms. **First delivery does not measure SQL `LIMIT 8` completion.** A
foreign scan can still drain remote pages when the cursor closes.

<!-- backend-comparison:start -->
| Workload | Quickwit | Antalya | Elasticsearch | Lucene |
| --- | ---: | ---: | ---: | ---: |
| Hostname prefix `net-*` (197) | 30.8 / 30.8 | 63.3 / 63.4 | 102.2 / 102.3 | **8.5 / 8.5** |
| Selective substring `*landing*` (160) | **43.7 / 43.7** | 185.1 / 185.2 | 129.9 / 130.0 | 243.7 / 243.7 |
| Dense substring `*images*` (42,171) | **52.7** / 893.5 | 73.3 / **325.8** | 132.3 / 4,127.0 | 166.9 / 1,733.2 |
| Ten splits, `*landing*` | 13 / 13 | 50 / 96 | — | — |
| PG19, ID range, `*HTTP*` (319) | **9.6** / 33.8 | 28.1 / **29.7** | — | — |
<!-- backend-comparison:end -->

On [10 million synthetic messages](docs/performance.md#local-postgresql-trigrams)
with the table and index in memory, local PostgreSQL found all 16,000
`%landing%` rows in 60.9 ms using pg_trgm. A sequential scan was faster for
`%images%`, which matched 43% of rows. These executor timings exclude client
delivery and use a separate dataset from the engine trials.

[Full measurements and index sizes](docs/performance.md) ·
[PostgreSQL cursor and storage costs](docs/performance.md#postgresql-19) ·
[Benchmark protocol](tests/benchmarks/README.md#matched-hot-log-protocol)

## Documentation for the 0.2.4 source checkout

[Architecture](ARCHITECTURE.md) · [Build and backend selection](docs/build.md) · [SQL API](docs/sql-api.md) · [FDW](docs/fdw.md) ·
[Iceberg](docs/lake.md) · [Operations](docs/operations.md) · [Testing](docs/testing.md)

Copyright 2026 The pg_wildcard Authors · [Apache-2.0](LICENSE) · [Licensing and distribution](docs/build.md#licensing-and-distribution).

[Rust crate reference](docs/rust-crates.md)
