<!-- SPDX-License-Identifier: Apache-2.0 -->
# libwildcard

One matcher, two independently selectable hot backends, and optional lake indexes for security strings. This Apache-2.0
Rust package is the canonical implementation used by pg_wildcard. It builds on
its own, without PostgreSQL, a network client or sibling source checkouts.

| Feature | Modules | Purpose |
|---|---|---|
| Default | `core` | Byte-oriented views, wildcard/LIKE/RE2 matching, gram plans and indicators |
| `quickwit` | `core`, `quickwit`, `hot` | Raw wildcard and byte-gram Quickwit candidates with exact verification |
| `antalya` (alias `hot`) | `core`, `antalya`, `hot` | ClickHouse/Antalya predicates, view/index DDL, sweeps and watchlists |
| `puffin` | `core`, `puffin` | Puffin codecs and file, row-group, identity and segment indexes |
| `lake` | `core`, `puffin`, `lake` | Backend-independent Parquet indexing and verified selective hydration |
| `cold` | `core`, `puffin`, `lake`, `antalya` | Parquet indexing/refresh and the `wc-lake` CLI |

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

The hot-log rows report median milliseconds to the first eight verified IDs /
all matches unless the row names a different metric. The compact four-engine
cohort used twelve shuffled blocks on the same originals. A dash identifies an
unmeasured route. [Conditions and interpretation](https://github.com/f1b0-gh/pg_wildcard/blob/main/README.md#measured-performance)

<!-- backend-comparison:start -->
| Workload and metric | Quickwit | Antalya | Elasticsearch | Standalone Lucene | Ursus / local baseline |
|---|---:|---:|---:|---:|---:|
| 98,304 logs, compact indexes, `net-*` (197 matches) | 30.8 / 30.8 | 63.3 / 63.4 | 102.2 / 102.3 | **8.5 / 8.5** | — |
| Same cohort, `*landing*` (160) | **43.7 / 43.7** | 185.1 / 185.2 | 129.9 / 130.0 | 243.7 / 243.7 | — |
| Same cohort, `*hubble*` (2), completion only | 27.5 | 70.5 | 41.9 | 129.6 | — |
| Same cohort, `*images*` (42,171) | **52.7** / 893.5 | 73.3 / **325.8** | 132.3 / 4,127.0 | 166.9 / 1,733.2 | — |
| Same cohort, sealed index bytes | 8,253,327 + 474,285 catalog | 11,296,985 | 20,934,754 | 4,250,513 | — |
| 98,304 logs, ten splits, `net-*`, first / all | 17 / 17 | 49 / 75 | — | — | 72 / 204 resident, 115 / 610 Parquet |
| Same snapshot, `*landing*`, first / all | 13 / 13 | 50 / 96 | — | — | 69 / 183 resident, 103 / 667 Parquet |
| 100 small splits, all splits searched, prefix / substring completion | 216 / 294 | 105 / 175 | — | — | — |
| 100 splits, warm `net-*`, initial pruning experiment, all → eligible | 33.9 → 11.9 ms | — | — | — | — |
| Same query, first use of a searcher, index GETs | 524 → 105 | — | — | — | — |
| 100 splits, production split catalog, all → eligible, `net-*` / `*hubble*` completion | 27.0 → 24.4 / 78.8 → 4.9 ms | — | — | — | — |
| Same catalog, absent `*qzxz*` / dense `*images*` completion | 105.9 → 1.6 / 1,796.6 → 1,693.4 ms | — | — | — | — |
| 12 unseen patterns on 107,520 logs, sum of per-pattern median times | 705 ms | 711 ms | — | — | Used for broad Quickwit queries |
| Native first-page policy, 8,192 logs, `net-*` (47), remote only → overlap | 4.32 / 4.41 → 2.95 / 4.92 | — | — | — | — |
| Same policies, `*landing*` (15) | 3.93 / 3.96 → 4.87 / 4.90 | — | — | — | — |
| Same policies, explicit ID interval 1,020–1,040 (21) | 17.86 / 17.88 → 0.37 / 16.59 | — | — | — | — |
| Six Iceberg appends, commit to verified coverage | 5.14–11.98 s | 2.61–6.98 s | — | — | — |
| PostgreSQL 19, 32,769 rows, `net-*` (80) | **59.7** / 83.8 native, 82.1 / 107.5 REST | 69.7 / **73.2** | — | — | 306.3 / 310.5 direct SQL |
| Same SQL cursor, `*landing*` (61) | 75.4 / 92.3 native, 82.1 / 96.7 REST | **69.4 / 72.6** | — | — | 394.4 / 394.6 direct SQL |
| Same 32,769 rows, physical index bytes | 6,893,541 on RustFS | 4,172,636 on local disk | — | — | — |
| PostgreSQL 19, 3,200 logs, `*HTTP*` within IDs −319 to 0 (319 matches) | 72.0 / 182.5 → **9.6** / 33.8 native, 610.9 / 1,398.2 REST | 28.1 / **29.7** | — | — | — |
| Same interval, warm object GETs / bytes per search | 0 / 0 native, 120 / 700,574 REST | 0 / 0 | — | — | — |
| RustFS hydration, 32,771 originals, full scan → pruned `net-*` | — | — | — | — | 1,761 → 2,199 ms, 17 → 12 GETs, 962,733 → 665,036 bytes |
| Same hydration test, `*landing*` | — | — | — | — | 1,696 → 1,359 ms, 17 → 16 GETs, 962,733 → 903,606 bytes |
| RustFS hydration, 65 files, prior reader → physical postings, `net-*` | — | — | — | — | 4,609 → 1,359 ms, 65 → 19 GETs, 982,581 → 277,861 bytes |
| Same 65 files, `*landing*` completion | — | — | — | — | 4,804 → 2,364 ms, 65 → 38 GETs, 982,581 → 570,283 bytes |
| Same 65 files, `*timeout*` completion | — | — | — | — | 4,332 → 756 ms, 65 → 2 GETs, 982,581 → 16,699 bytes |
| Same publication on a one-file append, rebuild → reuse | — | — | — | — | 16.64 → 2.10 s, 64 → 1 original-object reads, 967,392 → 1,510 bytes |
| Huntr BM25, 4,096 originals, first ten / all 41 pages | 3.04 / 181.72 s assisted | — | — | — | 2.42 / 168.36 s request-local |
| 1M documents, 1,000 rules, shared / unrelated literals, best measured complete sweep | — | 613 / 721 ms | 1,331 / 1,010 ms | — | — |
<!-- backend-comparison:end -->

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
cargo package --locked --workspace --all-features
cargo build --locked --features cold --bin wc-lake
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
cargo run --locked --features hot --example print_ddl -- --selective-layout
```

See [LICENSE](LICENSE) and [NOTICE](NOTICE) for redistribution terms.
