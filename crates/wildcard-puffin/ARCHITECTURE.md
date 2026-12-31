# wildcard-puffin

Lake writers and readers need to exchange the same n-gram index. This library encodes and decodes index blobs in Iceberg Puffin files.

## State and failures

The caller associates each blob with its data. Reject unsupported formats before interpreting index entries. A decoding failure leaves the corresponding data unclassified.

[Entry point](src/lib.rs)
