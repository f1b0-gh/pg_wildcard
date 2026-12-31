# Release engineering

## Cargo registry selection

Cargo defaults to the `gitea` alias for registry commands in this checkout.
The checked-in index points to the private `ops` registry on `git.logusoperandi.org`.
Supply `CARGO_REGISTRIES_GITEA_TOKEN` as `Bearer <token>` through a secret store.
Use a package reader for builds and a separate writer for publishing.
Public dependencies continue to resolve from crates.io.

Use `--registry crates-io` for public package checks and installs.

### Publish a private release before its public dependencies exist

Use a fresh release checkout at the approved commit. Cargo removes local paths
from packaged dependencies. For the private archives, add `registry = "gitea"`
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
cargo publish --dry-run --locked --allow-dirty --registry gitea \
  --manifest-path libwildcard/Cargo.toml --workspace
```

For an approved private release, repeat without `--dry-run` and verify the
four versions and archive checksums by reading Gitea. Then dry-run the
extension workspace, publish the selected packages and verify their readback.

```sh
cargo publish --dry-run --locked --allow-dirty --registry gitea \
  -p wildcard-quickwit-client -p pg_wildcard
```

Cargo writes the selected index URL into the normalized dependency metadata.
Record the commit, the reviewed manifest diff, the index and the six private
archive checksums. For an optional public release, start from the original clean
commit. Select `--registry crates-io` and follow the same workspace order.
Record the checksums of the public archives separately.
