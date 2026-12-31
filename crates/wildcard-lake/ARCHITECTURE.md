# wildcard-lake

A lake search can skip files when an index excludes a pattern. This adapter builds Puffin n-gram indexes and plans pruning for Iceberg or Parquet inputs.

## State and failures

The caller owns snapshot selection. An index belongs to the data it describes. A missing or incompatible index cannot justify excluding a file.

[Entry point](src/lib.rs)
