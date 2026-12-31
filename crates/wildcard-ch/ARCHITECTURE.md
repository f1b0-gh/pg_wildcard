# wildcard-ch

ClickHouse users need to express wildcard matching in the target schema. The translator generates SQL for predicates, indicator sweeps, views and watchlists.

## State and failures

The caller supplies schema bindings and executes the generated SQL. Resolve unsupported mappings before execution and keep the query with the schema used to generate it.

[Entry point](src/lib.rs)
