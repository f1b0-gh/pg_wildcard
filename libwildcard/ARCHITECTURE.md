# Wildcard search

A caller needs exact results over data that can live in different search systems. The library selects the configured backend and coordinates search using the supplied pattern and index.

## State and failures

The caller owns backend access and chooses the data to query. A backend failure leaves search incomplete, so the caller must distinguish it from an empty match set.

[Implementation](src/lib.rs) · [Package manifest](Cargo.toml)
