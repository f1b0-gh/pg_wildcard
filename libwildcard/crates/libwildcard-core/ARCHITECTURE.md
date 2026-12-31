# Matching and candidate selection

A wildcard search needs to avoid discarding valid matches during indexing. The planner identifies grams that can narrow the candidates and the byte matcher checks the pattern.

## State and failures

The host stores the index and supplies candidate bytes. A pattern with too little fixed text needs a broader scan. The exact match determines which candidates survive.

[Implementation](src/lib.rs) · [Package manifest](Cargo.toml)
