<!-- SPDX-License-Identifier: Apache-2.0 -->
# pg_wildcard

Search security telemetry with byte-oriented wildcard and regex matching. Release
0.2.3 includes a standalone Rust matcher and a PostgreSQL extension with an Antalya
FDW. [Published packages, source tag and checksums](docs/releases.md)

## Quick start

Add the matcher to a Rust project.

```toml
[dependencies]
libwildcard = "=0.2.3"
```

```rust
use libwildcard::core::{Matcher, View};

let matcher = Matcher::wildcard("*/admin", View::Raw)?;
assert!(matcher.is_match(b"/account/admin"));
```

The 0.2.3 library enables only the matcher by default. Select `hot` for Antalya
SQL, `puffin` for indexes or `cold` for Parquet and the `wc-lake` CLI. The extension
defaults to PostgreSQL 18. Build with the matching PostgreSQL headers and cargo-pgrx.
[Extension installation](https://github.com/f1b0-gh/pg_wildcard/blob/v0.2.3/pg_wildcard/README.md) ·
[0.2.3 SQL API](https://github.com/f1b0-gh/pg_wildcard/blob/v0.2.3/docs/sql-api.md) ·
[0.2.3 library integration](https://github.com/f1b0-gh/pg_wildcard/blob/v0.2.3/libwildcard/INTEGRATION.md)

## Measured performance

The development checkout adds Quickwit and changes the default PostgreSQL target to 19. These trials measure the source configurations listed in the benchmark protocol.

Median milliseconds to the **first eight verified matches / all matches**. The first
three rows use the same 98,304 NASA logs and compact indexes. The last two are
separate trials. A dash means the engine was outside that comparison.

<!-- backend-comparison:start -->
| Workload | Quickwit | Antalya | Elasticsearch | Lucene |
| --- | ---: | ---: | ---: | ---: |
| Hostname prefix `net-*` (197) | 30.8 / 30.8 | 63.3 / 63.4 | 102.2 / 102.3 | **8.5 / 8.5** |
| Selective substring `*landing*` (160) | **43.7 / 43.7** | 185.1 / 185.2 | 129.9 / 130.0 | 243.7 / 243.7 |
| Dense substring `*images*` (42,171) | **52.7** / 893.5 | 73.3 / **325.8** | 132.3 / 4,127.0 | 166.9 / 1,733.2 |
| Ten splits, `*landing*` | 13 / 13 | 50 / 96 | — | — |
| PG19, ID range, `*HTTP*` (319) | **9.6** / 33.8 | 28.1 / **29.7** | — | — |
<!-- backend-comparison:end -->

[Full measurements and index sizes](docs/performance.md) ·
[PostgreSQL cursor and storage costs](docs/performance.md#postgresql-19) ·
[Benchmark protocol](tests/benchmarks/README.md#matched-hot-log-protocol)

## Documentation for the 0.2.4 source checkout

[Build and backend selection](docs/build.md) · [SQL API](docs/sql-api.md) · [FDW](docs/fdw.md) ·
[Iceberg](docs/lake.md) · [Operations](docs/operations.md) · [Testing](docs/testing.md)

Apache-2.0 · [License](LICENSE) · [Notices](NOTICE).

[Rust crate reference](docs/rust-crates.md)
