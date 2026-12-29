# Published packages

## 0.2.4

The Rust library enables Quickwit by default. The PostgreSQL extension defaults
to PostgreSQL 19 with native Quickwit and REST. Keep `antalya` enabled when
[upgrading an existing installation](../pg_wildcard/README.md#upgrading-from-020-through-023).
Follow the [domain search migration](semantics.md#upgrading-domain-searches-in-the-024-checkout)
if you store derived domains or related indexes.

| Package | Registry record with SHA-256 |
| --- | --- |
| [pg_wildcard 0.2.4](https://crates.io/crates/pg_wildcard/0.2.4) | [Version and checksum](https://crates.io/api/v1/crates/pg_wildcard/0.2.4) |
| [libwildcard 0.2.4](https://crates.io/crates/libwildcard/0.2.4) | [Version and checksum](https://crates.io/api/v1/crates/libwildcard/0.2.4) |
| [libwildcard-core 0.2.4](https://crates.io/crates/libwildcard-core/0.2.4) | [Version and checksum](https://crates.io/api/v1/crates/libwildcard-core/0.2.4) |
| [libwildcard-quickwit 0.2.4](https://crates.io/crates/libwildcard-quickwit/0.2.4) | [Version and checksum](https://crates.io/api/v1/crates/libwildcard-quickwit/0.2.4) |
| [libwildcard-antalya 0.2.4](https://crates.io/crates/libwildcard-antalya/0.2.4) | [Version and checksum](https://crates.io/api/v1/crates/libwildcard-antalya/0.2.4) |
| [wildcard-quickwit-client 0.2.4](https://crates.io/crates/wildcard-quickwit-client/0.2.4) | [Version and checksum](https://crates.io/api/v1/crates/wildcard-quickwit-client/0.2.4) |

## 0.2.3

The [2026-11-23 benchmark tag](https://github.com/f1b0-gh/pg_wildcard/tree/benchmark-evidence-2026-11-23) identifies the measured source for that campaign. Later trials have their own [protocol and results](performance.md).

| Package | Source | SHA-256 of the .crate archive |
| --- | --- | --- |
| [pg_wildcard 0.2.3](https://crates.io/crates/pg_wildcard/0.2.3) | [v0.2.3](https://github.com/f1b0-gh/pg_wildcard/tree/v0.2.3) | [`8590f1b2ba002a65983cade1a3a83d8e06ff5fb0898ead3b8a187423d0b8829f`](https://crates.io/api/v1/crates/pg_wildcard/0.2.3) |
| [libwildcard 0.2.3](https://crates.io/crates/libwildcard/0.2.3) | [v0.2.3](https://github.com/f1b0-gh/pg_wildcard/tree/v0.2.3) | [`01989e151d678cfa25346979153e0afdcd53e89dc7bf2b65e16f5772475c623f`](https://crates.io/api/v1/crates/libwildcard/0.2.3) |

To verify a download, hash the compressed archive with `sha256sum`. The crates.io version record links to the archive and gives its SHA-256. The packaged `.cargo_vcs_info.json` identifies the source commit.
