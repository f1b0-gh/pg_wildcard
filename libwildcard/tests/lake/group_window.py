# SPDX-License-Identifier: Apache-2.0
"""Windowed group guards on old, appended and position-deleted Iceberg snapshots."""
import hashlib
import json
from pathlib import Path
import subprocess

import pyarrow as pa
from pyiceberg.transforms import DayTransform


def literal(text):
    return "'" + text.replace("\\", "\\\\").replace("'", "\\'") + "'"


def check_group_window(catalog, engine, wc_lake, work_dir):
    noon, end = 43_200_000_000, 46_800_000_000
    schema = pa.schema([("id", pa.int64()), ("event_time", pa.timestamp("us", tz="UTC")),
                        ("message", pa.string())])
    table = catalog.create_table(
        "sec.window_events", schema=schema,
        properties={"format-version": "2", "write.parquet.row-group-limit": "1"},
    )

    def append(rows):
        table.append(pa.Table.from_arrays(list(zip(*rows)), schema=schema))

    append([(0, noon - 1, "historical")])
    with table.update_spec() as update:
        update.add_field("event_time", DayTransform(), "event_day")
    append([
        (1, noon - 1, "target0 1/v1/0"),
        (2, noon, "target1"),
        (3, noon + 2, "/v2/17"),
        (4, noon + 4, "target3/v2/8"),
        (5, end, "target4 4/v1/8"),
        (6, noon + 6, "overlong target5/v1/8"),
        (10, noon, "1/v1/2"),
        (11, noon + 12, "8/v3/5"),
        (12, noon + 14, "4/v2/9"),
    ])
    original = table.current_snapshot()
    indexed_file, = (task.file for task in table.scan().plan_files()
                     if task.file.spec_id == table.spec().spec_id)
    data_path = Path(indexed_file.file_path.removeprefix("file://"))
    original_digest = hashlib.sha256(data_path.read_bytes()).digest()
    append([
        (7, noon + 8, "target6 5/v1/1"),
        (7, noon + 9, "target7 6/v2/3"),
        (8, end, "target8 3/v2/4"),
        (9, noon, None),
    ])
    appended = table.current_snapshot()
    assert len({task.file.spec_id for task in table.scan().plan_files()}) == 2

    def rows(sql):
        return json.loads(engine.query(sql, "JSONCompact").data())["data"]

    directory = table.location().removeprefix("file://")
    engine.query(f"CREATE TABLE window_events ENGINE=IcebergLocal({literal(directory)})")
    (known_path,), = rows("SELECT _path FROM window_events WHERE id=2 "
                          f"SETTINGS iceberg_snapshot_id={original.snapshot_id}")
    binding = ["--table-uuid", str(table.metadata.table_uuid), "--column", "message",
               "--field-id", str(table.schema().find_field("message").field_id),
               "--guard", "event_time", "--guard-field-id", str(table.schema().find_field("event_time").field_id),
               "--guard-type", "timestamp_us_utc"]
    sidecar = str(Path(work_dir) / "window-groups.puffin")
    # The mapping syntax uses '=' as its delimiter. Partition paths contain it.
    local_input = Path(work_dir) / "window-input.parquet"
    local_input.hardlink_to(data_path)
    subprocess.run([wc_lake, "index-groups", *binding, "--max-value-bytes", "12",
                    "--snapshot-id", str(original.snapshot_id), "--sequence-number", str(original.sequence_number),
                    "--out", sidecar, f"{local_input}={known_path}"], check=True)

    # A row-level delete keeps the indexed data path and its bytes intact.
    engine.query("DELETE FROM window_events WHERE id=4 SETTINGS allow_insert_into_iceberg=1")
    (deleted_snapshot, position_deletes, rewritten_files), = rows(
        "SELECT snapshot_id, summary['added-position-deletes'], summary['deleted-data-files'] "
        "FROM system.iceberg_history WHERE database=currentDatabase() AND table='window_events' "
        "AND summary['added-position-deletes']='1'"
    )
    assert int(position_deletes) == 1 and int(rewritten_files) == 0
    assert hashlib.sha256(data_path.read_bytes()).digest() == original_digest

    def endpoint(tick):
        return f"fromUnixTimestamp64Micro(toInt64('{tick}'), 'UTC')"

    for pattern, offsets, original_ids in [
        ("target[0-9]", [0, 4, 6], [2, 4, 6]),
        ("[0-9]", [0, 2, 4, 6, 12, 14], [2, 3, 4, 6, 10, 11, 12]),
        # +2 is a gram false positive, +6 exceeds the indexing limit, and +12 is prunable.
        (r"\d+/v[12]/\d+", [0, 2, 4, 6, 14], [4, 6, 10, 12]),
    ]:
        opts = [*binding, "--kind", "regex", "--view", "raw", "--pattern", pattern,
                "--start-us", str(noon), "--end-us", str(end), "--range-sql", "on"]
        missing = str(Path(work_dir) / "missing.puffin")
        wrong_binding = opts.copy()
        wrong_binding[opts.index("--guard-field-id") + 1] = "99"
        for path, arguments in [(missing, opts), (sidecar, wrong_binding)]:
            rejected = subprocess.run([wc_lake, "plan-groups", path, *arguments], capture_output=True)
            assert rejected.returncode != 0 and not rejected.stdout
        plan = json.loads(subprocess.check_output([wc_lake, "plan-groups", sidecar, *opts]))
        known, = plan["files"]
        assert not plan["full_scan"] and known["path"] == known_path
        assert known["ranges"] == [[noon + offset, noon + offset] for offset in offsets], plan
        guard = f"(_path != {literal(known_path)} OR ({known['range_sql']}))"
        exact = (f"event_time >= {endpoint(noon)} AND event_time < {endpoint(end)} "
                 f"AND match(message, {literal(pattern)})")
        appended_ids = sorted([*original_ids, 7, 7])
        for snapshot, expected in [
            (original.snapshot_id, original_ids),
            (appended.snapshot_id, appended_ids),
            (int(deleted_snapshot), [i for i in appended_ids if i != 4]),
        ]:
            for predicate in [exact, f"{exact} AND {guard}"]:
                hits = rows(f"SELECT id FROM window_events WHERE {predicate} ORDER BY id "
                            f"SETTINGS iceberg_snapshot_id={snapshot}")
                assert [int(row[0]) for row in hits] == expected, (snapshot, predicate, expected, hits)
    # This legacy timestamp sidecar can only supply file-level text candidates for
    # nanosecond windows. Apply the exact interval on the pinned table each time.
    start_ns = (noon + 4) * 1000
    for tick, expectations in [(start_ns, [[4], [4], []]), ((noon + 8) * 1000, [[], [7], [7]])]:
        opts = [*binding, "--kind", "regex", "--view", "raw", "--pattern", "target[0-9]",
                "--start-ns", str(tick), "--end-ns", str(tick + 1), "--range-sql", "on"]
        plan = json.loads(subprocess.check_output([wc_lake, "plan-groups", sidecar, *opts]))
        known, = plan["files"]
        assert not plan["full_scan"] and known == {"path": known_path, "ranges": None, "range_sql": "1"}, plan
        guard = f"(_path != {literal(known_path)} OR ({known['range_sql']}))"
        exact = (f"toUnixTimestamp64Nano(event_time) >= toInt64('{tick}') "
                 f"AND toUnixTimestamp64Nano(event_time) < toInt64('{tick + 1}') "
                 "AND match(message, 'target[0-9]')")
        for snapshot, expected in zip([original.snapshot_id, appended.snapshot_id, deleted_snapshot], expectations):
            for predicate in [exact, f"{exact} AND {guard}"]:
                hits = rows(f"SELECT id FROM window_events WHERE {predicate} ORDER BY id "
                            f"SETTINGS iceberg_snapshot_id={snapshot}")
                assert [int(row[0]) for row in hits] == expected, (snapshot, predicate, expected, hits)
    print("windowed group guards: exact IDs and duplicate counts agree on three snapshots,"
          " including an unknown file and a position delete")
