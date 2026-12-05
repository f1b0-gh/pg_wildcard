#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Verify normal (linked) Cargo dependencies for the independent hot profiles."""

from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[1]
BACKENDS = {"libwildcard-antalya", "libwildcard-quickwit"}
CLIENTS = {
    "antalya-rs",
    "clickhouse",
    "reqwest",
    "tonic",
    "prost",
    "wildcard-quickwit-client",
    "pgrx",
    "arrow-array",
    "parquet",
}


def graph(manifest, features):
    args = [
        "cargo",
        "tree",
        "--locked",
        "--manifest-path",
        str(manifest),
        "--edges",
        "normal",
        "--prefix",
        "none",
        "--format",
        "{p}",
    ]
    if features is not None:
        args.append("--no-default-features")
    if features:
        args += ["--features", features]
    result = subprocess.check_output(args, cwd=ROOT, text=True)
    return {line.split()[0] for line in result.splitlines() if line.strip()}


def main():
    for features, backends in [
        (None, {"libwildcard-quickwit"}),
        ("", set()),
        ("hot", {"libwildcard-antalya"}),
        ("antalya", {"libwildcard-antalya"}),
        ("quickwit", {"libwildcard-quickwit"}),
        ("antalya,quickwit", BACKENDS),
        ("quickwit,puffin", {"libwildcard-quickwit"}),
    ]:
        deps = graph(ROOT / "libwildcard/Cargo.toml", features)
        if (
            deps & BACKENDS != backends
            or deps & CLIENTS
            or "libwildcard-core" not in deps
        ):
            raise SystemExit(
                f"unexpected facade dependencies with {features!r}: {sorted(deps & (BACKENDS | CLIENTS))}"
            )
    for profile, expected in [
        ("lake", set()),
        ("quickwit,lake", {"libwildcard-quickwit"}),
        ("antalya,lake", {"libwildcard-antalya"}),
    ]:
        deps = graph(ROOT / "libwildcard/Cargo.toml", profile)
        if deps & BACKENDS != expected or deps & (CLIENTS - {"arrow-array", "parquet"}):
            raise SystemExit(
                f"lake profile {profile!r} pulled an unexpected backend or network client"
            )
    native = graph(ROOT / "crates/wildcard-quickwit-client/Cargo.toml", "")
    if not {"libwildcard-quickwit", "tonic", "prost"} <= native or native & {
        "libwildcard-antalya",
        "antalya-rs",
        "clickhouse",
        "parquet",
        "pgrx",
    }:
        raise SystemExit("native Quickwit client dependency isolation failed")
    for feature, required, forbidden in [
        (
            "antalya",
            {"libwildcard-antalya", "antalya-rs"},
            {"libwildcard-quickwit", "wildcard-quickwit-client", "tonic", "prost"},
        ),
        (
            "quickwit",
            {"libwildcard-quickwit", "reqwest"},
            {
                "libwildcard-antalya",
                "antalya-rs",
                "clickhouse",
                "arrow-array",
                "wildcard-quickwit-client",
                "tonic",
                "prost",
            },
        ),
        (
            "quickwit-native",
            {
                "libwildcard-quickwit",
                "wildcard-quickwit-client",
                "tonic",
                "prost",
                "reqwest",
            },
            {
                "libwildcard-antalya",
                "antalya-rs",
                "clickhouse",
                "arrow-array",
                "parquet",
            },
        ),
    ]:
        deps = graph(ROOT / "pg_wildcard/Cargo.toml", "pg19," + feature)
        if feature == "quickwit-native" and graph(ROOT / "pg_wildcard/Cargo.toml", None) != deps:
            raise SystemExit("the default extension must match the PG19 native Quickwit profile")
        if not required <= deps or forbidden & deps:
            raise SystemExit(
                f"unexpected PG19 {feature} dependencies: missing={required - deps}, present={forbidden & deps}"
            )
    print(
        "Default and explicit facade, native-client and PostgreSQL backend profiles passed."
    )


if __name__ == "__main__":
    main()
