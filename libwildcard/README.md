<!-- SPDX-License-Identifier: Apache-2.0 -->
# libwildcard

One matcher, two independently selectable hot backends, and optional lake indexes for security strings. This Apache-2.0
Rust package is the canonical implementation used by pg_wildcard. It builds on
its own, without PostgreSQL, a network client or sibling source checkouts.

| Feature | Modules | Purpose |
|---|---|---|
| `--no-default-features` | `core` | Byte-oriented views, wildcard/LIKE/RE2 matching, gram plans and indicators |
| `quickwit` (default) | `core`, `quickwit`, `hot` | Raw wildcard and byte-gram Quickwit candidates with exact verification |
| `antalya` (alias `hot`) | `core`, `antalya`, `hot` | ClickHouse/Antalya predicates, view/index DDL, sweeps and watchlists |
| `puffin` | `core`, `puffin` | Puffin codecs and file, row-group, identity and segment indexes |
| `lake` | `core`, `puffin`, `lake` | Backend-independent Parquet indexing and verified selective hydration |
| `cold` | `core`, `puffin`, `lake`, `antalya` | Parquet indexing/refresh and the `wc-lake` CLI |

Cargo features are additive. Use `default-features = false` when selecting an
Antalya-only or lake-only profile.

```rust
use libwildcard::core::{Matcher, View};

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let matcher = Matcher::wildcard("*/wp-admin/*.php", View::Decoded)?;
assert!(matcher.is_match(b"GET /%77p-ADMIN/a.PHP"));
# Ok(())
# }
```

For parallel callers, retain one scratch cache per worker:

```rust
use libwildcard::core::{Matcher, View};
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let matcher = Matcher::regex("evil", View::Raw, false)?;
let mut cache = matcher.create_cache();
assert!(matcher.is_match_with(&mut cache, b"evil.example"));
# Ok(())
# }
```

Caller-owned scratch avoids the shared matcher mutex. Its retained memory is
bounded per cache, independently of `Matcher::cache_charge()`; bound worker and
cache counts as well. A cache can be reused with another matcher safely.

## Contracts

Matching follows ClickHouse semantics. Views are explicit derived values; raw
values remain evidence. Gram plans and indexes may over-select, but must never
exclude a true match. Always retain the exact predicate after candidate pruning.

Cold consumers must preserve snapshot, field, file and coverage bindings.
Unknown files and unindexed values remain candidates. Prefer
`antalya::lake_query_with_coverage` when a table can contain files absent from
an index; `wc-lake sql` uses that guard. `antalya::lake_query` with an explicit
file list requires the caller to verify complete current coverage.

In the source checkout, `GroupIndex::plan_windowed` can also prune row groups
using a half-open event-time interval. Keep the original time and exact match
predicates when applying its guard. The writer controls compaction and file
sizes. See the project's [lake indexing and archive layout guide](https://github.com/f1b0-gh/pg_wildcard/blob/main/docs/lake.md).

Wildcard indexes occupy their own Puffin files, separate from deletion vectors
or other statistics. The execution engine applies Iceberg deletes. Indexing and
query planning do not execute SQL, manage a server or establish permissions.

## Hot backend measurements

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

[Full measurements and benchmark conditions](https://github.com/f1b0-gh/pg_wildcard/blob/main/docs/performance.md)


Use `hot::native::RoutedSearch::plan` for a pinned gram index and admitted
originals. Its optional deployment cutoff can select an original scan for broad
queries. `quickwit::SplitCatalog` admits authenticated split summaries once per
generation. A native search fetches signed occurrence IDs in growing pages,
merges uncovered rows and overflow in ID order, and checks original bytes with
one reusable matcher cache. Treat streamed batches as provisional until the
completion receipt. The optional gRPC client lives in its own package. Select
`quickwit,lake` to add Parquet without linking the Antalya planner, or
`antalya,lake` for the converse. [Consumer integration](INTEGRATION.md)

## Build

Rust 1.99.1 is pinned for this package. Its lockfile resolves Arrow/Parquet to
59.3.3. Run these commands from this directory:

```sh
cargo test --locked
cargo test --locked --workspace --all-features
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-features --all-targets -- -D warnings
cargo package --registry crates-io --locked --workspace --all-features
cargo build --locked --no-default-features --features cold --bin wc-lake
```

Build the 0.2.4 facade and its backend crates from this workspace. See [consumer integration](INTEGRATION.md) and [tests](tests/README.md).

## Optional hot-storage helpers

`antalya::candidate_predicate` derives a bounded necessary LIKE condition from
an existing gram plan. Apply it to the selected view and keep the exact predicate.
Unsupported conditions widen conservatively. Extra predicates can duplicate
engine work, so measure their effect before enabling them.

`antalya::MergeTreeSearchLayout::Selective.settings_sql()` provides settings for
new MergeTree tables: 512-row granules, adaptive marks and 16–64 KiB compression
blocks. It generates SQL; it does not alter an existing table or perform a
migration. Compare ingestion, storage, broad scans and selective queries before
choosing the profile; no universal speedup is promised.

```sh
cargo run --locked --no-default-features --features hot --example print_ddl -- --selective-layout
```

See [LICENSE](LICENSE) and [NOTICE](NOTICE) for redistribution terms.
