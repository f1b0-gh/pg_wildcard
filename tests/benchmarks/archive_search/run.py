# SPDX-License-Identifier: Apache-2.0
"""Cost of repeated, pinned RE2 queries with file and windowed group plans over S3."""

import argparse
import json
import re
import subprocess
import tempfile
from dataclasses import dataclass, replace
from datetime import UTC, datetime, timedelta
from functools import lru_cache
from hashlib import sha256
from pathlib import Path
from random import Random
from statistics import median
from time import perf_counter

import pyarrow as pa
import pyarrow.parquet as pq
from native import IMAGE as ANTALYA_IMAGE
from native import execute, server
from pyiceberg.catalog.sql import SqlCatalog
from pyiceberg.table import StaticTable
from pyiceberg.transforms import MonthTransform
from store import IMAGE as STORAGE_IMAGE
from store import storage

PATTERN = r"\d+/v[12]/\d+"
DATA_SCHEMA = pa.schema(
    [
        ("id", pa.int64()),
        ("event_time", pa.timestamp("us", tz="UTC")),
        ("tenant", pa.string()),
        ("msg", pa.string()),
        ("evidence", pa.string()),
    ]
)
GROUP_ROWS = 256
ROWS_PER_FILE = 12 * GROUP_ROWS
ORIGIN = datetime(2028, 2, 1, tzinfo=UTC)
END = datetime(2028, 3, 1, tzinfo=UTC)
BUCKET = "wc-archive"
BINDING_SCOPE = "fixture-reader/tenant-a"
QUERY_SELECT = "id,msg,evidence,event_time,_path"
# Each route occupies each position once and follows each other route once.
ORDERS = (
    ("file", "groups", "group_only", "branches"),
    ("groups", "branches", "file", "group_only"),
    ("branches", "group_only", "groups", "file"),
    ("group_only", "file", "branches", "groups"),
)
ROUTES = ORDERS[0]


def quote(text):
    return "'" + text.replace("\\", "\\\\").replace("'", "\\'") + "'"


def us(value):
    return (value - datetime(1970, 1, 1, tzinfo=UTC)) // timedelta(microseconds=1)


def endpoint(tick):
    return f"fromUnixTimestamp64Micro(toInt64('{tick}'),'UTC')"


def format_ranges(pairs):
    return " OR ".join(f"event_time BETWEEN {endpoint(lo)} AND {endpoint(hi)}" for lo, hi in pairs) or "0"


def inventory_guard(plan, bounds, start, end):
    if plan["full_scan"]:
        return "1"
    by_path = {f["path"]: f["ranges"] for f in plan["files"]}
    intervals = []
    for path, extrema in bounds.items():
        spans = by_path.get(path)
        if spans is None:
            if extrema is None:
                return "1"
            spans = [extrema]
        intervals.extend((max(lo, start), min(hi, end - 1)) for lo, hi in spans if hi >= start and lo < end)
    merged = []
    for lo, hi in sorted(intervals):
        if merged and lo <= merged[-1][1] + 1:
            merged[-1] = (merged[-1][0], max(hi, merged[-1][1]))
        else:
            merged.append((lo, hi))
    if merged == [(start, end - 1)] or len(merged) > 128:
        return "1"
    return format_ranges(merged)


def fixture(root, store):
    fs = store.filesystem(False)
    catalog = SqlCatalog(
        "bench", uri=f"sqlite:///{root}/catalog.db", warehouse=f"s3://{BUCKET}/wh", **store.properties(False)
    )
    catalog.create_namespace("test")
    table = catalog.create_table("test.events", schema=DATA_SCHEMA)
    with table.update_spec() as edit:
        edit.add_field("event_time", MonthTransform(), "event_month")
    schema = table.schema().as_arrow()
    matches, narrow, files = [], [], []
    rng = Random(9001)

    def write(path, rows):
        pq.write_table(
            pa.Table.from_pylist(rows, schema=schema),
            path,
            compression="zstd",
            row_group_size=GROUP_ROWS,
            use_dictionary=["tenant"],
            write_statistics=True,
        )
        key = f"{BUCKET}/wh/test/events/data/{path.name}"
        with path.open("rb") as inp, fs.open_output_stream(key) as out:
            while chunk := inp.read(1 << 20):
                out.write(chunk)
        return f"s3://{key}"

    for i in range(8):
        rows = []
        for offset in range(ROWS_PER_FILE):
            seq = i * ROWS_PER_FILE + offset
            msg = "common " + rng.randbytes(10).hex()
            if i < 5 and offset == (i + 2) * GROUP_ROWS + 6:
                msg = "alert 42/v2/19"
            if i == 6 and offset == 1800:
                msg = "/v1/34"
            tenant = "b" if offset == 2 * GROUP_ROWS + 6 and i == 0 else "a"
            row = {
                "id": seq,
                "event_time": ORIGIN + timedelta(seconds=seq * 24),
                "tenant": tenant,
                "msg": msg,
                "evidence": rng.randbytes(576).hex(),
            }
            if tenant == "a" and re.search(PATTERN, msg):
                matches.append(row)
            if seq < 16:
                narrow.append(row)
            rows.append(row)
        path = root / f"part-{i}.parquet"
        files.append((path, write(path, rows)))
    table.add_files([uri for _, uri in files])
    first = (table.metadata_location, table.current_snapshot().snapshot_id)
    duplicate = matches[0].copy()
    later = dict(duplicate, id=-8, event_time=END - timedelta(seconds=1), msg="late 77/v1/42")
    late_path = root / "late.parquet"
    table.add_files([write(late_path, [duplicate, later])])
    second = (table.metadata_location, table.current_snapshot().snapshot_id)
    return table, files, (first, second), (matches, [*matches, duplicate, later]), narrow


@dataclass(frozen=True)
class Hunt:
    scope: str
    uuid: str
    metadata: str
    snapshot: int
    file_blob: str
    group_blob: str
    start: int
    end: int
    pattern: str


def benchmark(root, service, cli):
    def run_cli(*arguments):
        start = perf_counter()
        sql = subprocess.check_output([cli, *map(str, arguments)], text=True)
        return sql.strip(), 1000 * (perf_counter() - start)

    report = {"service": service, "samples": [], "image": ANTALYA_IMAGE, "storage_image": STORAGE_IMAGE}
    with storage() as store:
        table, files, snapshots, expected, narrow = fixture(root, store)
        sid = snapshots[0][1]
        fields = table.schema()
        search_id = fields.find_field("msg").field_id
        clock_id = fields.find_field("event_time").field_id
        table_uuid = str(table.metadata.table_uuid)
        common = ["--column", "msg", "--field-id", search_id]
        binding = [
            "--table-uuid",
            table_uuid,
            *common,
            "--guard",
            "event_time",
            "--guard-field-id",
            clock_id,
            "--guard-type",
            "timestamp_us_utc",
        ]
        identity = ["--snapshot-id", sid, "--sequence-number", table.snapshot_by_id(sid).sequence_number]
        ref = [f"{p}={uri}" for p, uri in files]
        fs, reads = store.filesystem(False), store.filesystem(True)
        blobs = {}
        costs = {}
        for name, opts in [("file", ["index", *common]), ("groups", ["index-groups", *binding])]:
            path = root / (name + ".puffin")
            _, elapsed = run_cli(*opts, *identity, "--views", "raw", "--out", path, *ref)
            data = path.read_bytes()
            digest = sha256(data).hexdigest()
            with fs.open_output_stream(f"{BUCKET}/indexes/{digest}.puffin") as out:
                out.write(data)
            blobs[name] = digest
            costs[name] = {"bytes": len(data), "build_ms": elapsed}
        report.update(
            index=costs,
            parquet_bytes=sum(p.stat().st_size for p, _ in files),
            group_count=12 * len(files),
            rows=ROWS_PER_FILE * len(files),
            uuid=table_uuid,
            snapshots=snapshots,
            cli_sha256=sha256(cli.read_bytes()).hexdigest(),
        )

        def download(digest):
            key = f"{BUCKET}/indexes/{digest}.puffin"
            with reads.open_input_file(key) as obj:
                assert obj.size() <= 16 << 20
                data = obj.read()
            assert sha256(data).hexdigest() == digest
            path = root / ("read-" + digest + ".puffin")
            path.write_bytes(data)
            return path

        @lru_cache(maxsize=8)
        def prepare(route, hunt):
            assert hunt.scope == BINDING_SCOPE and hunt.uuid == table_uuid
            match = ["--kind", "regex", "--view", "raw", "--pattern", hunt.pattern]
            where = (
                f"tenant='a' AND event_time >= {endpoint(hunt.start)} AND event_time < {endpoint(hunt.end)}"
            )

            def group_plan(mode):
                result, _ = run_cli(
                    "plan-groups",
                    download(hunt.group_blob),
                    *binding,
                    *match,
                    "--start-us",
                    hunt.start,
                    "--end-us",
                    hunt.end,
                    "--range-sql",
                    mode,
                )
                return json.loads(result)

            if route == "group_only":
                plan = group_plan("search")
                return " UNION ALL ".join(
                    f"SELECT id,msg,evidence FROM events WHERE ({where}) AND ({plan['match_sql']}) AND ({branch})"
                    for branch in plan["branches"]
                )
            base, _ = run_cli(
                "sql",
                download(hunt.file_blob),
                *match,
                "--select",
                QUERY_SELECT,
                "--table",
                "events",
                "--where",
                where,
            )
            if route == "branches":
                parts = group_plan("branches")["branches"]
                return " UNION ALL ".join(
                    f"SELECT id,msg,evidence FROM ({base.rstrip(';')}) WHERE ({part})" for part in parts
                )
            guard = "1"
            if route == "groups":
                snapshot = StaticTable.from_metadata(hunt.metadata, properties=store.properties(True))
                assert (
                    str(snapshot.metadata.table_uuid) == hunt.uuid
                    and snapshot.current_snapshot().snapshot_id == hunt.snapshot
                )
                assert snapshot.schema().find_field("event_time").field_id == clock_id
                plan = group_plan("off")
                bounds = {}
                for task in snapshot.scan(snapshot_id=hunt.snapshot).plan_files():
                    f = task.file
                    lower = (f.lower_bounds or {}).get(clock_id)
                    upper = (f.upper_bounds or {}).get(clock_id)
                    pair = None
                    if lower and upper and len(lower) == len(upper) == 8:
                        lo, hi = (int.from_bytes(v, "little", signed=True) for v in (lower, upper))
                        if lo <= hi:
                            pair = (lo, hi)
                    assert f.file_path not in bounds
                    bounds[f.file_path] = pair
                guard = inventory_guard(plan, bounds, hunt.start, hunt.end)
            return f"SELECT id,msg,evidence FROM ({base.rstrip(';')}) WHERE ({guard})"

        with server(root) as (engine, version):
            report["engine"] = version
            url = store.properties(True)["s3.endpoint"] + "/" + table.location().removeprefix("s3://")
            execute(
                engine,
                f"CREATE TABLE events ENGINE=IcebergS3({quote(url)},{quote(store.key)},{quote(store.secret)})",
                output=False,
            )
            for i, (meta, snap) in enumerate(snapshots):
                settings = {"iceberg_snapshot_id": snap, "use_query_cache": 0}
                visible = execute(engine, "SELECT DISTINCT _path AS p FROM events", settings)["data"]
                assert {r["p"] for r in visible} == {
                    task.file.file_path for task in table.scan(snapshot_id=snap).plan_files()
                }

            def run(route, hunt, oracle, case, round_id, step):
                before = store.counts()
                cache_hits = prepare.cache_info().hits
                start = perf_counter()
                sql = prepare(route, hunt)
                planned = perf_counter()
                result = execute(engine, sql, {"iceberg_snapshot_id": hunt.snapshot, "use_query_cache": 0})
                end = perf_counter()
                actual = sorted((r["id"], r["msg"], r["evidence"]) for r in result["data"])
                assert actual == oracle, (case, route)
                report["samples"].append(
                    {
                        "route": route,
                        "case": case,
                        "round": round_id,
                        "step": step,
                        "cache_hit": prepare.cache_info().hits > cache_hits,
                        "plan_ms": (planned - start) * 1000,
                        "total_ms": (end - start) * 1000,
                        "sql_sha256": sha256(sql.encode()).hexdigest(),
                        "hits": len(actual),
                        "io": dict(store.counts() - before),
                        "query_id": result["query_id"],
                    }
                )

            cases = []
            for i, (meta, snap) in enumerate(snapshots):
                hunt = Hunt(
                    BINDING_SCOPE,
                    table_uuid,
                    meta,
                    snap,
                    blobs["file"],
                    blobs["groups"],
                    us(ORIGIN),
                    us(END),
                    PATTERN,
                )
                oracle = sorted((r["id"], r["msg"], r["evidence"]) for r in expected[i])
                cases.append((("monthly", "appended")[i], hunt, oracle))
            small = replace(cases[0][1], end=us(ORIGIN + timedelta(seconds=16 * 24)), pattern="[0-9a-f]")
            cases.append(("narrow", small, sorted((r["id"], r["msg"], r["evidence"]) for r in narrow)))
            report["controls"] = []
            for case, hunt, oracle in cases:
                exact, _ = run_cli(
                    "sql",
                    root / "file.puffin",
                    "--kind",
                    "regex",
                    "--view",
                    "raw",
                    "--pattern",
                    hunt.pattern,
                    "--prune",
                    "off",
                    "--table",
                    "events",
                    "--select",
                    "id,msg,evidence",
                    "--where",
                    f"tenant='a' AND event_time >= {endpoint(hunt.start)} AND event_time < {endpoint(hunt.end)}",
                )
                data = execute(
                    engine, exact.rstrip(";"), {"iceberg_snapshot_id": hunt.snapshot, "use_query_cache": 0}
                )
                assert sorted((r["id"], r["msg"], r["evidence"]) for r in data["data"]) == oracle
                report["controls"].append({"case": case, "hits": len(oracle), "query_id": data["query_id"]})
            for round_id in range(len(ORDERS)):
                prepare.cache_clear()
                for case, hunt, oracle in cases:
                    for step in range(3):
                        order = ORDERS[(round_id + service - 1 + step) % len(ORDERS)]
                        for route in order:
                            run(route, hunt, oracle, case, round_id, step)
                print("verified", service, round_id, flush=True)
            execute(engine, "SYSTEM FLUSH LOGS", output=False)
            ids = ",".join(quote(s["query_id"]) for s in report["samples"])
            sql = (
                "SELECT query_id,query_duration_ms,read_rows,read_bytes,ProfileEvents['ParquetReadRowGroups'] AS groups, "
                "ProfileEvents['ReadBufferFromS3Bytes'] AS s3_bytes FROM system.query_log "
                f"WHERE type='QueryFinish' AND query_id IN ({ids})"
            )
            logged = {r["query_id"]: r for r in execute(engine, sql)["data"]}
            assert len(logged) == len(report["samples"])
            for s in report["samples"]:
                s.update(logged[s["query_id"]])
    return report


def summarize(report):
    samples = report["samples"]
    expected = {"monthly": 4, "appended": 6, "narrow": 16}
    assert {c["case"]: c["hits"] for c in report["controls"]} == expected
    expected_keys = {
        (case, route, round_id, step)
        for case in expected
        for route in ROUTES
        for round_id in range(len(ORDERS))
        for step in range(3)
    }
    indexed = {(r["case"], r["route"], r["round"], r["step"]): r for r in samples}
    assert set(indexed) == expected_keys and len(samples) == len({r["query_id"] for r in samples}) == len(
        indexed
    )
    summary = [
        "| Hunt | Route | Plan cache | Queries | Median total ms | Median plan ms | Puffin bytes | Parquet groups | Parquet requests | Parquet bytes |",
        "| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    file_size, group_size = (report["index"][name]["bytes"] for name in ("file", "groups"))
    sidecar_bytes = {
        "file": file_size,
        "groups": file_size + group_size,
        "branches": file_size + group_size,
        "group_only": group_size,
    }
    for r in samples:
        case, route, round_id, step = (r[k] for k in ("case", "route", "round", "step"))
        assert r["hits"] == expected[case]
        assert r["cache_hit"] == (step > 0)
        assert r["io"].get("puffin.bytes", 0) == (0 if step else sidecar_bytes[route])
        if route == "group_only":
            prior = indexed[case, "branches", round_id, step]
            assert r["groups"] == prior["groups"]
        if route == "branches":
            ref = indexed[case, "file", round_id, step]
            if r["case"] == "narrow":
                assert r["groups"] == ref["groups"] == 1
            else:
                assert 0 < r["groups"] < ref["groups"]
    for case in expected:
        for route in ROUTES:
            for hit in (False, True):
                subset = [r for r in samples if (r["case"], r["route"], r["cache_hit"]) == (case, route, hit)]
                metrics = [
                    len(subset),
                    round(median(r["total_ms"] for r in subset), 1),
                    round(median(r["plan_ms"] for r in subset), 2),
                    median(r["io"].get("puffin.bytes", 0) for r in subset),
                    median(r["groups"] for r in subset),
                    median(r["io"].get("parquet.requests", 0) for r in subset),
                    median(r["io"].get("parquet.bytes", 0) for r in subset),
                ]
                summary.append(
                    "| " + " | ".join(map(str, [case, route, "hit" if hit else "miss", *metrics])) + " |"
                )
    return "\n".join(summary) + "\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--wc-lake", required=True, type=Path)
    parser.add_argument("--service", required=True, type=int, choices=(1, 2))
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--pull-images", action="store_true")
    args = parser.parse_args()
    if args.pull_images:
        for image in (ANTALYA_IMAGE, STORAGE_IMAGE):
            subprocess.run(["docker", "pull", image], check=True)
    with tempfile.TemporaryDirectory() as temp:
        result = benchmark(Path(temp), args.service, args.wc_lake.resolve())
    args.output.mkdir(parents=True, exist_ok=True)
    (args.output / "results.json").write_text(json.dumps(result, indent=2) + "\n")
    markdown = summarize(result)
    (args.output / "summary.md").write_text(markdown)
    print(markdown)
