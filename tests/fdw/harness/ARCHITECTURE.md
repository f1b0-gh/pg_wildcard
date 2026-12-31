# wildcard-fdw-transport-tests

The foreign data wrapper must decode remote values consistently. This harness tests the production transport and decoder by including their source directly.

## State and failures

The test driver owns the fixtures. A transport or value error identifies a failed case. The production implementation remains the single source for the code under test.

[Entry point](src/lib.rs)
