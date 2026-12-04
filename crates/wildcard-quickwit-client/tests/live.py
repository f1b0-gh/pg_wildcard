#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Exercise the native Rust client on a disposable Quickwit 0.9.1 index."""

import argparse
import json
import os
from pathlib import Path
import secrets
import subprocess
import tempfile
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[3]


def request(method, url, data=None, *, content_type="application/json"):
    body = (
        json.dumps(data).encode()
        if data is not None and not isinstance(data, bytes)
        else data
    )
    req = Request(url, data=body, method=method, headers={"Content-Type": content_type})
    with urlopen(req, timeout=90) as response:
        raw = response.read()
        return json.loads(raw) if raw else None


def keys(value):
    raw = value.encode()
    if len(raw) > 255:
        return []
    grams = {raw[i : i + 3].hex() for i in range(len(raw) - 2)}
    grams.update("p" + raw[:n].hex() for n in range(3, min(8, len(raw)) + 1))
    return sorted(grams)


def make_fixture(root, name):
    index = root + "/indexes/" + name
    originals = []
    docs = []
    for pos in range(768):
        oid = pos - 20
        part = pos // 256
        value = f"original {oid} group {part}"
        if oid in (215, 702) or (part == 0 and pos % 19 == 0):
            value = "vpn-event"
        if oid in (-18, 401):
            value += " timeout"
        if oid == 510:
            value = "x" * 300 + " timeout"
        covered = not 210 <= oid <= 219
        originals.append((oid, value, covered))
        if covered:
            docs.append(
                dict(
                    occurrence_id=oid,
                    partition=part,
                    message=value,
                    keys=keys(value),
                    overflow=len(value.encode()) > 255,
                )
            )
    payload = b"".join(json.dumps(doc).encode() + b"\n" for doc in docs)
    request(
        "POST",
        root + "/" + name + "/ingest?commit=force",
        payload,
        content_type="application/x-ndjson",
    )
    meta = request("GET", index)
    inventory = request("GET", index + "/splits?split_states=Published&limit=4097")
    splits = inventory["splits"]
    if len(splits) != 3 or sum(s["num_docs"] for s in splits) != len(docs):
        raise ValueError("unexpected published inventory")
    reply = request(
        "POST",
        root + "/_elastic/" + name + "/_search",
        dict(
            query={"match_all": {}},
            size=len(docs),
            track_total_hits=True,
            sort=[{"occurrence_id": "asc"}],
        ),
    )
    hits = reply["hits"]
    shards = reply["_shards"]
    if (
        reply["timed_out"]
        or shards["failed"]
        or shards["successful"] != shards["total"]
        or hits["total"] != {"relation": "eq", "value": len(docs)}
    ):
        raise ValueError("partial live publication readback")
    published = {}
    for hit, doc in zip(hits["hits"], docs, strict=True):
        row = hit["_source"]
        if (
            row["occurrence_id"] != doc["occurrence_id"]
            or row["message"] != doc["message"]
            or row["overflow"] != doc["overflow"]
            or set(row.get("keys", [])) != set(doc["keys"])
            or row["partition"] != doc["partition"]
        ):
            raise ValueError("published row differs from original")
        published.setdefault(row["partition"], []).append(
            [row["occurrence_id"], row["overflow"], row.get("keys", [])]
        )
    result = []
    for split in splits:
        parts = [
            int(tag.removeprefix("partition:"))
            for tag in split["tags"]
            if tag.startswith("partition:")
        ]
        if (
            len(parts) != 1
            or split["delete_opstamp"]
            or split["index_uid"] != meta["index_uid"]
        ):
            raise ValueError("ambiguous split publication")
        result.append(
            dict(
                id=split["split_id"],
                start=split["footer_offsets"]["start"],
                end=split["footer_offsets"]["end"],
                documents=split["num_docs"],
                original_ids=[
                    doc["occurrence_id"] for doc in docs if doc["partition"] == parts[0]
                ],
                published=published.pop(parts[0]),
            )
        )
    if published:
        raise ValueError("missing partition")
    return dict(meta=meta, inventory=inventory, originals=originals, splits=result)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rest", required=True)
    parser.add_argument("--grpc", required=True)
    parser.add_argument("--receipt", type=Path)
    args = parser.parse_args()
    root = args.rest.rstrip("/") + "/api/v1"
    name = "wc-native-" + secrets.token_hex(8)
    config = dict(
        version="0.8",
        index_id=name,
        doc_mapping=dict(
            mode="strict",
            partition_key="partition",
            tag_fields=["partition"],
            max_num_partitions=4,
            field_mappings=[
                dict(name="occurrence_id", type="i64", fast=True),
                dict(
                    name="keys",
                    type="array<text>",
                    tokenizer="raw",
                    stored=True,
                    record="basic",
                ),
                dict(name="overflow", type="bool"),
                dict(name="message", type="text", tokenizer="raw", stored=True),
                dict(name="partition", type="u64", fast=True),
            ],
        ),
        indexing_settings=dict(merge_policy={"type": "no_merge"}),
    )
    request("POST", root + "/indexes", config)
    try:
        fixture = make_fixture(root, name)
        directory = ROOT / ".local"
        directory.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="native-wire-", dir=directory) as work:
            path = Path(work) / "fixture.json"
            path.write_text(json.dumps(fixture))
            env = dict(
                os.environ, WC_NATIVE_FIXTURE=str(path), WC_NATIVE_GRPC=args.grpc
            )
            if args.receipt:
                env["WC_NATIVE_RECEIPT"] = str(args.receipt.resolve())
            subprocess.run(
                [
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "wildcard-quickwit-client",
                    "--test",
                    "live",
                    "--",
                    "--ignored",
                    "--nocapture",
                ],
                cwd=ROOT,
                env=env,
                check=True,
            )
    finally:
        request("DELETE", root + "/indexes/" + name)


if __name__ == "__main__":
    main()
