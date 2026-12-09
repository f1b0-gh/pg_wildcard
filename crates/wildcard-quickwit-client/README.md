# wildcard-quickwit-client

This component belongs to the 0.2.4 development workspace. Build it from this checkout. The [published 0.2.3 packages](https://github.com/f1b0-gh/pg_wildcard/tree/v0.2.3) contain the matcher and PostgreSQL extension.

This optional async client runs a libwildcard search against a pinned Quickwit
0.9.1 searcher over gRPC. Depend on this package in the network-facing consumer.
The core matcher, both backend planners and the PostgreSQL extension build
independently of the native client.

Supply a trusted channel, the authenticated index metadata and an immutable
source generation. At publication, call `NativeClient::audit_originals` on the
independently enumerated covered originals and the authenticated split catalog.
It compares every indexed ID across all splits, in signed order. Reuse that seal
for the same immutable inventory. Build a `libwildcard::hot::native::LeafSearch` from the
admitted split catalog and original projection. Pass it to `NativeClient::search`
with a deadline and a batch consumer. Treat every batch as provisional until
the call returns a completion receipt. Dropping the future cancels the caller's
wait. Scope channels, credentials, snapshots and original values to the caller's
authorization before executing the search. `NativeClient::search_routed` also
drives the exact source fallback selected by `RoutedSearch::plan`.

The default first page uses the remote cursor. For latency-sensitive consumers
with resident originals, opt in with
`client.set_first_page_policy(FirstPagePolicy::Overlap)`. The client races the
first RPC with an exact scan of the earliest 4,096 authorized originals. The
probe stops after eight matches or 4 MiB of values, and abandons the early page
if a single value exceeds 64 KiB. It yields between bounded chunks on the calling
task. When the source wins, the visitor receives the first eight immediately.
Completion requires the ordinary exhaustive stream to reproduce those eight
in order, and the visitor receives each match once. A missing witness, remote
failure, expired deadline or interrupted visitor prevents a completion receipt.
The additional local verification consumes CPU and can affect completion latency.

The protocol version and source attribution appear in [NOTICE](NOTICE).

Use `RoutedSearch::plan_scoped` for an explicit signed occurrence-ID interval.
The seal records observed split bounds and keeps splits with unknown bounds
eligible. For latency-sensitive first pages, `FirstPagePolicy::Overlap` races
the initial RPC against bounded verification of the earliest authorized
originals. The client reconciles early IDs before issuing a completion receipt.

## Verification

Run the live regression against a disposable Quickwit 0.9.1 deployment with
writable storage. The runner creates a private index, audits all stored terms
and removes that index after the test. The regression checks three real
splits, signed IDs, growable continuation, a coverage gap, overflow, zero
eligible splits, source parity and interruption. Set `WC_NATIVE_OVERLAP_RECEIPT`
to a JSON output path to run the paired first-page comparison, including the
signed range, gap, overflow, cancellation and deadline controls.

```sh
cargo test --locked -p wildcard-quickwit-client
python3 crates/wildcard-quickwit-client/tests/live.py --rest http://localhost:7280 --grpc http://localhost:7281
```
