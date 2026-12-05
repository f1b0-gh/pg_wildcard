<!-- SPDX-License-Identifier: Apache-2.0 -->
# Consumer integration

The 0.2.4 source workspace selects the Quickwit planner by default.

```toml
[dependencies]
libwildcard = { path = "path/to/libwildcard" }
```

Use `libwildcard::hot::plan_raw_wildcard` to obtain the candidate predicate and an exact matcher. The `quickwit` feature links the shared core and the Quickwit planner. The `antalya` feature links the shared core and the Antalya SQL generator. Each builds independently of the database clients. For Antalya alone, set `default-features = false, features = ["antalya"]`. For the matcher alone, set `default-features = false`.

```rust
# #[cfg(feature = "quickwit")]
# fn example() -> Result<(), Box<dyn std::error::Error>> {
use libwildcard::hot::{Backend, Candidate, plan_raw_wildcard};
let frequencies = std::collections::BTreeMap::new();
let plan = plan_raw_wildcard(Backend::QuickwitGrams(&frequencies), "*timeout*")?;
if let Candidate::QuickwitQuery(query) = plan.candidate {
    assert!(query.get("bool").is_some());
}
assert!(plan.matcher.is_match(b"connect timeout"));
# Ok(())
# }
```

For gram indexes, publish `quickwit::index_keys` as a raw-token array and mark overflow whenever the function returns `None`. Bind the index, frequency table and original locators to the same snapshot. Exhaust the complete candidate stream, scan uncovered files and verify every original. A raw-token layout needs a separate exact overflow check. Use `Backend::QuickwitLeafGrams` with a Quickwit 0.9.1 LeafSearch client to retrieve sorted occurrence IDs from fast fields. Bind each search to the published index UID, split inventory, footer offsets and mapping. Check the exact hit count, all split successes and ordered continuation on every page. An unsupported raw predicate requests a full local scan. A failed split or cancelled request cannot produce a completed result.

### Repeated native Quickwit searches

At publication, construct `quickwit::SplitAudit` or call `SplitSummary::audit`
on independently verified original rows and their actual indexed terms. Admit
the immutable inventory with `SplitCatalog::admit`. Signed summaries from
storage need the publisher's authenticator when read back. Bind the snapshot,
scope, source field and digest, mapping UID, split ID and footer offsets.
Retain local coverage gaps and overflow IDs. An uncertified split stays eligible
and the planner widens its remote predicate when the key evidence is unavailable.

Load authorized original bytes once with `hot::native::ResidentOriginals::from_verified_rows`.
Its row count and total payload budgets apply to each resident projection. At
publication, call `NativeClient::audit_originals` to compare every signed
ID from an unfiltered search across all splits to the independent source
coverage list. A client with its own transport can stream the same check through
`ResidentOriginals::audit_coverage`. An interrupted audit leaves the projection
eligible only for an exact source scan. Reuse the seal for the same inventory. Use
`RoutedSearch::plan` with that projection, catalog and exact pattern. The default
uses split-key intersection with one remote term and grows the first 128 IDs up
to 4,096 per continuation. `PageSizes` and `SplitOptions` can override these
choices. Supply complete term frequencies and an independently calibrated
`CandidateCutoff` to enable routing for broad queries. The source branch can
scan the projection or the caller can use its snapshot-bound Ursus search.
A generation mismatch falls back to the admitted originals.

For an analyst-supplied signed occurrence-ID interval, pass
`OccurrenceRange::new(lo, hi)` to `RoutedSearch::plan_scoped` or
`LeafSearch::new_scoped` after checking that the constructor returned a range.
The endpoints are inclusive. `NativeClient::audit_originals` records split
ownership from witnessed hits. Publishers with their own transport can use
`CoverageAudit::published_in(split_id, id)` for that same observation. A
split with unknown bounds stays eligible. Boundary splits can return extra
candidates, which advance the verified remote total and are filtered locally.
The same interval constrains the exact source, overflow and uncovered rows.

The separate `wildcard-quickwit-client` crate accepts a caller-authenticated
channel and pinned index metadata. Its async `NativeClient::search_routed` takes
a deadline and a batch consumer. On the Quickwit branch it checks every
attempted split, signed ID, hit count and continuation and merges local rows in
occurrence order. Returning `ControlFlow::Break(())` interrupts the search.
Only a successful completion receipt establishes that every match was returned.
For first-page-sensitive consumers, `NativeClient::set_first_page_policy`
accepts `FirstPagePolicy::Overlap`. While the initial RPC is pending, the
client can verify up to 4,096 of the earliest authorized originals. If it finds
eight matches first, it delivers them provisionally, then checks them against
the exhaustive stream and delivers each occurrence once. The default
`RemoteOnly` avoids this extra scan.
[Client and exercised service protocol](https://github.com/f1b0-gh/pg_wildcard/tree/main/crates/wildcard-quickwit-client)

Use `quickwit,lake` or `antalya,lake` for backend-independent Parquet reads and
`puffin` for codecs. The historical `cold` feature includes the Antalya lake
SQL helpers and the CLI. Rust 1.99.1 is pinned and the lockfile resolves
Arrow/Parquet to 59.3.3.

| Compatibility import | Canonical import |
|---|---|
| `wildcard_core::` | `libwildcard::core::` |
| `wildcard_ch::` | `libwildcard::antalya::` |
| `wildcard_puffin::` | `libwildcard::puffin::` |
| `wildcard_lake::` | `libwildcard::lake::` |

The compatibility crates are re-exports, not independent implementations or
publication targets. Use one canonical package path per Cargo graph to preserve
public type identity. `puffin::codec` is the format module; `puffin::puffin` remains
an alias. Binary formats retain explicit versions and compatibility fixtures.

SQL helpers return text for the consumer to execute. They do not create a client,
runtime or authorization boundary. Use the execution client's limits, cancellation
and completion checks. Keep identifier/literal quoting, exact predicates and
current index bindings when composing generated SQL.

For changing lake inventories, prefer `antalya::lake_query_with_coverage` over an
explicit candidate allowlist. Unknown files must remain searchable. The caller
must establish immutable file identity, trusted index bindings and current
snapshot coverage; a sidecar alone does not establish any of these.

The PostgreSQL adapter lives in the parent pg_wildcard repository. It is not a
dependency of this package. Validate the adapter and actual engine separately
when integrating a library change.

## Sweep row gates

Sweeps retain constant exact checks and batch by escaped SQL bytes and estimated
parsed AST size. When every indicator uses the same view and bounded supported
AND plans, the planner can add up to three shared required trigrams as an
ordinary `WHERE` condition. This can reject rows before constructing indicator
arrays when the engine pushes the filter down. It does not change query count.
If a plan is unsupported, no shared gram exists, the remaining budget is too
small, or the value expression is trusted custom SQL or an unqualified generated
alias (`view`, `indicator_id`, `wc_hit`), the optional gate is omitted. Existing
filters stay parenthesized and every per-indicator exact check remains.

## Opt-in byte-index dispatch

`antalya::sweep_byte_dispatch` generates a single source query for a bounded set
of raw-view rules. It groups rule positions by required byte fragments, selects
candidate positions with byte substring searches, and applies exact `match()` to
those positions. Duplicate IDs and source rows retain their multiplicity. This
is independent of the regex engine and does not change the default sweep API.
The opt-in result uses `ByteDispatchSweepPlan` and `ByteDispatchStrategy`; the
original `SweepPlan` and exhaustive `SweepStrategy` remain unchanged.

Selected source values retain their order and multiplicity, including repeated
columns. Generated hit columns always end the result as `indicator_id` and `view`.
If selected source names collide with those labels, their result names are
qualified by a generated source relation. Distinct qualified source identifiers
sharing a final component retain their full identifier as the source column
label. Inspect response metadata for those source names; do not treat a source
`indicator_id` or `view` as the generated match. These projections use an extra
scope boundary, charged to the SQL/AST budget.

The current limits are 2,000 rules, 255 groups, 64 rules per group, and at most
256 unassigned rules or 25% of the input. Other views, insufficient coverage and
SQL/AST budget exhaustion return the existing constant-candidate plan with an
explicit fallback reason. A rule with no required fragment is still checked
exactly and disables the optional source index gate.

The source gate requires up to three proven fragments for each rule, with OR
between rules. This avoids admitting a row merely because it shares one common
fragment, such as digits in a benign URL. Long values bypass this gate. If the
conjunctions exceed the SQL or parsed-AST budget, the planner widens to one
fragment per rule before considering dense fallback. `gate_strategy` reports
`RequiredFragments`, `SingleFragmentBudget` or `Disabled`; `index_gate` only says
whether a source gate was emitted, not whether the engine used an index.

`byte_gram_index_ddl(table, index, column)` emits an explicit fragment-array text
index for the matching raw column. Existing parts require `MATERIALIZE INDEX`.
The expression extracts six-character windows from hex-encoded bytes, preserving
byte fragments even for invalid UTF-8. Windows crossing a half-byte boundary
only add candidates; exact regex checks remove them. This avoids copying the
source string per trigram inside an array lambda.
Index extraction stops at 8,192 bytes; longer values carry an overflow token and
remain candidates even when a match lies beyond that prefix. The gate has scalar
semantics with or without the index. Check physical index use and engine-version
compatibility separately. The source value is preserved.

This is an opt-in layout for admitted wildcard fields. Measure initial indexing,
sustained ingestion, storage and query latency against the alternative indexed
system on the same corpus and rules. An unindexed ClickHouse baseline measures
added overhead, not competitiveness with Elasticsearch's wildcard index.
Extraction bounds do not bound total query memory or promise a speedup. Optional
`GramFileCounts` only rank already-proven required fragments.

## Opt-in selective staging

`antalya::staged_literal_sweep` generates a candidate SELECT and at most eight
250-rule exact queries over a caller-named staging table. This API is available
since 0.2.2. It adds no client,
runtime or thread dependency and leaves existing sweep defaults unchanged.

Admission is deliberately narrow: at most 2,000 raw-view regexes representing
printable ASCII literals of 3–64 bytes, with unqualified source columns. A shared
literal prefix or positional character mask is a necessary condition, not an
exact match. Other views, anchors, case folding and unsupported shapes return
`None`; the caller must retain the complete ordinary sweep. Invalid identifiers,
regexes and query budgets can return errors. Source filters remain trusted SQL.

The caller materializes the complete candidate SELECT without deduplication or
truncation. Each batch still performs exact per-rule checks, preserving duplicate
rules, duplicate source rows and projection order. The staged queries omit the
source byte-index predicate: a Memory table has no corresponding index, and
evaluating that predicate again can dominate the useful matching work. The
candidate gate and exact checks make this omission sound.

Use `StagingBudget::allows` with explicit row, raw-value-byte and selectivity
limits over the same immutable source snapshot. Refusal means running the
complete existing sweep. Count before acquisition when possible; checking only
after CREATE has already paid the materialization cost. These counts do not
bound RSS, metadata, projected columns or worker memory. Enforce engine/process
limits during acquisition and execution, cap aggregate concurrency, and own a
unique staging name. On success, failure or cancellation, cancel and join workers
before dropping their table. Mutable sources require a consistent snapshot;
the library cannot supply one.

This is a measured opt-in execution technique, not an automatic PostgreSQL FDW
optimization. A low-selectivity gate can make staging slower. The maintained
[benchmark runner](../tests/benchmarks/README.md#selective-staging-and-bounded-parallelism)
includes acquisition, admission, exact checks and cleanup in its clock.

## Watchlist needle selection

`antalya::watchlist_needles(pattern, view)` selects up to three necessary ASCII
interior trigrams from a bounded pure-AND regex plan. Fixed ranking penalizes
punctuation and common URL grams and favors digits and rare letters. Unsupported
plans produce no needles. `watchlist_insert_sql` stores the needles with their
source regex and view; use this helper or leave derived metadata empty.
`watchlist_mv` filters the original indicator indices after each of the three
scalar substring checks, then applies the exact regex to surviving indices.
Empty slots and stale regex/view bindings safely widen matching. These stages
avoid a nested array of needles and do not depend on AND short-circuit evaluation.
They preserve index positions into the bound ID, regex and needle arrays.

`antalya::watchlist_plan` adds explicit `WatchlistStrategy` selection and returns
the materialized-view SQL, selected strategy, fallback reason and extraction
bounds. `StagedNeedles` is the default and keeps the existing SQL. The opt-in
`RuleAnchorJoin` currently requires exactly `[View::Raw]`; other view sets use
staged needles with `RequiresSingleRawView`. Empty or duplicate view lists are
errors. The existing `watchlist_mv` entry point is unchanged.
The returned strategy describes generated DDL; `IF NOT EXISTS` does not change
the definition of a materialized view that already exists.

The join routes each source row's distinct byte trigrams to one required anchor
per active rule, then checks its bound needles and exact regex. Values over 256
bytes and rules without a usable anchor use fallback join keys. Extraction is
bounded to 255 source keys per row independently of short-circuit settings.
That cap does **not** bound the number of joined rules or total query memory:
unselective watchlists still require engine memory/time limits and measurement.
Only the first three needles participate, with the same regex/view bindings as
the staged strategy. Source duplicates and different IDs sharing a pattern are
preserved. Rule updates affect subsequent inserts, not historical hits.

Qualified projections and materialized raw-column mappings remain supported.
Internal names avoid referenced identifiers; exhaustion of the bounded alias
namespace returns staged SQL with `InternalAliasConflict`. This indexes rules
within each inserted block, not stored documents; it makes no physical file or
granule-skipping claim. Callers still enforce wildcard-field eligibility.

For corpus-aware ranking, pass `Some(&counts)` to
`watchlist_needles_with_frequencies` or `watchlist_insert_sql_with_frequencies`.
`GramFileCounts` is a `BTreeMap<core::grams::GramKey, u64>` of observed distinct-file
counts. Keys include the view. Lower known counts rank first, unknown counts rank
after known counts, and fixed ranking breaks ties. Missing entries never imply
zero. Statistics affect selection only: stale counts can hurt performance but
cannot make an optional gram required or suppress an exact match.

`wc-lake export-pg` also writes `gram-frequencies.csv` (header
`gram_key,file_count`) and `gram-frequencies.json`. The latter identifies the
format, complete path inventory coverage ID, column, snapshot, views, counts and
source Puffin properties. Counts are posting lengths, so repeated occurrences in
a file count once; values skipped by indexing limits are omitted. The metadata
reports files with unindexed values and explicitly marks missing counts unknown.
Applications should validate this provenance against the intended corpus before
loading the CSV into `GramFileCounts`. These statistics never authorize file
pruning. Library callers can emit the same files with
`lake::export_gram_frequencies` without changing the Puffin format.

### Concurrency, memory and errors

The planner is synchronous Rust SQL generation; it creates no threads and calls
no PostgreSQL APIs. Its public result is `Result<Option<StagedLiteralPlan>,
ChError>`: typed errors describe invalid inputs or exceeded query budgets,
while `None` requests the complete existing fallback. The staging and dispatch
modules contain no `unwrap()`, `expect()` or explicit panic. Domain errors retain
their typed causes through `thiserror` and `?`.

Planning bounds rules, literal lengths and generated SQL/AST size, and reserves
collections from known sizes. These bounds do not imply a process-wide memory
cap. The benchmark executor allows at most four active or queued batch tasks,
splits the engine query-memory allowance between workers, bounds returned pairs,
and cancels and joins workers before cleanup on errors. Its 64 MiB admission
limit counts raw values only; projected columns, allocator overhead, result
buffers and engine working memory need separate limits. Callers implementing
the recipe must preserve these resource and lifetime contracts.

Test assertions and deterministic fixture generators may use `unwrap()`;
benchmark helpers also render errors as strings. Those conveniences are not the
production planner's error contract.
