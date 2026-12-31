# PostgreSQL search

Database clients need to submit patterns and indicators through SQL. The extension exposes PostgreSQL entry points and hands the search to matching or backend-specific code.

## State and failures

PostgreSQL owns the session and database state. The configured backend owns remote reads. Handle errors from either side before treating the returned rows as a complete result.

[Implementation](src/lib.rs) · [Package manifest](Cargo.toml)
