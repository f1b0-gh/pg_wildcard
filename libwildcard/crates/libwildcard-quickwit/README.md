# libwildcard-quickwit

The `quickwit` feature on the `libwildcard` facade supplies a candidate backend for raw, case-sensitive wildcard searches. This crate generates byte-preserving publication keys, selects immutable Quickwit splits and builds REST and Quickwit 0.9.1 native leaf predicates. The caller supplies storage, transport and original-value verification.

## Publishing an auditable index

Populate `keys` as a raw-token string array and `overflow` as a boolean. `index_keys` emits hex byte trigrams and anchored prefixes of three through eight bytes. Set `overflow=true` when `index_keys` returns `None` for an original over 255 bytes. Storing an empty key array for such a row allows a fully audited generation to use a bare term query and recheck its overflow IDs locally.

Pin the source snapshot, field, visibility, index incarnation, mapping and the complete split inventory. Use an independently established, strictly occurrence-ID-ordered projection of the originals assigned to each immutable split. Audit these against the stored documents or verified publisher inputs for that same split. The publisher must establish that occurrence IDs are globally unique, the indexed fields use the specified raw mapping, and that each visible source row is either correctly assigned or available to the gap scan.

```rust
use libwildcard_quickwit::{Generation, PublishedRow, Split, SplitCatalog, SplitOptions,
    SplitSummary, index_keys};
use std::collections::BTreeMap;

let generation = Generation {
    snapshot: "s42".into(),
    source_digest: [7; 32], // Obtain from the authoritative source inventory.
    source_field: "hostname".into(),
    index_uid: "hot-hosts:01".into(),
    mapping_uid: "raw-grams-v1".into(),
};
let split = Split {
    id: "split-a".into(),
    footer_start: 100,
    footer_end: 200,
    documents: 1,
    delete_opstamp: 0,
};
let original = b"vpn-west";
let published = PublishedRow {
    id: 23,
    overflow: false,
    keys: index_keys(original).unwrap(),
};
let summary = SplitSummary::audit(&generation, &split, [(23, original.as_slice())], [published])?;
let catalog = SplitCatalog::admit(generation, vec![split], [summary])?;
let plan = catalog.select(b"vpn-*", &BTreeMap::new(), SplitOptions::default())?;
assert_eq!(plan.splits[0].id, "split-a");
assert_eq!(plan.leaf_query["type"], "term");
assert!(catalog.select(b"*timeout*", &BTreeMap::new(), SplitOptions::default())?.splits.is_empty());

This component belongs to the 0.2.4 development workspace. Build it from this checkout. The [published 0.2.3 packages](https://github.com/f1b0-gh/pg_wildcard/tree/v0.2.3) contain the matcher and PostgreSQL extension.
# Ok::<(), Box<dyn std::error::Error>>(())
```

For globally interleaved source pages, hold one `SplitAudit` per open split and call `push` on its next occurrence. Monitor `terms` and `overflow_count` across active builders to cap publication memory. `finish` checks the split document count. Any rejected row invalidates the builder.

Persist `SplitSummary::encode()` with a detached signature, MAC or authenticated manifest digest. `from_authenticated` calls the host verifier on the entire bounded payload before decoding. Obtain its verification key or expected digest through a trusted channel scoped to the authorized publisher, tenant and index. That publisher must have performed the same audit. A checksum supplied alongside an untrusted object cannot establish its origin. Bind snapshot visibility, tenant, table and source identity in the authoritative source inventory digest. Compare the resulting `Generation` with that authoritative binding on every reuse.

## Choosing splits and candidates

Admit a catalog once per sealed generation. Rebuild it on publication, compaction, snapshot or mapping change. An invalid live inventory, including a nonzero delete opstamp, requires a verified source fallback. Omit a failed summary from admission. Missing or stale summaries keep the affected splits eligible. If any live split lacks a certificate, the plan sends a match-all predicate to retained splits, including known overflow splits. This preserves a match even when an uncertified row has missing keys.

By default, the split mask intersects every required literal byte trigram and the longest available anchored prefix. A query with no required term retains all splits. The remote predicate prefers one anchored prefix or the least frequent mandatory gram, and `PredicateTerms::Intersection` conjoins up to 32 necessary terms. `SplitSkipping::None` and `SplitSkipping::One` provide comparison profiles. A complete split mask is independent of the remote predicate's clause limit.

Use `SplitPlan::splits` only with a transport that can enforce the exact split inventory. The public REST predicate alone searches the entire index. Recheck all selected remote IDs, every `local_overflow` ID, and every uncovered source row with libwildcard on pinned original values. An empty split selection eliminates a remote request. It can still leave local work. Remote and local overflow streams remain disjoint, including for legacy overflow rows that retained ordinary keys. When `expected_remote_hits` is present, require the backend’s exact hit count to agree before accepting any page. Only report successful completion after verifying complete pages, source coverage and generation stability. A missing source locator, failed split or interrupted pagination requires retry, explicit failure or a complete exact fallback.

For routing, `candidate_upper_bound` combines the published frequency of the actual default remote term with the count of overflow and uncovered rows. For an anchored query this can be greater than the frequency of a required substring gram. `candidate_upper_bound_for` uses the requested remote predicate shape, taking the least document frequency among the clauses actually sent for an intersection. `certified_overflow_count` returns a count only for a fully certified inventory. Use the complete source row count as the conservative predictor if the histogram or coverage is incomplete. Timing admission and accounting for its stored bytes across repeated queries lets a host compare this path against its native scan.

Each canonical summary accepts up to 4 MiB, 150,000 distinct terms, 65,536 overflow IDs, 10 million audited documents and identity strings of up to 1 KiB. Admission accepts up to 65,536 live splits, two million term-to-split entries and one million overflow IDs. An over-budget summary cannot exclude a split. The per-query intersection visits at most the admitted term-to-split entries. Pattern length uses the shared libwildcard parser limit.
