# wildcard-fuzz

Unexpected input can reveal faults in wildcard planning and decoding. The fuzz harness exercises selected paths with generated cases.

## State and failures

The harness owns the corpus and crash artifacts. Save the input, target and compiler version to reproduce a fault before converting it into a regression test.

[Entry point](fuzz_targets/identity_codec.rs)
