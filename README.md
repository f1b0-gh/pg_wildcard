<!-- SPDX-License-Identifier: Apache-2.0 -->
# pg_wildcard

Search telemetry with byte-oriented wildcard and regex matching in Rust or
PostgreSQL 19. Antalya executes ClickHouse SQL. Quickwit returns candidate IDs
for exact verification against original values. Puffin indexes can skip
Iceberg files and Parquet row groups. [Search semantics](docs/semantics.md)

## Quick start

The standalone Rust library uses the Quickwit planner by default.
Use `default-features = false` for the matcher alone, or add `features = ["antalya"]`
to that configuration for Antalya. Either backend can add `lake` for Parquet.

```toml
[dependencies]
libwildcard = { path = "libwildcard" }
```

```rust
use libwildcard::hot::{Backend, plan_raw_wildcard};

let plan = plan_raw_wildcard(Backend::QuickwitRaw, "*timeout*")?;
assert!(plan.matcher.is_match(b"upstream timeout"));
```

The pg_wildcard extension for PostgreSQL 19 defaults to native Quickwit. The
Nickel profile configures its gRPC endpoint, audited index mapping and S3 storage, including RustFS. For
Antalya, build with `--no-default-features --features pg19,antalya`. [Build and install](docs/build.md) ·
[Library integration](libwildcard/INTEGRATION.md) · [Nickel profile](config/hot-search.ncl)

Huntr defaults to Antalya for hot wildcard searches and pinned Iceberg
history. Quickwit is an opt-in hot candidate index. Antalya serves verified
originals to Lookout.
[Which engine handles each step in Huntr](https://github.com/f1b0-gh/huntr#which-engine-handles-each-step)

## Measured performance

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

## Documentation

[Library](libwildcard/README.md) · [SQL API](docs/sql-api.md) · [FDW](docs/fdw.md) ·
[Iceberg](docs/lake.md) · [Operations](docs/operations.md) · [Testing](docs/testing.md)

Apache-2.0 · [License](LICENSE) · [Notices](NOTICE).
