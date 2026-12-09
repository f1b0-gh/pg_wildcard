<!-- SPDX-License-Identifier: Apache-2.0 -->
# Build and installation

## Requirements

| Component | Requirement |
|---|---|
| Rust | 1.99.1, pinned in both workspaces |
| Arrow / Parquet | 59.3.3 in the retained lockfiles |
| PostgreSQL extension | PostgreSQL 18.6 or 19.0, pgrx 0.19.4, C compiler, Clang/libclang, ICU and server headers |
| Remote FDW transport | Antalya uses `antalya-rs` 0.1.1 with Arrow 59.3.3. The Quickwit-only profile uses HTTP with rustls. |
| Python integration tests | Python 3.12 and the dependencies in the [testing guide](testing.md) |

The matching library has no PostgreSQL or network-client dependency. Compression
features build native dependencies, so an appropriate C build toolchain is needed
for all-feature builds. Docker is needed only for tests using disposable servers.

## Standalone library and CLI

From the repository root:

```sh
cargo test --locked --manifest-path libwildcard/Cargo.toml
cargo test --locked --manifest-path libwildcard/Cargo.toml --workspace --all-features
cargo build --locked --manifest-path libwildcard/Cargo.toml --no-default-features --features cold --bin wc-lake
cargo package --registry crates-io --locked --manifest-path libwildcard/Cargo.toml --workspace --all-features
```

The standalone workspace builds the facade, shared core and two optional
backend crates into `libwildcard/target`. Quickwit is the default. Use
`--no-default-features --features antalya` for Antalya alone or
`--no-default-features` for the matcher alone. Add `lake` to either selection for Parquet hydration or
`puffin` for the index codecs. The earlier `hot` alias selects Antalya, and
`cold` also supplies its lake SQL helpers and the historical `wc-lake` CLI.
The optional `wildcard-quickwit-client` package is a sibling in the outer
workspace and owns the Quickwit 0.9.1 gRPC transport. The facade and each
backend planner build without PostgreSQL, HTTP or gRPC.
[Consumer integration](../libwildcard/INTEGRATION.md)

```sh
cargo build --locked --manifest-path libwildcard/Cargo.toml --no-default-features --features quickwit,lake
cargo build --locked --manifest-path libwildcard/Cargo.toml --no-default-features --features antalya,lake
cargo build --locked -p wildcard-quickwit-client
python3 tools/check_backend_profiles.py
```

The [Nickel hot-search profile](../config/hot-search.ncl) accepts the backend,
index, RustFS or other S3 endpoint, region, bucket and addressing mode.
Quickwit 0.9.1 reads node and index configuration schema version 0.8.
Export node and index configurations separately. Supply storage credentials
through the engine environment. Export `postgres` for the wrapper and
connection options. Supply the published generation on the Quickwit foreign
table when creating it.

```sh
nickel export config/hot-search.ncl --field selected.node -- 'endpoint="http://rustfs:9000"'
nickel export config/hot-search.ncl --field selected.index
nickel export config/hot-search.ncl --field selected -- "backend='Antalya"
nickel export config/hot-search.ncl --field postgres -- 'quickwit_url="https://search.internal"'
```

The default PG19 build includes the Quickwit 0.9.1 native client. Nickel exports
the REST and gRPC endpoints, sets the table transport to `leaf`, and stores the
original message and candidate keys for the projection audit. Publish those
keys and the overflow flag, then seal the generation before querying the index.
For the compact REST profile, set `pg_transport='Compact`. Its raw mapping can
enable candidate keys with `pg_projection_audit=true`. Keep that explicit
transport when regenerating configuration for an existing compact index.

The optional `quickwit_indexing` fields configure the publication interval,
target split size in documents, and merge policy. Omitting the fields inherits
the engine defaults. Quickwit 0.9.1 uses 60 seconds, 10,000,000 documents, and
`stable_log` with a merge factor of 10, maximum factor of 12, minimum level of
100,000 documents, and a 48-hour maturation period. A shorter interval makes
small batches searchable sooner. The split target can trigger earlier commits
as data arrives. A single ingestion batch can exceed the target.

The four-way merge used in the compaction experiment can be exported as follows.

```sh
nickel export config/hot-search.ncl --field selected.index -- \
  quickwit_indexing.commit_timeout_secs=300 \
  quickwit_indexing.split_num_docs_target=10000000 \
  'quickwit_indexing.merge_policy.type="stable_log"' \
  quickwit_indexing.merge_policy.min_level_num_docs=100000 \
  quickwit_indexing.merge_policy.merge_factor=4 \
  quickwit_indexing.merge_policy.max_merge_factor=4
```

To hold a fixed layout for measurement, set
`'quickwit_indexing.merge_policy.type="no_merge"'` and omit the merge tuning
fields. A forced ingest commit explicitly publishes its batch. When using
`stable_log`, re-audit the replacement split inventory before reusing a sealed
generation. The HTTP compact and native PostgreSQL settings are independent
of these indexing options.

## Crates.io packages

This checkout targets 0.2.4. The workspace packaging command verifies the
facade and its three version-matched dependencies together. A 0.2.4 release
publishes the shared core first, then the two independent backend planners,
the facade, the optional native Quickwit client, and finally the extension. The PostgreSQL Antalya profile uses `antalya-rs 0.1.1`.

The extension is installed with cargo-pgrx from its extracted source package,
not with `cargo install pg_wildcard`. It includes its control file, test fixtures,
license and notices. Run the PostgreSQL build commands below from the extracted
package directory, omitting `-p pg_wildcard`. For the published 0.2.3 archive,
add `--no-default-features --features pg19` to the PostgreSQL 19 install command.
That archive defaults to `pg18`. PostgreSQL headers and the matching
`pg_config` are still required; crates.io does not distribute a prebuilt extension.

## PostgreSQL workspace

The workspace uses the Apache-2.0 [`antalya-rs` 0.1.1](https://crates.io/crates/antalya-rs/0.1.1)
release from crates.io, pinned as `=0.1.1` with TLS enabled. The transport and FDW
test workspaces use the same release. Cargo downloads the client; no sibling
checkout is needed. Commit all three consumer lockfiles when updating the
client, and qualify its API and Arrow compatibility with the transport tests.

Install the pinned pgrx CLI, then select your PostgreSQL 19.0 installation:

```sh
cargo install --registry crates-io cargo-pgrx --version 0.19.4 --locked
export PGRX_PG_CONFIG_PATH=/path/to/postgresql-19.0/bin/pg_config
"$PGRX_PG_CONFIG_PATH" --version
export PGBIN="$("$PGRX_PG_CONFIG_PATH" --bindir)"
cargo pgrx init --pg19 "$PGRX_PG_CONFIG_PATH"
cargo pgrx install -p pg_wildcard \
  --pg-config "$PGRX_PG_CONFIG_PATH" --cargo=--locked
```

The default features are `pg19,quickwit-native`. Select `--no-default-features --features pg19,quickwit` for REST alone or `pg19,antalya` with that flag for Antalya alone. For PostgreSQL 18.6, select its binaries and the desired backend explicitly.

```sh
export PGRX_PG_CONFIG_PATH=/path/to/postgresql-18.6/bin/pg_config
export PGBIN="$("$PGRX_PG_CONFIG_PATH" --bindir)"
cargo pgrx init --pg18 "$PGRX_PG_CONFIG_PATH"
cargo pgrx install -p pg_wildcard --no-default-features --features pg18,antalya \
  --pg-config "$PGRX_PG_CONFIG_PATH" --cargo=--locked
```

Check that the server and `pg_config` belong to the selected PostgreSQL version. The installation user needs
permission to write PostgreSQL's extension directories. Run PostgreSQL tests
as a non-root user. In the intended database, enable the extension explicitly:

```sql
CREATE EXTENSION pg_wildcard;
```

When replacing an installed library that serves Antalya foreign tables or SQL
functions, retain `antalya` in the build. Use `--features antalya` to enable both
backends or `--no-default-features --features pg19,antalya` for Antalya alone.
For a 0.2.0–0.2.3 installation, install the 0.2.4 library and SQL files, reconnect,
then run `ALTER EXTENSION pg_wildcard UPDATE TO '0.2.4'`. Query
`wc_backend_enabled('quickwit-native')` to check the loaded binary.

The extension also declares PostgreSQL 14–17 features for compatibility checks.
PostgreSQL 19 has paired Quickwit and Antalya SQL cursor timings. The earlier
PostgreSQL 18.6 transport benchmark used a separate workload.
[PG19 comparison](performance.md#postgresql-19) ·
[PG18.6 transport measurements](../tests/benchmarks/results/2026-11-22/fdw/README.md)
Each server major requires a separate build and test run; the presence of a
feature or CI matrix entry is not proof of a successful deployment.
The qualification matrix also exercises FDW planner-private strings on each
major, including PostgreSQL 14's older `Value` node representation and the
PostgreSQL 17 extension-catalog cache identifier.

## GitHub Actions configuration

Consumer and PostgreSQL jobs resolve the client from crates.io using the
checked-in lockfiles. Standalone library jobs need no network-client dependency. The consumer job verifies compatibility crates, JSON/Arrow
transport, the PostgreSQL-independent FDW harness and dependency licenses.
The manual PostgreSQL workflow runs extension qualification across supported
server majors. No companion repository variables or checkout token are required.

The dependency-policy check pins Antalya 0.1.1, ClickHouse 0.15.3 and Arrow/Parquet
59.3.3. Registry checksums identify the release; transport tests establish API
compatibility. Remote query authentication is configured separately.
See [tests and CI](testing.md#operations-publication-and-ci) for automatic versus
manual checks and their prerequisites.

Optional native-engine tests still use `scripts/fixture.py` from a separately
prepared [`antalya-rs` source checkout](https://github.com/f1b0-gh/antalya-rs).
That checkout supplies test tooling only; Cargo continues using the registry
release. See [FDW qualification](../tests/fdw/README.md).

## Licensing and distribution

Project source is Apache-2.0. Keep the applicable LICENSE and NOTICE files with
source and binary distributions. The development-only fuzz runtime has an NCSA
exception. Review dependency changes with the relevant
`cargo deny` configuration; exceptions are not general additions to the allow-list.

## Cargo registry selection

Cargo defaults to the `kellnr` alias for registry commands in this checkout.
Set `CARGO_REGISTRIES_KELLNR_INDEX` to your environment's Cargo index URL
(for a sparse index, include the `sparse+` prefix and the trailing slash).
The index can also be set in the operator's Cargo configuration under
`[registries.kellnr]`. Supply the token for that registry through the
runner's credentials. Public dependencies continue to resolve from crates.io.

Use `--registry crates-io` for public package checks and installs.

### Publish a private release before its public dependencies exist

Use a fresh release checkout at the approved commit. Cargo removes local paths
from packaged dependencies. For the private archives, add `registry = "kellnr"`
to these seven existing inline dependency tables, preserving their versions,
paths and features.

| Manifest | Dependency tables |
| --- | --- |
| `libwildcard/Cargo.toml` | `libwildcard-core`, `libwildcard-antalya`, `libwildcard-quickwit` |
| `libwildcard/crates/libwildcard-antalya/Cargo.toml` | `libwildcard-core` |
| `libwildcard/crates/libwildcard-quickwit/Cargo.toml` | `libwildcard-core` |
| `Cargo.toml`, under `workspace.dependencies` | `libwildcard` |
| `pg_wildcard/Cargo.toml` | `wildcard-quickwit-client` |

Review the release diff. The five manifests should contain only those seven
registry additions. Use the PostgreSQL/pgrx release environment for packaging.
Dry-run the library workspace first.

```sh
cargo publish --dry-run --locked --allow-dirty --registry kellnr \
  --manifest-path libwildcard/Cargo.toml --workspace
```

For an approved private release, repeat without `--dry-run` and verify the
four versions and archive checksums by reading Kellnr. Then dry-run the
extension workspace, publish the selected packages and verify their readback.

```sh
cargo publish --dry-run --locked --allow-dirty --registry kellnr \
  -p wildcard-quickwit-client -p pg_wildcard
```

Cargo writes the selected index URL into the normalized dependency metadata.
Record the commit, the reviewed manifest diff, the index and the six private
archive checksums. For an optional public release, start from the original clean
commit. Select `--registry crates-io` and follow the same workspace order.
Record the checksums of the public archives separately.
