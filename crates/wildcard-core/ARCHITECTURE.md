# wildcard-core

Search backends need to agree on wildcard semantics. The core plans patterns and provides portable verification for candidate matches.

## State and failures

The backend owns the data and chooses how to find candidates. A candidate still needs verification against the pattern. Unsafe pruning can drop real matches.

[Entry point](src/lib.rs)
