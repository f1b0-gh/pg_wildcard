<!-- SPDX-License-Identifier: Apache-2.0 -->
# wildcard_fdw

`wildcard_fdw` is a scan-only PostgreSQL foreign data wrapper for
ClickHouse/Antalya search. It pushes exact search predicates, projects required
columns and optionally prunes indexed lake files. Joins and aggregates remain
local. Deployments using Quickwit can select the separate `quickwit_fdw` wrapper
described in the [extension guide](../pg_wildcard/README.md).
It can coexist with pg_clickhouse for general analytics.

```sql
CREATE SERVER ch FOREIGN DATA WRAPPER wildcard_fdw
  OPTIONS (url 'https://antalya.example', database 'logs');
CREATE USER MAPPING FOR CURRENT_USER SERVER ch
  OPTIONS (bearer_token '<application-issued-token>');
CREATE FOREIGN TABLE http (
  id bigint, ts timestamptz, url text
) SERVER ch OPTIONS (table 'logs.http');

SELECT id, ts, url FROM http
WHERE wc_match(url, '*/wp-admin/*.php', 'decoded')
ORDER BY id LIMIT 20;
```

The source must expose compatible scalar types; use a typed UTC timestamp such
as `DateTime64(6, 'UTC')`. The application obtains and refreshes bearer tokens.
Legacy `user`/`password` mappings and URL credentials are refused. Token rotation
uses `ALTER USER MAPPING ... OPTIONS (SET bearer_token '...')`; cached client
identity includes the token. Protect catalog access to mapping credentials.

## Options

| Scope | Option | Default / meaning |
| --- | --- | --- |
| Server | `url` | `http://127.0.0.1:8123` |
| Server | `database` | `default` |
| Server | `timeout_ms` | `60000`; integer 1–300000 |
| Server | `terminal_policy` | `flush_first`; also `observe_first`, `observe_only`, `in_band` |
| Server | `batch_bytes` | `16777216`; integer 65536–16777216, per-batch retained charge / pending-read reservation, not backend RSS |
| Server or table | `settings` | Allowlisted comma-separated `key=value` pairs; table value overrides server value |
| Mapping | `bearer_token` | Required, nonempty |
| Table | `table` | Remote source |
| Table | `materialized_views` | Off; `true` uses conventional `<col>_<view>` columns |
| Table | `lake_index` | Optional name in `wc_lake_index` |
| Table | `lake_known_table` | Optional ClickHouse inventory loaded from `wc-lake export-pg` |
| Table | `rows` | Optional planner row estimate |
| Table | `candidate_columns` | Off; bounded comma-separated plain identifiers |
| Table | `candidate_prewhere` | Off; place candidate filter in PREWHERE when enabled |
| Table | `candidate_mode` | `manual`; `auto` enables bounded native plan comparison |

Authentication and endpoint options cannot be overridden on foreign tables.
Allowed settings are `max_threads` (1–64), `max_block_size` (1–16384; default
1024), `max_execution_time` (>0 and ≤300 seconds), `object_storage_cluster`
(a short cluster name), and `iceberg_snapshot_id` (positive integer). They are
encoded as HTTP settings, not interpolated as arbitrary SQL.

## Local and remote indexes

A foreign table has no local row storage and cannot receive a PostgreSQL index.
Indexes on the Antalya source can help when the generated remote predicate is
eligible; inspect the remote SQL and native `EXPLAIN indexes=1,actions=1`, then
measure reads and latency. An index appearing in a plan does not establish a
performance benefit.

PostgreSQL indexes remain useful on local tables joined to the foreign table
and on lake metadata. The existing primary keys cover `wc_lake_index(index_name)`,
`wc_lake_file(index_name, file_ord)` and `wc_lake_gram(index_name, gram)` lookups.
A local watchlist index does not automatically reduce remote reads: this wrapper
keeps joins local and pushes constant-pattern search predicates.

A local materialized copy can have ordinary PostgreSQL indexes, at the cost of
storage and explicit refreshes. PostgreSQL documents this
[materialized-view use with foreign data](https://www.postgresql.org/docs/18/rules-materializedviews.html).
Treat measurements of such a copy separately from direct Antalya and full FDW
delivery.

On local text columns, constant-pattern `wc_match` and `wc_like` calls in the
`raw` view can simplify to PostgreSQL `LIKE`. This exposes eligible predicates
to [pg_trgm GIN/GiST indexes](https://www.postgresql.org/docs/18/pgtrgm.html).
It does not imply index support for every `wc_*` function or transformed view;
check the resulting PostgreSQL plan.

This wrapper does not implement `AnalyzeForeignTable`. Its planner row estimate
defaults to 1,000 and can be set with the table's `rows` option. Keep local table
statistics current and compare estimates with actual rows in `EXPLAIN ANALYZE`;
changing the estimate affects planning, not remote filtering or indexing.

## Pushdown and rechecks

Constant-pattern `wc_match`, `wc_like` and `wc_regex` calls compile to exact
native predicates. Supported ordinary comparisons, LIKE/NOT LIKE, NULL tests
and Boolean combinations can also be pushed down. Every qual remains a local
PostgreSQL check. Correct pushdown returns the same rows: tests require zero
rows removed by local rechecks. Rechecks cannot recover remotely excluded rows.

Ordinary text equality/inequality and LIKE require a deterministic PostgreSQL
collation; ordering comparisons additionally require byte ordering. Unsupported
collations keep the predicates local and exclude them from candidate/lake
extraction. Extension `wc_*` matching follows its own [semantics](semantics.md),
independent of the column collation. The planner support hook preserves these
extension predicates on this wrapper.

Remote ordered limits are conservative: a simple single-source SELECT, integer
sort columns, constant nonnegative LIMIT/OFFSET and exact supported quals are
required. Joins, aggregates, windows, subqueries, DISTINCT, CTEs, row-security
quals and other unsupported shapes disable the optimization. The remote query
fetches `LIMIT + OFFSET` with explicit null ordering, up to one million rows;
PostgreSQL retains its own Sort/Limit and applies OFFSET once. Text, float and
timestamp ordering do not use this optimization.

`lake_index` intersects supported candidates on the indexed column and excludes
only known impossible files. Unknown appended or rewritten paths remain visible,
including when no indexed file is a candidate. `lake_known_table` enables a
server inventory keyed by a digest of the exact local inventory; selective
queries send candidates and dense queries send exclusions. Path guards over
64 KiB fall back to an unrestricted scan, with the reason visible in EXPLAIN.
The index must bind immutable file paths; see the
[lake coverage rules](lake.md#coverage-and-snapshot-rules).

PostgreSQL LIKE patterns are parsed and re-emitted with canonical ClickHouse
escapes; malformed or oversized patterns remain local. Temporal constants are
converted from PostgreSQL's binary epoch values, independent of DateStyle and
TimeZone. Timestamp comparisons use exact UTC microseconds, and dates use ISO
Date32 literals. Cross-type temporal comparisons and constants outside the
1900–2299 ClickHouse range remain local to preserve PostgreSQL semantics.

## Arrow transport and completion

Execution uses the shared `antalya-rs::AntalyaClient` and ClickHouse Arrow
transport. Each backend runtime has one asynchronous worker and at most four
blocking workers, alongside a four-client identity cache and at most four active
scan producers. Arrow batches pass through a channel of capacity one.
PostgreSQL checks interrupts and converts values on its backend thread; workers
do not call PostgreSQL APIs. Runtime creation temporarily blocks asynchronous
signals on the backend so its workers, including lazy DNS workers, inherit a
blocked mask from birth. The backend's original mask is then restored. An
`on_thread_start` hook also blocks asynchronous signals before any worker runs
user tasks, including a lazy blocking worker submitted directly by a future
backend caller. Such callers must still mask around thread creation if they
need protection before the startup hook; current DNS submissions originate
from already-masked workers. Process control stays on the backend thread. Query dispatch starts at
first tuple demand, so LIMIT 0 and unused branches do not execute remote queries.
Rescans start a new query. Plain EXPLAIN performs no network I/O.

The blocking-pool limit also covers system DNS work submitted through Tokio.
Aborting a lookup does not interrupt an already-running system resolver call:
that work can outlive the scan deadline and occupies its blocking worker until
it exits. The pool limit bounds running blocking workers, not queued work, DNS
duration, runtime shutdown time or all threads in the PostgreSQL process.

HTTP EOF alone is not successful completion. The default terminal policy
requires a fresh query-log observation bound to the query and a matching result
row count. The mapping principal needs access to the source and
`system.query_log`, with query/settings logging enabled. `flush_first` tries to
flush logs; `observe_first` first tries observation; `observe_only` avoids the
flush. Proof must arrive within the operation deadline. Missing evidence or
privileges fail the statement.

`in_band` requires compatible native `JSONEachPacketBase64` framing around
ArrowStream. It requires terminal progress, compatible result counts, complete
Arrow and clean HTTP EOF; late exception packets fail. Unsupported servers
fail rather than silently reducing the proof requirement. Normal LIMIT/cursor
close and rescans drain the stream and require terminal confirmation. Explicit
cancellation and error cleanup abort the scan.

Rows received before terminal success are provisional: a later transport,
engine, timeout or completion failure fails the SQL statement. Output already
streamed to a client cannot be retracted.

Terminal status has its own channel and never waits for space in the Arrow
queue. A timeout or an unconfirmed producer exit discards unread provisional
events before releasing scan admission, even if PostgreSQL is not polling.
Confirmed success and other errors preserve queued data before delivering their
terminal status; such queued batches can outlive the producer permit.
Sending to a closed queue is an unconfirmed failure, not successful completion.

The local worker must also return normally before the FDW reports completion.
A success receipt followed by a cancelled task, panic or missing join is
unconfirmed. Normal completion checks backend interrupts during the join.
Cleanup after an error closes the receiver, discards unread data and requests
task cancellation. A cancelled join acknowledges local destruction only. A
panicked join is an error, even if the task was already marked finished.

The first join attempt starts one two-second wait budget for that scan. A retry
or destructor uses only the remaining time. Destructors never call PostgreSQL
or raise a second SQL error. When the wait expires, the backend retains the
join handle across client changes. New scans fail while cancellation is still
pending. The next admission checks the handle again and reports a late worker
panic once. The producer owns its permit until its own cleanup finishes.

These checks concern the local scan task. They cannot establish that the remote
query or a running DNS lookup has stopped. If the process aborts, Rust cleanup,
joins and terminal publication are not guaranteed. No in-process code can
confirm that scan after an abort.

## Tuple boundary and budgets

The PostgreSQL database must use UTF-8. Initial Arrow schema validation also
applies to empty results; schemas must stay identical between batches. Only
required columns are decoded. Each retained batch prepares typed Arrow handles
once. Text checks inspect only the covered slice of the byte buffer; a possible
NUL selects exact checks for each non-NULL value. Validated Arrow string arrays
reuse their UTF-8 guarantee. Binary text columns covering their entire value
buffer can share validated Arrow string handles after Arrow checks UTF-8 and
all value boundaries once. If that check fails or the column covers only part
of its buffer, conversion retains per-value UTF-8 checks; a bad value or NULL
payload never rejects other rows during preparation. Prepared handles retain
the batch byte charge until they are dropped.
Output text and bytea are copied through pgrx's guarded allocation boundary into
the PostgreSQL context for the current tuple, so they never borrow batch storage.

| PostgreSQL type | Accepted Arrow representation |
| --- | --- |
| `text`, unbounded `varchar` | UTF8/Binary, large variants, FixedSizeBinary; valid UTF-8 without NUL |
| `bytea` | Same families, preserving arbitrary bytes |
| `smallint`, `integer`, `bigint` | Signed/unsigned integer arrays within target range |
| `boolean` | Boolean or UInt8 restricted to 0/1 |
| `real` | Float32 |
| `double precision` | Float32 or Float64 |
| `date` | Date32 within the supported AD chrono range |
| `timestamp`, `timestamptz` | Timestamps in seconds/milliseconds/microseconds/nanoseconds, absent or UTC timezone, exactly representable in microseconds and within the supported AD chrono range |

NULL remains NULL. Domains, arrays, decimal/numeric, unsupported modifiers,
non-UTC timezone metadata, invalid text and overflow fail explicitly. Nanoseconds
must be divisible by 1000. Untyped integers are not accepted as timestamps;
expose a typed UTC projection if a server exports legacy DateTime as UInt32.
`timestamp` uses UTC wall-clock fields; `timestamptz` preserves the UTC instant.

Limits are one million result rows, 64 MiB server result bytes with overflow
errors, 16 MiB per decoded batch and 1 MiB per string field. `max_block_size`
is a requested block size, not a hard Arrow row cap or an increase to these
budgets. The batch byte check occurs after upstream Arrow decoding, so it is
not a preallocation defense against a malicious server. Configure trusted
destinations. An active scan can hold a current, queued and pending-send batch.

These limits cover different owners. The four-producer limit does not count
completed streams retaining confirmed queued batches, and the client identity
cache does not revoke clients still held by sessions. Client buffer leases,
PostgreSQL tuple copies, native decoding and allocator overhead are separate
from the per-batch check; the listed limits do not form a backend-wide RSS cap.

## Optional candidate staging and diagnostics

Candidate columns enable additional escaped scalar LIKE tests from conservative
grams. The exact predicate remains in place; unsupported branches widen.
PREWHERE requires native engine support and is never automatically enabled for
Iceberg. Candidate staging can add work and remains opt-in.

`candidate_mode='auto'` compares exact and candidate variants using bounded,
confirmed native EXPLAIN probes at first tuple demand. It recognizes a limited
single-MergeTree-reader plan shape and caches preferences by client identity.
Each client in a backend retains at most 32 preferences, keyed by both SQL
alternatives and query settings, with a 64 KiB combined key limit. Reuse promotes
a preference for eviction purposes, but its 60-second lifetime still starts at
insertion. Pooling connections can amortize probes; fresh backends and expired
preferences probe again. Preferences never contain rows or completion evidence.
Unknown plans use exact SQL; authentication, transport and confirmation errors
still fail. Preparation, execution and completion share the deadline.

`EXPLAIN ANALYZE` reports generated SQL and scan/transport counters.
`FDW batch preparation` measures typed-handle preparation and batch NUL scans
separately from `FDW row conversion`, which excludes that work. Both timings are collected
only when executor timing is requested; `FDW row timing enabled` applies to both.
With `TIMING OFF`, both are zero and unmeasured, with no clock reads at either
boundary. Body-wait time includes server execution and scheduling; it is not
pure network latency. Diagnostic clocks overlap and must not be added as
independent components of ordinary query latency.

See [testing](testing.md) for native and chDB checks and [operations](operations.md)
for deployment requirements.

For controlled profiling, the server option `batch_bytes` lowers the published
client's per-execution retained Arrow batch limit (65536–16777216 bytes, default
16777216). It is part of the cached client identity. It also controls the
pre-read reservation; it does not change the client's shared 64 MiB retention
budget, server result limits, string limit or PostgreSQL memory allocation.
`FDW peak individual batch bytes` is the maximum charge of one returned batch,
not the simultaneous sum of current/queued/pending batches and not backend RSS.

`FDW last query ID` correlates the last execution with native `system.query_log`;
`FDW executions` identifies rescans. `FDW first batch` is the published client's
offset to the first decoded batch, including admission and identity work. It is
omitted for multiple executions and must not be called HTTP time-to-first-byte.
Body wait includes server execution and scheduling. Decode, polling, queue wait,
terminal confirmation and PostgreSQL executor clocks overlap; they cannot be
summed into exclusive stages. Local recheck rows remain visible in the PostgreSQL
plan, but local recheck CPU time is not separately instrumented.

The paired native profiler is `tests/benchmarks/fdw_profile.py`; its direct path
uses `tests/transport/examples/fdw_profile.rs` with the same SQL, projection and
query settings. Build both the extension and direct worker with release settings
for performance comparisons. Results retain raw EXPLAIN and query-log rows.

Controlled [streaming, completion and cache measurements](../tests/benchmarks/results/2026-11-22/perf-plan/fdw-tuning/)
show why tuning should use the application's complete route. Requested blocks of
4,096 improved the narrow direct/client and full-COPY controls at the same batch
budget, while 16,384 was not consistently better for COPY and exceeded the plain
wide-row budget in one warmup. Start with an explicit `max_block_size=4096` trial
for broad narrow scans; verify values, completion, actual batch charges and full
delivery time before adopting it.

On the measured framing-capable Antalya fixture, `terminal_policy 'in_band'`
was fastest for short selective scans and avoided separate query-log confirmation
requests. Broad framed responses have different byte/CPU costs. `observe_only`
can wait for asynchronous log publication; the server's log cadence materially
affected these small-query controls. Keep `flush_first` as the general default
and choose a policy only with the required server capability and completion proof.
Reuse pooled PostgreSQL backends when adaptive preparation matters: preferences
are backend-local and expire 60 seconds after insertion even when frequently used.

## PostgreSQL Quickwit candidate scans

The `quickwit_fdw` table exposes `occurrence_id bigint, message text`. The default PG19 build
includes the version-pinned LeafSearch transport and REST. Build with
`--no-default-features --features pg19,quickwit` for REST alone.
Add `antalya` when one installed library must support both wrappers.
`wc_backend_enabled('quickwit-native')` identifies a build with native gRPC support.
PostgreSQL applies the original `wc_match(message, pattern, 'raw')` qual.
Unindexed, oversized, changed and unaudited rows come from the authoritative
`wildcard_qw.original` relation under the statement snapshot.

```sql
CREATE SERVER qw FOREIGN DATA WRAPPER quickwit_fdw
  OPTIONS (url 'https://quickwit.example', grpc_url 'https://searcher.example:7281');
CREATE USER MAPPING FOR CURRENT_USER SERVER qw
  OPTIONS (bearer_token '<rest-token>', leaf_bearer_token '<searcher-token>');
CREATE FOREIGN TABLE logs(occurrence_id bigint, message text) SERVER qw
  OPTIONS (index_id 'logs-2026-02', generation 'snapshot-420', transport 'leaf');
SELECT wc_quickwit_seal('logs'::regclass);
SELECT occurrence_id FROM logs WHERE wc_match(message, '*timeout*', 'raw')
ORDER BY occurrence_id;
```

For REST, select `transport 'compact'` or `transport 'hits'` and omit `grpc_url` and `leaf_bearer_token`. Both credentials are
optional on a private anonymous service. Native bearer credentials require
HTTPS, with operator system trust roots. The published index must be immutable
for the duration of a scan. The native endpoint must be Quickwit 0.9.1 on a
searcher authorized and able to serve **every** selected split. A missing split,
protocol error, deadline or cancellation fails the statement. A provisional
cursor page contains verified originals. Fetch to exhaustion or close
successfully for terminal confirmation.

| Table option | Execution |
| --- | --- |
| `transport 'compact'` (also used when omitted) | Exact-count terms aggregation with signed occurrence-ID seek. Uses stored-hit continuation when the aggregation cannot safely represent a 64-bit ID. |
| `transport 'hits'` | Stored-hit REST continuation with the sealed raw wildcard predicate. |
| `transport 'leaf'` (Nickel default) | Candidate IDs from the version-pinned native protocol. Uses full split/segment/document continuation, audited terms and split selection. |
| `page_size` | Explicit 1–1,024 candidates per request. With the default compact/native configuration, start at 128 and grow to 1,024 on continuation. |

Publishers first load immutable source IDs and messages into
`wildcard_qw.original` for the generation, then commit a seal after all
intended remote splits publish. The seal checks stored original text and
required terms before marking each original covered. Changed originals become
uncovered in the same PostgreSQL transaction. A reader subject to source or
manifest row security scans only its visible originals.

Export `config/hot-search.ncl` with `pg_projection_audit=true` to store the
raw message and term evidence for PostgreSQL. `pg_transport='Leaf` enables
both automatically. The storage endpoint, S3 bucket, region and path-style
addressing are configurable. Supply RustFS or other S3 credentials to the
Quickwit service. A REST reader can use a legacy sealed raw mapping. A native
reader requires an audited term mapping and a seal published with its endpoint.

Native sealing separately reads **every** pinned split's match-all ownership
stream, joins occurrence IDs to the independently retrieved stored fields and
PostgreSQL originals, then records authenticated per-split term summaries.
It retains at most 128 summaries and 131,072 combined terms/overflow locators,
with a 2 MiB limit on encoded evidence. Missing or invalid summaries keep
the corresponding splits eligible. The row-level coverage check still routes
every unaudited original locally. Each backend can reuse a single immutable
catalog under its current role, endpoint credentials, generation and
snapshot-visible manifest digest. Rescan reuse of projected originals is
bounded to 4,096 rows/1 MiB within one statement.

`EXPLAIN (ANALYZE, MEMORY)` reports actual candidate pages, REST calls and
response-body bytes, native pages and protobuf-body bytes, selected/certified/
sealed splits, original rows and projection batches/replays. Protobuf and REST
counts exclude network framing. Read them alongside both first-page and
complete cursor latency from the PostgreSQL client.

### Restricting a Quickwit scan to occurrence IDs

For a query such as the following, PostgreSQL can intersect the necessary
terms with witnessed split ID ranges and restrict the local coverage-gap scan
to the same signed interval.

```sql
SELECT occurrence_id FROM logs
WHERE wc_match(message, '*timeout*', 'raw')
  AND occurrence_id BETWEEN -319 AND 0
ORDER BY occurrence_id;
```

The native publisher records the smallest and largest ID it actually observes
for each immutable split during the complete ownership audit. Each receipt
binds its bounds to the generation, source digest, field, split identity,
footer offsets and document count. Missing, duplicate or stale receipts leave
that split eligible. A range intersecting a split can contain unrelated IDs,
so PostgreSQL keeps the original comparison and exact message predicate on
every returned row.

Constant comparisons with PostgreSQL's built-in integer `=`, `<`, `<=`, `>`
and `>=` operators qualify in either operand order. The planner intersects
conjuncts and handles both signed bigint endpoints. With a generic parameter
or user-defined operator PostgreSQL evaluates the qual locally. `EXPLAIN`
shows the recognized lower and upper bounds. `EXPLAIN ANALYZE` also shows how
many native splits were selected from the sealed inventory.
