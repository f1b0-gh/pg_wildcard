# SQL generation

To search data in Antalya, the adapter translates a wildcard search into SQL suitable for the ClickHouse backend.

## State and failures

The caller owns the connection, submits the statement and handles query errors. The generated statement alone says nothing about which rows the server returned.

[Implementation](src/lib.rs) · [Package manifest](Cargo.toml)
