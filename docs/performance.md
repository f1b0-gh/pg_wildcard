<!-- SPDX-License-Identifier: Apache-2.0 -->
# Search performance

Hot-search times are median milliseconds to the first eight verified occurrences / all matches unless a row specifies a different metric. Each route checked its complete occurrence-ID set against the original values, including matches in the uncovered file. A dash marks an engine outside that trial.

The first eight measure delivery. A PostgreSQL statement with `LIMIT 8` can
still wait for a foreign scan to drain and verify the remaining response.
Use completion time when estimating that cost. The small, single-client
trials give no estimate of production throughput under concurrent ingestion.

## Matched hot-log searches

| Workload | Quickwit | Antalya | Elasticsearch | Standalone Lucene |
| --- | ---: | ---: | ---: | ---: |
| 98,304 logs, compact indexes, `net-*` (197 matches) | 30.8 / 30.8 | 63.3 / 63.4 | 102.2 / 102.3 | **8.5 / 8.5** |
| Same cohort, `*landing*` (160) | **43.7 / 43.7** | 185.1 / 185.2 | 129.9 / 130.0 | 243.7 / 243.7 |
| Same cohort, `*hubble*` (2), completion only | 27.5 | 70.5 | 41.9 | 129.6 |
| Same cohort, `*images*` (42,171) | **52.7** / 893.5 | 73.3 / **325.8** | 132.3 / 4,127.0 | 166.9 / 1,733.2 |
| Same cohort, sealed index bytes | 8,253,327 + 474,285 catalog | 11,296,985 | 20,934,754 | 4,250,513 |

The compact-index cohort used 12 shuffled blocks, one warmed client, the same
97,280 indexed rows and 1,024 uncovered originals. All 192 timed runs and
four small-page continuation checks matched the oracle. Warm searches made
zero RustFS requests. Quickwit 0.9.1 used
one split, Antalya used an ordered MergeTree part, Elasticsearch 9.5.6 used
a `wildcard` field, and standalone Apache Lucene 10.6.0 used `WildcardQuery`
on an untokenized field. No eight-hit time exists for `*hubble*`. Quickwit
had the lowest median there but beat Antalya in only five of twelve blocks.
[Matched hot-log protocol](../tests/benchmarks/README.md#matched-hot-log-protocol)

## Split pruning and routing

| Workload and metric | Quickwit | Antalya | Ursus / local baseline |
| --- | ---: | ---: | ---: |
| 98,304 logs, ten splits, `net-*`, first / all | 17 / 17 | 49 / 75 | 72 / 204 resident, 115 / 610 Parquet |
| Same snapshot, `*landing*`, first / all | 13 / 13 | 50 / 96 | 69 / 183 resident, 103 / 667 Parquet |
| 100 small splits, all splits searched, prefix / substring completion | 216 / 294 | 105 / 175 | — |
| 100 splits, warm `net-*`, initial pruning experiment, all → eligible | 33.9 → 11.9 ms | — | — |
| Same query, first use of a searcher, index GETs | 524 → 105 | — | — |
| 100 splits, production split catalog, all → eligible, `net-*` / `*hubble*` completion | 27.0 → 24.4 / 78.8 → 4.9 ms | — | — |
| Same catalog, absent `*qzxz*` / dense `*images*` completion | 105.9 → 1.6 / 1,796.6 → 1,693.4 ms | — | — |
| 12 unseen patterns on 107,520 logs, sum of per-pattern median times | 705 ms | 711 ms | Used for broad Quickwit queries |
| Native first-page policy, 8,192 logs, `net-*` (47), remote only → overlap | 4.32 / 4.41 → 2.95 / 4.92 | — | — |
| Same policies, `*landing*` (15) | 3.93 / 3.96 → 4.87 / 4.90 | — | — |
| Same policies, explicit ID interval 1,020–1,040 (21) | 17.86 / 17.88 → 0.37 / 16.59 | — | — |
| Six Iceberg appends, commit to verified coverage | 5.14–11.98 s | 2.61–6.98 s | — |

The ten-split comparison used one analyst, resident originals, eight paired
rounds and a shared host. The prefix matches the hostname at the start of the
original raw log line. In the 100-split prefix trial the pattern excluded 79
splits. The signed catalog added 1.25 MB (12.6% of index bytes) and took 1.40 s
to admit. With that catalog resident, cold completion fell from 1,004 to
232 ms and index bytes received fell from 796,840 to 168,485. The production replay used four repetitions per pattern and pruning
policy, 108 searches in total. The default pruned splits locally and sent one
term to Quickwit. On `*landing*`, that took 52.6 ms. Sending a conjunction of
terms took 202.8 ms. Dense `*images*` still visited all splits. The mixed-workload test froze
its routing rule on an earlier snapshot and preceded the split-skipping change.
[Original NASA records](https://ita.ee.lbl.gov/html/contrib/NASA-HTTP.html) ·
[Native entry point and live protocol test](../crates/wildcard-quickwit-client/README.md)

## PostgreSQL 19

| SQL workload and metric | Quickwit | Antalya | Direct SQL |
| --- | ---: | ---: | ---: |
| PostgreSQL 19, 32,769 rows, `net-*` (80) | **59.7** / 83.8 native, 82.1 / 107.5 REST | 69.7 / **73.2** | 306.3 / 310.5 direct SQL |
| Same SQL cursor, `*landing*` (61) | 75.4 / 92.3 native, 82.1 / 96.7 REST | **69.4 / 72.6** | 394.4 / 394.6 direct SQL |
| Same 32,769 rows, physical index bytes | 6,893,541 on RustFS | 4,172,636 on local disk | — |
| PostgreSQL 19, 3,200 logs, `*HTTP*` within IDs −319 to 0 (319 matches) | 72.0 / 182.5 → **9.6** / 33.8 native, 610.9 / 1,398.2 REST | 28.1 / **29.7** | — |
| Same interval, warm object GETs / bytes per search | 0 / 0 native, 120 / 700,574 REST | 0 / 0 | — |

The PostgreSQL 19 trials used an ordered SQL cursor, matched pgrx development
builds and eight interleaved repetitions. On 32,769 rows, native Quickwit reached eight
prefix matches first. Antalya completed both queries fastest. Sealing the four
Quickwit splits took 61.2 s. The deliberately damaged split stayed eligible
and the exact source supplied its matches. That trial measured client response bytes.
On 3,200 rows the signed-ID bounds cut the native search from 100 splits and
25 candidate pages to 10 splits and three pages. It returned the first eight
matches ahead of Antalya in every block. The separate seal took 7.57 s and
403 object GETs to authenticate all 100 splits. [PostgreSQL FDW qualification](../tests/fdw/README.md)

## Local PostgreSQL trigrams

On 2026-12-29 we measured ordinary PostgreSQL `LIKE` on ten million synthetic
HTTP messages in one generation. The temporary table uses the columns and
primary key of `wildcard_qw.original`. This trial measures the local alternative
available when PostgreSQL already stores every original. It runs no FDW and
uses a different corpus and query order from the 98,304-row trials above.

Median execution time in milliseconds over five alternating runs after one
warmup per plan. Each query returns every matching ID to the executor without
sorting or network delivery. The bitmap plans use `gin_trgm_ops` on `message`.

| SQL pattern | Matches | Sequential, 8 MiB | GIN, 8 MiB | Sequential, 2 GiB | GIN, 2 GiB |
|---|---:|---:|---:|---:|---:|
| `net-%` | 20,000 | 6,133.1 | 12,659.6 | 2,287.8 | 219.1 |
| `%landing%` | 16,000 | 7,853.0 | 13,831.5 | 4,831.7 | 60.9 |
| `%images%` | 4,278,858 | 8,238.1 | 9,008.5 | 5,017.1 | 5,341.3 |

With `temp_buffers` set to 2 GiB, every plan found all its blocks in local
buffers. GIN helped the two selective searches. For `%images%`, which
matched 43% of rows, a sequential scan was faster. With 8 MiB the GIN
scan for `%landing%` ranged from 188 to 15,866 ms. The host was also
compiling Rust code, and the two sessions ran at different times. Their
difference cannot be attributed to buffer size alone. Recheck on your own
permanent table, which uses shared buffers.

PostgreSQL 19.0 with pg_trgm 1.6 used one client, a two-CPU container limit,
256 MiB shared buffers, 64 MiB work memory, no JIT and no parallel workers.
The heap occupied 962,519,040 bytes and GIN added 493,969,408 bytes. The
index builds took 361.9 and 353.2 seconds. Checking the generated ID rules
against all three patterns found zero membership mismatches in both runs.
All 72 plans returned the expected counts.
[Individual timings and buffer counts](../tests/benchmarks/results/2026-12-29/pg_trgm.csv) ·
[Reproduce the baseline](../tests/benchmarks/README.md#local-pg_trgm-baseline)

## RustFS hydration and publication

| Workload | Source reads and elapsed time |
| --- | ---: |
| RustFS hydration, 32,771 originals, full scan → pruned `net-*` | 1,761 → 2,199 ms, 17 → 12 GETs, 962,733 → 665,036 bytes |
| Same hydration test, `*landing*` | 1,696 → 1,359 ms, 17 → 16 GETs, 962,733 → 903,606 bytes |
| RustFS hydration, 65 files, prior reader → physical postings, `net-*` | 4,609 → 1,359 ms, 65 → 19 GETs, 982,581 → 277,861 bytes |
| Same 65 files, `*landing*` completion | 4,804 → 2,364 ms, 65 → 38 GETs, 982,581 → 570,283 bytes |
| Same 65 files, `*timeout*` completion | 4,332 → 756 ms, 65 → 2 GETs, 982,581 → 16,699 bytes |
| Same publication on a one-file append, rebuild → reuse | 16.64 → 2.10 s, 64 → 1 original-object reads, 967,392 → 1,510 bytes |

The 65-file RustFS trial used 32,771 originals, four shuffled blocks, 128 rows
per Parquet group and one uncovered file. Selecting physical postings reduced
the prefix from 257 decoded groups to 31. The append reused 63 authenticated
files and produced the same catalog digest as all three complete rebuilds.
[Hydration and incremental publication](lake.md)

## Huntr BM25

| Workload | Quickwit-assisted | Request-local |
| --- | ---: | ---: |
| Huntr BM25, 4,096 originals, first ten / all 41 pages | 3.04 / 181.72 s assisted | 2.42 / 168.36 s request-local |

This experiment compared two ways to rank messages the analyst could already read in a completed hunt. Both returned the same ordered IDs and scores. Huntr shows results newest first by default, with optional BM25 in its analyst CLI. Investigator review times were unavailable. [Huntr ranking and access checks](https://github.com/f1b0-gh/huntr/blob/main/docs/hunt-relevance.md)

## Indicator sweeps

| Workload | Antalya | Elasticsearch |
| --- | ---: | ---: |
| 1M documents, 1,000 rules, shared / unrelated literals, best measured complete sweep | 613 / 721 ms | 1,331 / 1,010 ms |

The separate million-document sweep returned 10,000 exact row/indicator/view
pairs. The table shows staged native Antalya and four concurrent Elasticsearch
searches. The full nine-route series includes PostgreSQL delivery, antalya-rs,
warmup, ranges and repeat counts. [Sweep measurements and protocol](../tests/benchmarks/README.md#november-2026-sweep-measurements)
