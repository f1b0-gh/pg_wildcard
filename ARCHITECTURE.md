<!-- SPDX-License-Identifier: Apache-2.0 -->
# How pg_wildcard finds a match

The same Rust matcher serves PostgreSQL and standalone applications. An index
can rule out work only when it covers the data being searched. The matcher
checks the surviving values using the requested pattern and view.

## Where the code runs

PostgreSQL and Rust applications call the library in process. The PostgreSQL
extension owns the database connections used by its foreign data wrappers.

```mermaid
flowchart TD
    accTitle: Search entry points and storage
    accDescr: SQL reaches the extension, which calls libwildcard and can contact Quickwit or Antalya. Rust callers use libwildcard directly. The optional lake reader uses Puffin and Parquet.
    SQL["SQL client"] -->|SQL| PG["pg_wildcard in PostgreSQL"]
    PG -->|REST or gRPC| QW["Quickwit"]
    PG -->|HTTP and Arrow| CH["ClickHouse via Antalya"]
    PG -->|Rust calls| Lib["libwildcard"]
    Rust["Rust application or wc-lake"] -->|Rust calls| Lib
    Lib --> Core["Matcher and trigram planner"]
    Lib -->|Optional lake reader| Files["Puffin and Parquet"]
```

In the 0.2.4 source tree the [extension](pg_wildcard/Cargo.toml) defaults to
PostgreSQL 19 with Quickwit REST and native LeafSearch support. A table uses
compact REST unless configured otherwise. The [Rust library](libwildcard/Cargo.toml)
defaults to the Quickwit planner. It has its own workspace and can build with
only the matcher. See [build profiles](docs/build.md) for backend selection.

| What changes | Start here |
|---|---|
| Wildcards, LIKE, RE2, views and indicator normalization | [Canonical matching code](libwildcard/crates/libwildcard-core/src/core/) |
| SQL functions, PostgreSQL planner support and local execution | [Extension entry points](pg_wildcard/src/lib.rs) and [planner rewrites](pg_wildcard/src/support.rs) |
| Quickwit candidate selection, split coverage and transport | [Planner](libwildcard/crates/libwildcard-quickwit/src/), [foreign scan](pg_wildcard/src/quickwit.rs) and [native client](crates/wildcard-quickwit-client/) |
| ClickHouse predicates and Arrow results | [SQL generator](libwildcard/crates/libwildcard-antalya/src/antalya/) and [Antalya wrapper](pg_wildcard/src/fdw.rs) |
| Parquet reads, index construction and file coverage | [Lake reader](libwildcard/src/lake/), [Puffin codecs](libwildcard/src/puffin/) and [wc-lake](libwildcard/src/bin/wc-lake/) |

The outer `wildcard-core`, `wildcard-ch`, `wildcard-puffin` and `wildcard-lake`
crates re-export the library for compatibility. Changes to matching semantics
belong in `libwildcard-core`.

## A Quickwit search from SQL to cursor close

For a Quickwit foreign table named `logs`, this query asks for the first eight
matching occurrence IDs in order.

```sql
SELECT occurrence_id FROM logs
WHERE wc_match(message, '*timeout*', 'raw')
ORDER BY occurrence_id
LIMIT 8;
```

PostgreSQL stores every message in `wildcard_qw.original`. A publisher calls
`wc_quickwit_seal` to audit the index against those originals and record which
rows it covers. If a message changes, a [trigger](pg_wildcard/sql/pg_wildcard--0.2.3--0.2.4.sql)
clears its coverage flag in the same transaction. That row can match the new
text before the publisher refreshes the index.

For a sealed REST scan, PostgreSQL combines Quickwit candidate IDs with
uncovered originals and verifies the remote generation before reporting success.

```mermaid
sequenceDiagram
    accTitle: One Quickwit REST scan
    accDescr: The wrapper fetches candidate IDs and reads originals under the statement snapshot. PostgreSQL rechecks matches. A changed generation fails the statement even on early close.
    participant PG as PostgreSQL executor
    participant FDW as quickwit_fdw
    participant QW as Quickwit REST
    PG->>FDW: Request rows for the raw pattern
    FDW->>QW: Check the sealed generation
    QW-->>FDW: Current index and split identity
    loop While rows are requested and candidates remain
        FDW->>QW: Request a candidate page
        QW-->>FDW: Occurrence IDs
        FDW->>FDW: Read covered hits and uncovered originals
        FDW-->>PG: Original messages and IDs
        PG->>PG: Apply the original SQL filters
    end
    PG->>FDW: Finish the scan or close early
    FDW->>QW: Drain remaining pages and check generation
    alt Same generation
        QW-->>FDW: Confirm index and split identity
        FDW-->>PG: Scan complete
    else Changed generation or failed request
        FDW-->>PG: Report a statement error
    end
```

The [scan implementation](pg_wildcard/src/quickwit.rs) reads the originals
under the [statement snapshot](pg_wildcard/src/quickwit/projection.rs).
Without an eligible constant pattern or a visible seal, it can read the
visible originals locally. Once a remote scan relies on a seal, a changed
generation invalidates its results. This is why time to eight hits can be
shorter than time to complete `LIMIT 8`. The [live Quickwit test](tests/fdw/quickwit.py)
exercises updates, generic plans, concurrent changes and late cursor errors.

## What other search paths can skip

| Path | How it reduces the search | Correctness check |
|---|---|---|
| Local PostgreSQL | Eligible constant raw `wc_match` and `wc_like` calls become `LIKE`, allowing a local `pg_trgm` index. | PostgreSQL evaluates the equivalent predicate. Transformed views keep the original matcher. |
| Antalya | `wildcard_fdw` sends supported filters and required columns to ClickHouse and reads Arrow batches. | PostgreSQL rechecks every scan condition. The wrapper waits for terminal confirmation. |
| Lake | Trigram postings in a separate Puffin file can exclude covered Parquet files or row groups. | Uncovered files stay eligible. The reader checks the snapshot and file identities before trusting indexed exclusions. |

For example, the old reversed-domain transform could read the inner host in
`evil.com/r?u=https://google.com`. Its postings cannot exclude a match for
`evil.com` under the corrected transform. The [index regression test](libwildcard/src/puffin/ngram.rs)
checks that both old and rebuilt indexes retain the file. See the
[domain migration guide](docs/semantics.md#upgrading-domain-searches-in-the-024-checkout)
before switching materialized columns.

## Further reading

- [Storage layout and decoder limits](docs/architecture.md) covers index construction and memory budgets.
- [Foreign tables](docs/fdw.md) explains option validation, prepared statements and the two scan protocols.
- [Lake indexing](docs/lake.md) describes snapshot, file and row-group coverage.
- [Testing](docs/testing.md) explains ClickHouse differential tests and PostgreSQL qualification.
