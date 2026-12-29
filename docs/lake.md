<!-- SPDX-License-Identifier: Apache-2.0 -->
# Lake indexing

`wc-lake` builds conservative n-gram indexes from local Parquet inputs and stores
them as Iceberg Puffin sidecars. ClickHouse/Antalya still reads the data and
evaluates the exact predicate. The CLI does not crawl a catalog, download S3
objects or schedule indexing: callers supply files and their exact native
`_path` values.

Build the standalone binary with the library's `cold` feature; see
[build instructions](build.md). The compatibility workspace also exposes a
`wc-lake` target using the same source.

## File-level workflow

```bash
wc-lake index --column url --views raw,decoded,revdomain \
  --field-id 2 --snapshot-id 42 --sequence-number 3 \
  --out urls.puffin local.parquet=s3://bucket/table/data/file.parquet
wc-lake inspect urls.puffin
wc-lake prune urls.puffin --kind wildcard --view decoded --pattern '*/wp-admin/*'
wc-lake sql urls.puffin --table lake.http --select 'ts, url' \
  --kind wildcard --view decoded --pattern '*/wp-admin/*'
```

Use the actual snapshot, sequence and field IDs and the exact `_path` reported
by the engine. An input without `LOCAL=LAKE_PATH` uses the same path for both.
`index` defaults to view `raw` and `--max-value-bytes 8192`; omitted metadata IDs
are `-1`, so provide real IDs when binding to an Iceberg snapshot. Overlong
values make the whole file a candidate. NULL values do not match the strict
search predicates. `prune` prints candidates within the supplied inventory;
it does not enumerate unknown current files.

`sql` accepts `--where EXPR`, `--prune off` and `--known-table TABLE`. `--select` and `--where` are
trusted SQL fragments, not data literals. The generated SQL retains the exact
matching predicate.

For PostgreSQL, export the index:

```bash
wc-lake export-pg urls.puffin --name http_url --out-dir /tmp/http-url-index
```

Then load it in psql, replacing the previous index atomically:

```sql
BEGIN;
DELETE FROM wc_lake_index WHERE index_name = 'http_url';
\copy wc_lake_index(index_name,column_name,views,snapshot_id) FROM '/tmp/http-url-index/index.csv' CSV
\copy wc_lake_file FROM '/tmp/http-url-index/files.csv' CSV
\copy wc_lake_gram FROM '/tmp/http-url-index/grams.csv' CSV
COMMIT;
```

The [SQL functions](sql-api.md) query these tables. A foreign table's `lake_index`
option enables file-level pruning automatically for supported predicates.

For large inventories, load the exported ClickHouse inventory artifacts as well:

```bash
clickhouse-client --multiquery < /tmp/http-url-index/known-schema.sql
clickhouse-client --query="$(cat /tmp/http-url-index/known-insert.sql)" < /tmp/http-url-index/known.csv
wc-lake sql urls.puffin --table lake.http --kind wildcard --view decoded \
  --pattern '*/wp-admin/*' --known-table wc_lake_known
```

`export-pg --known-table db.inventory` selects a different validated table name.
The CLI creates files only; the two `clickhouse-client` commands perform the
remote load. Set the FDW table option `lake_known_table 'wc_lake_known'` to use
that inventory during planning without making a planner network request.

The server table has `(index_name String, path String)` columns. Here
`index_name` is a versioned SHA-256 digest of the sorted, deduplicated,
length-framed path inventory, also written to `coverage-id.txt`; it is **not**
the mutable PostgreSQL index name passed to `--name`. Always load the generated
rows unchanged. Different inventories receive different keys, so a newer
superset cannot exclude files unknown to an older local index. An incomplete
load or absent generation widens the scan safely. A missing table is an engine
error. Treat the loader and sidecar as trusted; manually inserting foreign paths
under an existing digest violates the coverage contract.

## Input and memory limits

The file index builder accepts at most 128 files, 64 KiB of indexed paths,
1 million distinct grams and 1 million postings. `inspect`, `prune`, `sql` and
`export-pg` accept `--large-inventory on` for externally assembled large indexes:
this opts into at most 65,536 files and 8 MiB of paths, while retaining the
16 MiB sidecar, 32 MiB decompressed blob, 128 MiB decoded backing and 1 million
gram/posting limits. Default reads and the Parquet builder remain at 128 files
and 64 KiB of paths. Values are limited to at most 8192 bytes. An overlong value or exhausted gram/posting budget marks its file
for unconditional rechecking; it must remain a candidate. Short values after an
overlong value are still indexed. Invalid configuration and excess file/path
counts are errors before Parquet inputs are opened.

Parquet admission checks the footer and projected page headers before Arrow
decoding. Limits are 1 MiB of footer metadata, 64 physical columns, 4096 row
groups, 1 million rows per group, 65,536 projected pages per file, 64 KiB per
page header and 16 MiB of compressed or uncompressed bytes per page. The
projected columns in a group may total at most 64 MiB in each compressed and
uncompressed representation. Compact metadata collections, schema children
and nesting are checked before upstream allocation.

Search and guard columns must be top-level fields. Supported projected codecs
are uncompressed, Snappy, Zstd and LZ4_RAW. Data pages must use plain or
dictionary encoding; legacy LZ4 and delta encodings are refused. External column
files and encrypted files are also refused. A valid Parquet file outside this
supported subset must be rewritten before indexing. These restrictions apply
to file, group and identity construction.

String and binary columns decode into Arrow view arrays, retaining shared
dictionary backing instead of copying long dictionary values once per row.
Decoder errors stop iteration. With panic unwinding enabled, an upstream decoder
panic becomes a typed input error; a consumer built with `panic=abort` needs
process isolation for hostile inputs. Inputs must remain immutable between
admission and decoding.

CLI sidecar reads are capped at 16 MiB before decoding, including refresh/reuse
inputs. The segment command also enforces its remaining aggregate byte budget.
These limits bound specific components and retained backing; they are not a
process RSS limit. Native codec state, transient allocations, allocator overhead,
concurrent callers and caller-owned inputs contribute additional memory.

## Coverage and snapshot rules

The CLI `sql` command uses `lake_query_with_inventory`: it excludes only known
impossible immutable files. Its guard keeps files outside the indexed inventory,
even when no known file is a candidate. An unknown file must remain searchable;
an empty candidate list is not evidence that the current table is empty.

The PostgreSQL `wc_lake_sql` function and FDW `lake_index` option likewise retain
unknown files. They emit `_path NOT IN (...)` for known impossible files, so
appended or rewritten files with new paths remain searchable even when no
indexed file is a candidate. `wc_lake_candidates` still reports candidates only
within the stored inventory; it is not a complete list of current files.
Missing indexed views and patterns without usable grams disable path pruning.
With a server inventory configured, the generator chooses the shorter of the
inline exclusions and `(_path NOT IN (SELECT path FROM inventory WHERE
index_name = '<coverage digest>') OR _path IN (<candidates>))`. Selective
queries therefore transmit only candidates; dense queries can transmit the few
excluded paths. If both escaped guards exceed 64 KiB, path pruning is disabled;
exact matching and additional restrictions remain in place. The CLI reports
the choice or budget fallback on stderr, and the FDW reports it in EXPLAIN.

The stored `snapshot_id` describes the imported index, not a verified current
remote snapshot. These file-level exclusions do not need a matching snapshot
because they apply only to known immutable files. They do not authenticate the
table, paths, or index contents.

All reuse and exclusion depend on immutable paths. An overwritten object at the
same path invalidates its index. Snapshot metadata in an index is supplied by
the caller; it is not proof of catalog identity or completeness. Authenticate
sidecars and inventories and retain the original source's delete handling,
authorization restrictions and exact search predicate.

## Hourly, weekly and monthly archive files

For a writer or compactor using a month-partitioned Iceberg table, capture one
UTC reference time per run and group events by their original event timestamps.
Apply the first matching rule.

| Event date in UTC | Group files by |
| --- | --- |
| Today or yesterday | Hour |
| Earlier in the current month | Monday–Sunday week, clipped at the month boundary |
| Remaining dates in earlier months | Calendar month |

On March 1 of a leap year, February 29 stays hourly. On March 2 it joins the
February monthly files. Split busy buckets at the writer's file-size target.
Each output file must fit its Iceberg partition. With `days(event_time)`,
keep recent hours separate and clip older weekly and monthly buckets to a
single UTC day. With `months(event_time)`, a weekly file may span dates within
that month. Compare layouts on tables with the same partition transform to
measure the file policy independently of partition pruning.
Pass the table's time transform as `partition="day"` or `partition="month"` to
the [reference classifier](../tools/archive_layout.py). It returns the tier and UTC
bucket start for an admitted event. See the [writer example](operations.md#archive-compaction).

Publish late arrivals as appends. Replace immutable files in one Iceberg
snapshot when compacting and replan if the targeted inputs or applicable deletes
change concurrently. Build sidecar coverage for the new paths. While coverage
refreshes, keep new files eligible for the original time filter and exact RE2
check. Retain the files and index coverage needed by hunts on older snapshots.

## Puffin contract

The file-level blob type is `wildcard-ngram-v1`. It contains a `WCNG` header,
version 1, view bitmask, file paths/counts/flags and delta-encoded gram postings.
View IDs are `raw=0`, `lower=1`, `decoded=2`, `winpath=4`, `revdomain=5`.
ID 3 identifies the [previous domain transform](semantics.md#upgrading-domain-searches-in-the-024-checkout).
Upgrade readers before publishing sidecars that include ID 5.
The `has_unindexed` file flag preserves candidates whose values exceed the
indexing budget; a view absent from the index keeps all indexed files.

Metadata includes the column field ID, snapshot/sequence, `column`, `views`,
`files`, `grams` and `max-value-bytes`. Writers use zstd blobs and plain footers;
readers also support LZ4 footers and zstd/LZ4 blob compression. Decoders validate
bounds and posting/varint overflow. These are exact postings, but matching
trigrams still does not prove a full pattern match.

Keep these blobs in **separate Puffin files**, never mixed with deletion
vectors or sketches. ClickHouse's deletion-vector reader does not accept this
custom blob type. `stats-json FILE --statistics-path PATH` emits an optional
Iceberg `set-statistics` update; it does not publish the file or commit metadata.

## Experimental group and identity APIs

The following CLI commands are available for consumers implementing stronger
pruning. They are not enabled by the PostgreSQL FDW and are not automatically
integrated into an Iceberg catalog.

| Command | Output or behavior |
| --- | --- |
| `index-groups`, `plan-groups` | Group postings and per-file inclusive guard ranges |
| `refresh-groups` | Reuse immutable files; emit matching file/group sidecars |
| `index-identities`, `plan-identities` | Sparse UTF-8 identity candidates and optional SQL guards |
| `refresh-identities` | Reuse complete immutable-file identity indexes |
| `refresh-search` | Construct file, group and identity sidecars from one projected input pass |
| `segment-budget` | Check bounded aggregate Puffin envelopes; not identity or coverage certification |

Group bindings include table UUID, search/guard column names and field IDs.
`--guard-type int64` is the default and writes `wildcard-rowgroup-v1`;
`timestamp_us_utc` requires Arrow UTC microsecond timestamps and writes
`wildcard-rowgroup-v2`. Timestamp SQL guards support 1900–2299 UTC; out-of-range
groups widen. `plan-groups --range-sql on` adds validated expressions, not a
complete query.

`GroupIndex::plan_windowed` and `wc-lake plan-groups` can intersect a pattern's
candidate row groups with a half-open event-time interval. For a UTC microsecond
timestamp, pass the authenticated event-time column and its Iceberg field ID as
the guard. This example selects noon to 13:00 UTC on 1970-01-01.

```sh
wc-lake plan-groups groups.puffin --table-uuid "$TABLE_UUID" \
  --column message --field-id 2 --guard event_time --guard-field-id 1 \
  --guard-type timestamp_us_utc --start-us 43200000000 --end-us 46800000000 \
  --kind regex --view raw --pattern 'target[0-9]' --range-sql on
```

Both endpoints are signed Unix microseconds and start must precede end. For
an Int64 guard, pass `--unix-us-field-id ID` with the same guard field ID to
declare that the field stores Unix microseconds. If the pattern supplies no
grams, the time window alone can exclude groups. A selected group with unknown
bounds keeps its entire file eligible.

For Iceberg v3 `timestamptz_ns`, pass signed Unix nanoseconds as `--start-ns N
--end-ns N` to `plan-groups`. An existing microsecond or Int64 sidecar can still
exclude files through its text postings. Every candidate file is read in full.
The Rust equivalent is `GroupIndex::plan_text_files`. Keep the original bounds
in the query and compare signed ticks on the pinned Iceberg table.

```sql
WHERE toUnixTimestamp64Nano(event_time) >= toInt64('1791540000123456789')
  AND toUnixTimestamp64Nano(event_time) <  toInt64('1791540000123456790')
```

This selects only the first of the two adjacent instants. On a v3 table
partitioned by hour and tenant bucket, Antalya 26.8.34.20001 returned the
row at −1 ns for the signed-tick filter `[-1, 0)`. Comparisons directly
against `fromUnixTimestamp64Nano` constants missed that row with Iceberg
partition pruning enabled on that build. The signed-tick filter also returned
the expected row on Antalya 26.6.8.20004.

Apply the candidate guard together with the original `event_time >= start`,
`event_time < end`, and exact pattern predicate in every query branch. The
emitted ranges are inclusive group bounds and may extend beyond the window.
Retain unknown files from the pinned snapshot. With a missing or invalid
sidecar, or a `full_scan` response after a budget fallback, run those exact
filters across all admitted files. Read through Iceberg so the engine applies
deletes and the snapshot's partition specs. The [old-spec position-delete
fixture](testing.md#clickhouse-parity-and-the-lake) documents a reader limitation
that also affects unguarded scans on two tested engine builds.

Sparse identity construction requires a UTF-8 guard and writes
`wildcard-sparse-identity-v2`; readers also accept v1. `plan-identities
--guard-sql on` adds quoted identity predicates. Plans use `full_scan` and
per-file ranges/values: `null` means unrestricted, `[]` excludes only that known
file. Every unlisted file must still be read. A guard is a necessary condition,
not proof of identity uniqueness or a replacement for exact matching.

Refresh commands require the entire current inventory, matching bindings,
views and value budgets, and trusted immutable reuse inputs. They read new
files and remove omitted files; they do not hash unchanged remote objects.
`refresh-search` requires paired group/identity caches or neither. Directory
outputs use a fresh destination and write `manifest.json` last, after their
separate sidecars. Failed generations may leave partial unpublished files.
The marker does not provide power-loss durability, scheduling, concurrent
publisher coordination or automatic consumer reload.

Group/identity sidecars have bounded capacities, including 128 files, 1 million
postings and 16 MiB per file; groups additionally allow 4,096 groups. Exceeded
construction budgets and invalid bindings are errors or documented conservative
fallbacks, not permission to drop candidates. Consumer integration must pin all
query branches to the same snapshot and preserve unknown-file fallback. See
[testing](testing.md) for the available verification paths.

## Hydrating verified originals from a pinned Parquet inventory

With the `cold` feature, `libwildcard::lake::hydrate` can verify occurrences
directly against original Parquet byte strings. It accepts a pinned Iceberg
inventory, a row-group publication and a storage range reader. The catalog
consumer supplies the trusted table and snapshot IDs, sequence number, physical
column mapping, file sizes and SHA-256 digests. It resolves **all** applicable
Iceberg deletes to sorted, zero-based physical positions per file. Supply an
empty deletion list only for files with no applicable deletes. An unresolved
delete, unavailable object or unavailable trusted snapshot prevents a complete
result.

`publish-hydration` constructs the Puffin group index and a separate JSON
catalog from the same authenticated input bytes. The catalog binds the snapshot,
Puffin digest, physical group numbers, footer and projected column chunks.
Publishing a subset covers just those files. Supply a new output directory and
retain the printed SHA-256 in trusted snapshot metadata. The scanner accepts
that digest independently of the catalog location.

```json
{
  "snapshot_id": 42, "sequence_number": 3,
  "binding": {
    "table_uuid": "00000000-0000-0000-0000-000000000001",
    "column": "message", "column_field_id": 2,
    "guard": "occurrence_id", "guard_field_id": 1
  },
  "occurrence_column": "occurrence_id",
  "files": [
    {
      "path": "s3://lake/data/part.parquet", "length": 12345,
      "sha256": "<64 hex digits from the pinned original>",
      "deleted_positions": [15, 44]
    }
  ]
}
```

```sh
wc-lake publish-hydration --snapshot inventory.json --out-dir snapshot-42-publication \
  --views raw --max-value-bytes 8192 ./part.parquet=s3://lake/data/part.parquet

wc-lake scan-groups --snapshot inventory.json --coverage-dir snapshot-42-publication \
  --catalog-sha256 "$TRUSTED_CATALOG_SHA256" --sources sources.json \
  --pattern 'vpn-*' --kind wildcard --view raw \
  --request-latency-us 4000 --bytes-per-second 1048576 --max-gap 2048
```

For an append, give `publish-hydration` the prior `--coverage-dir` and its
independently trusted `--catalog-sha256`, the new snapshot inventory and a
new output directory. List the complete desired coverage, including unchanged
files. The publisher reuses a file’s projected byte layout and gram postings
when its path, length and SHA-256 agree and the table, field IDs, views and
indexing limit match. New or replaced files are fetched and indexed. Omitted
files leave the publication. Every read applies the current snapshot’s deletes.

`scan-groups` selects physical Parquet row-group ordinals from those postings.
It supports the Puffin coverage limits of 128 files and 4,096 groups. Files
with overlapping guard ranges can still skip individual groups. An uncovered
file or an unauthenticated catalog falls back to exact reads.

The example latency and throughput are calibration inputs. Set them to the
observed request latency and byte rate on the deployment's storage path.
Each file independently compares the cost of downloading the whole object
with fetching the footer and coalesced projected byte ranges. Whole-object
reads can still eliminate Parquet decoding for excluded groups. Requests to
coalesce a gap are capped by both its transfer cost and `--max-gap`.
The CLI defaults to four independent file readers. Use `--readers 1` through
`8` to fit the operator’s memory and connection budget. Source request and
byte estimates are admitted across the entire query before any GET. The
verified result count and bytes are shared across workers. Each worker
retains up to one admitted file and its decoder. When the occurrence ID is
separate from the Int64 guard, supply its Iceberg `occurrence_field_id`.
The original message can contain arbitrary bytes; results serialize it as a
JSON byte array, with its Int64 occurrence ID, file ordinal and physical row
position. Results are returned in inventory and physical position order.

A `sources.json` object maps each inventory path to a local filename or to
an operator-supplied HTTPS URL, including presigned S3 GET URLs. Explicit
loopback HTTP addresses are supported for local RustFS. The CLI uses curl
7.84 or later for remote ranges, enforces a 30-second request deadline, requires
the expected status and Content-Range, and verifies the returned original or
column hashes. Keep credentials and presigned URLs in a private mappings file.
The library accepts a `RangeSource` implementation directly. Authentication
and conditional/versioned S3 requests can therefore use the application's
existing storage client.

Unknown, changed or uncovered files use the exact full-object path. Omitting
the publication performs an exhaustive scan. An invalid, stale or mismatched
publication also widens the scan. Overflow entries remain candidates, and
a source integrity failure or exhausted resource budget fails the request
before results are emitted. The CLI supports `--max-requests`,
`--max-read-bytes`, `--max-matches` and `--max-result-bytes`. A publication
supports up to 128 immutable files, 4096 indexed groups in total and 256 MiB
per source object. The Parquet decoder applies its existing page, metadata,
row-group and projected-byte admission limits. Outputs above the requested
budget require the caller to partition its trusted inventory.
