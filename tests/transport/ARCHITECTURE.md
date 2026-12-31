# wildcard-transport-format

Remote result framing needs independent checks for truncation and oversized data. This harness exercises JSON and Arrow HTTP exchanges and credential redaction.

## State and failures

The test controls the exchange and expected completion. A partial response must stay distinct from a complete empty result. Check diagnostics for leaked credentials on error paths.

[Entry point](src/lib.rs)
