#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Qualify an Iceberg v2 DELETE spanning old- and current-spec data files."""

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
from urllib.parse import unquote, urlsplit

import pyarrow as pa
import pyarrow.parquet as pq
from pyiceberg.catalog.sql import SqlCatalog
from pyiceberg.manifest import DataFileContent, ManifestContent
from pyiceberg.table import StaticTable
from pyiceberg.transforms import DayTransform


KNOWN_AFFECTED = {"26.11.1.2942", "26.8.34.20001.altinityantalya", "26.11.1.1"}


def local_path(uri):
    return Path(unquote(urlsplit(uri).path))


def data_entries(snapshot, io):
    return {
        entry.data_file.file_path: entry
        for manifest in snapshot.manifests(io) if manifest.content == ManifestContent.DATA
        for entry in manifest.fetch_manifest_entry(io)
    }


@contextmanager
def native_query(root, image):
    """Run the supplied local image with a writable, disposable Iceberg warehouse."""
    container = subprocess.check_output([
        "docker", "run", "--pull=never", "--network=none", "--hostname=localhost", "-d", "--memory=1g", "--cpus=2",
        "--user", f"{os.getuid()}:{os.getgid()}",
        "--tmpfs", "/var/lib/clickhouse:mode=1777", "--tmpfs", "/var/log/clickhouse-server:mode=1777",
        "--mount", f"type=bind,src={root},dst={root}", "--entrypoint", "/usr/bin/clickhouse-server",
        image, "--config-file=/etc/clickhouse-server/config.xml", "--", f"--user_files_path={root}/",
        "--background_schedule_pool_size=8", "--mark_cache_size=16777216", "--uncompressed_cache_size=16777216",
    ], text=True).strip()
    try:
        client = ["docker", "exec", container, "clickhouse-client", "--host", "127.0.0.1"]
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            try:
                version = subprocess.check_output(
                    [*client, "-q", "SELECT version()"], text=True, stderr=subprocess.DEVNULL, timeout=15
                )
            except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
                time.sleep(1)
                continue
            print(f"Native writer: {version.strip()}", flush=True)
            break
        else:
            raise RuntimeError("Native writer did not respond within 90 seconds")

        def query(sql):
            return subprocess.check_output([*client, "--format", "JSONCompact", "-q", sql], timeout=60)

        yield query
    finally:
        subprocess.run(["docker", "rm", "-fv", container], check=True, stdout=subprocess.DEVNULL)


def qualify(root, query):
    catalog = SqlCatalog("test", uri=f"sqlite:///{root}/catalog.db", warehouse=(root / "wh").as_uri())
    catalog.create_namespace("sec")
    schema = pa.schema([("id", pa.int64()), ("ts", pa.timestamp("us", tz="UTC"))])
    table = catalog.create_table("sec.events", schema=schema, properties={"format-version": "2"})
    table.append(pa.Table.from_arrays([[1, 2], [100, 200]], schema=schema))
    with table.update_spec() as spec:
        spec.add_field("ts", DayTransform(), "day")
    table.append(pa.Table.from_arrays([[3, 4], [100, 200]], schema=schema))
    before = table.current_snapshot()
    original = data_entries(before, table.io)
    assert len(original) == 2
    directory = local_path(table.location())
    existing_metadata = set((directory / "metadata").glob("*.metadata.json"))
    path = str(directory).replace("\\", "\\\\").replace("'", "\\'")
    query(f"CREATE TABLE events ENGINE=IcebergLocal('{path}')")
    query("DELETE FROM events WHERE id IN (2, 4) SETTINGS allow_insert_into_iceberg=1")
    metadata, = set((directory / "metadata").glob("*.metadata.json")) - existing_metadata
    committed = StaticTable.from_metadata(str(metadata))
    snapshot = committed.current_snapshot()
    assert snapshot.parent_snapshot_id == before.snapshot_id
    targets = data_entries(snapshot, committed.io)
    assert targets.keys() == original.keys()
    for uri, entry in targets.items():
        parent = original[uri]
        assert (entry.sequence_number, entry.data_file.spec_id, tuple(entry.data_file.partition)) == (
            parent.sequence_number, parent.data_file.spec_id, tuple(parent.data_file.partition))
    positions = []
    for manifest in snapshot.manifests(committed.io):
        if manifest.content != ManifestContent.DELETES:
            continue
        for entry in manifest.fetch_manifest_entry(committed.io):
            delete = entry.data_file
            assert delete.content == DataFileContent.POSITION_DELETES
            for row in pq.ParquetFile(local_path(delete.file_path)).read().to_pylist():
                target_entry = targets[row["file_path"]]
                target = target_entry.data_file
                assert target_entry.sequence_number <= entry.sequence_number
                ids = pq.ParquetFile(local_path(target.file_path)).read(columns=["id"]).column("id")
                assert 0 <= row["pos"] < len(ids)
                positions.append({
                    "id": ids[row["pos"]].as_py(), "target": target.file_path, "pos": row["pos"],
                    "data_scope": [target.spec_id, list(target.partition)],
                    "delete_scope": [manifest.partition_spec_id, list(delete.partition)],
                    "data_sequence": target_entry.sequence_number, "delete_sequence": entry.sequence_number,
                })
    positions.sort(key=lambda pos: pos["id"])
    assert [(pos["id"], pos["data_scope"]) for pos in positions] == [(2, [0, []]), (4, [1, [0]])], positions

    def read_ids(sid):
        sql = f"SELECT id FROM events ORDER BY id SETTINGS iceberg_snapshot_id={sid}"
        return [int(row[0]) for row in json.loads(query(sql))["data"]]

    version = json.loads(query("SELECT version()"))["data"][0][0]
    parent_ids, live_ids = read_ids(before.snapshot_id), read_ids(snapshot.snapshot_id)
    delete_scopes = [pos["delete_scope"] for pos in positions]
    status = "unexpected-result"
    if parent_ids == [1, 2, 3, 4]:
        if live_ids == [1, 3] and all(pos["data_scope"] == pos["delete_scope"] for pos in positions):
            status = "qualified"
        elif version in KNOWN_AFFECTED and live_ids == [1, 2, 3] and delete_scopes == [[1, [0]], [1, [0]]]:
            status = "known-defect-reproduced"
    return {
        "status": status, "version": version, "positions": positions,
        "parent_snapshot": before.snapshot_id, "parent_ids": parent_ids,
        "snapshot": snapshot.snapshot_id, "intended_live_ids": [1, 3], "live_ids": live_ids,
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server-image", "--antalya-image", help="run a local ClickHouse or Antalya server image with Docker")
    parser.add_argument("--expect-known-defect", action="store_true",
                        help="require the historical wrong-spec delete and stale row on a known affected build")
    parser.add_argument("--output", type=Path, help="write the observed scopes, sequences and pinned snapshot IDs as JSON")
    args = parser.parse_args()
    # chDB restricts local table reads to the current directory.
    scratch = Path(".local")
    scratch.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=scratch) as tmp:
        root = Path(tmp).resolve()
        if args.server_image:
            with native_query(root, args.server_image) as query:
                result = qualify(root, query)
        else:
            from chdb import session

            engine = session.Session()
            result = qualify(root, lambda sql: engine.query(sql, "JSONCompact").data())
    result["image"] = args.server_image
    report = json.dumps(result, indent=2) + "\n"
    print(report, end="")
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(report, encoding="utf-8")
    expected = "known-defect-reproduced" if args.expect_known_defect else "qualified"
    if result["status"] != expected:
        raise SystemExit(f"Expected {expected}, observed {result['status']}")
