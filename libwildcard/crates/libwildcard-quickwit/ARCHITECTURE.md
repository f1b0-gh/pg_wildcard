# Quickwit candidate selection

Quickwit can narrow a search before the application examines individual values. The planner uses the supplied split information and pattern to select candidate work.

## State and failures

The host owns the split data and verifies exact matches. Missing information must leave possible matches eligible or fail the search.

[Implementation](src/lib.rs) · [Package manifest](Cargo.toml)
