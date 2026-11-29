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
from itertools import product
from pathlib import Path
from random import Random
from statistics import median
from time import perf_counter

import pyarrow as pa
import pyarrow.parquet as pq
from native import IMAGE as ANTALYA_IMAGE
from native import execute, server
from pyiceberg.catalog.sql import SqlCatalog
from pyiceberg.io.pyarrow import parquet_file_to_data_file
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
PATTERNS = {"rare": PATTERN, "common": "common", "gram_free": "[QZ][0-9]"}
ROUTES = ("native", "file", "groups", "group_only", "branches", "coverage_check")
# An even Williams design balances position and predecessor across rounds.
ORDERS = tuple(tuple(ROUTES[(i + j) % 6] for j in (0, 1, 5, 2, 4, 3)) for i in range(6))
STEPS = ("first", "repeat", "shift")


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
    original, files = [], []
    rng = Random(9001)

    def write(path, rows, compression="zstd"):
        pq.write_table(
            pa.Table.from_pylist(rows, schema=schema),
            path,
            compression=compression,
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
            msg = ("common " if offset % 64 == 0 else "event ") + rng.randbytes(10).hex()
            if seq == 2:
                msg = "early Q7 9/v1/33"
            if seq == 3:
                msg = "decoy /v2/17"
            if i < 5 and offset == (i + 2) * GROUP_ROWS + 6:
                msg = "alert Z2 42/v2/19"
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
            original.append(row)
            rows.append(row)
        path = root / f"part-{i}.parquet"
        files.append((path, write(path, rows)))
    table.add_files([uri for _, uri in files])

    def snapshot():
        return table.metadata_location, table.current_snapshot().snapshot_id

    snapshots = {"indexed": snapshot()}
    extras = {"indexed": []}
    duplicate = next(r for r in original if r["id"] > ROWS_PER_FILE and re.search(PATTERN, r["msg"]))
    later = dict(duplicate, id=-8, msg="late Q8 77/v1/42")
    tight_uri = None
    sizes = []
    for name, tick in (
        ("tight", duplicate["event_time"] + timedelta(seconds=24)),
        ("wide", END - timedelta(seconds=1)),
    ):
        extra = [duplicate, dict(later, event_time=tick)]
        path = root / (name + ".parquet")
        uri = write(path, extra, compression="NONE")
        sizes.append(path.stat().st_size)
        if name == "tight":
            table.add_files([uri])
            tight_uri = uri
        else:
            (target,) = (t.file for t in table.scan().plan_files() if t.file.file_path == tight_uri)
            with table.transaction() as tx, tx.update_snapshot().overwrite() as rewrite:
                rewrite.delete_data_file(target)
                rewrite.append_data_file(parquet_file_to_data_file(table.io, table.metadata, uri))
        snapshots[name] = snapshot()
        extras[name] = extra
    assert sizes[0] == sizes[1], sizes
    return table, files, snapshots, original, extras, sizes[0]


@dataclass(frozen=True)
class Hunt:
    scope: str
    uuid: str
    metadata: str
    snapshot: int
    descriptor: str
    start: int
    end: int
    pattern: str


def expected(rows, hunt):
    return sorted(
        (r["id"], r["msg"], r["evidence"])
        for r in rows
        if r["tenant"] == "a"
        and hunt.start <= us(r["event_time"]) < hunt.end
        and re.search(hunt.pattern, r["msg"])
    )


def benchmark(root, service, cli):
    def run_cli(*arguments):
        start = perf_counter()
        sql = subprocess.check_output([cli, *map(str, arguments)], text=True)
        return sql.strip(), 1000 * (perf_counter() - start)

    report = {"service": service, "samples": [], "image": ANTALYA_IMAGE, "storage_image": STORAGE_IMAGE}
    with storage() as store:
        table, files, snapshots, original, extras, append_bytes = fixture(root, store)
        sid = snapshots["indexed"][1]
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
        descriptor_data = json.dumps(
            {"uuid": table_uuid, "binding": binding, "blobs": blobs, "indexed_snapshot": sid}
        ).encode()
        descriptor_digest = sha256(descriptor_data).hexdigest()
        with fs.open_output_stream(f"{BUCKET}/indexes/{descriptor_digest}.descriptor") as out:
            out.write(descriptor_data)
        report.update(
            index=costs,
            uncovered_file_bytes=append_bytes,
            descriptor_bytes=len(descriptor_data),
            parquet_bytes=sum(p.stat().st_size for p, _ in files),
            group_count=12 * len(files),
            rows=ROWS_PER_FILE * len(files),
            uuid=table_uuid,
            snapshots=snapshots,
            cli_sha256=sha256(cli.read_bytes()).hexdigest(),
        )

        def fetch(digest, suffix):
            key = f"{BUCKET}/indexes/{digest}.{suffix}"
            with reads.open_input_file(key) as obj:
                assert obj.size() <= 16 << 20
                data = obj.read()
            assert sha256(data).hexdigest() == digest
            return data

        def inventory(hunt):
            snapshot = StaticTable.from_metadata(hunt.metadata, properties=store.properties(True))
            assert (
                str(snapshot.metadata.table_uuid) == hunt.uuid
                and snapshot.current_snapshot().snapshot_id == hunt.snapshot
            )
            assert snapshot.schema().find_field("event_time").field_id == clock_id
            assert snapshot.schema().find_field("msg").field_id == search_id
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
            return bounds

        @lru_cache(maxsize=len(ROUTES))
        def prepare(route, hunt):
            assert (
                hunt.scope == BINDING_SCOPE and hunt.uuid == table_uuid and hunt.pattern in PATTERNS.values()
            )
            match = ["--kind", "regex", "--view", "raw", "--pattern", hunt.pattern]
            where = (
                f"tenant='a' AND event_time >= {endpoint(hunt.start)} AND event_time < {endpoint(hunt.end)}"
            )
            exact = f"match(msg, {quote(hunt.pattern)})"
            select = f"SELECT id,msg,evidence FROM events WHERE ({where}) AND ({exact})"
            costs = {"sidecar_ms": 0.0, "descriptor_ms": 0.0}
            if route == "native":
                return select, costs
            start = perf_counter()
            descriptor = json.loads(fetch(hunt.descriptor, "descriptor"))
            assert descriptor["uuid"] == hunt.uuid and descriptor["binding"] == binding
            costs["descriptor_ms"] = (perf_counter() - start) * 1000

            def download(name):
                digest = descriptor["blobs"][name]
                start = perf_counter()
                data = fetch(digest, "puffin")
                path = root / (digest + ".puffin")
                path.write_bytes(data)
                costs["sidecar_ms"] += (perf_counter() - start) * 1000
                return path

            def group_plan(mode):
                result, _ = run_cli(
                    "plan-groups",
                    download("groups"),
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

            if route in ("group_only", "coverage_check"):
                if route == "group_only":
                    plan = group_plan("search")
                    assert plan["match_sql"] == exact
                    parts = plan["branches"]
                else:
                    plan = group_plan("branches")
                    parts = plan["branches"]
                    bounded = {f["path"] for f in plan["files"] if f["ranges"] is not None}
                    if not plan["full_scan"] and inventory(hunt).keys() <= bounded:
                        # The public branch contract places the unlisted-path fallback first.
                        assert parts[0].startswith("_path NOT IN (")
                        parts = parts[1:] or ["0"]
                return " UNION ALL ".join(f"{select} AND ({part})" for part in parts), costs
            base, _ = run_cli(
                "sql",
                download("file"),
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
                ), costs
            guard = "1"
            if route == "groups":
                guard = inventory_guard(group_plan("off"), inventory(hunt), hunt.start, hunt.end)
            return f"SELECT id,msg,evidence FROM ({base.rstrip(';')}) WHERE ({guard})", costs

        with server(root) as (engine, version):
            report["engine"] = version
            url = store.properties(True)["s3.endpoint"] + "/" + table.location().removeprefix("s3://")
            execute(
                engine,
                f"CREATE TABLE events ENGINE=IcebergS3({quote(url)},{quote(store.key)},{quote(store.secret)})",
                output=False,
            )
            report["uncovered"] = {}
            indexed_paths = {uri for _, uri in files}
            for name, (meta, snap) in snapshots.items():
                settings = {"iceberg_snapshot_id": snap, "use_query_cache": 0}
                visible = execute(engine, "SELECT DISTINCT _path AS p FROM events", settings)["data"]
                visible_paths = {r["p"] for r in visible}
                assert visible_paths == {
                    task.file.file_path for task in table.scan(snapshot_id=snap).plan_files()
                }
                assert indexed_paths <= visible_paths
                if name != "indexed":
                    (extra_path,) = visible_paths - indexed_paths
                    assert extra_path.endswith("/" + name + ".parquet")
                    times = [us(r["event_time"]) for r in extras[name]]
                    report["uncovered"][name] = {
                        "files": 1,
                        "bytes": append_bytes,
                        "span_us": max(times) - min(times),
                    }
                else:
                    assert visible_paths == indexed_paths

            def run(route, hunt, oracle, case, round_id, step):
                before = store.counts()
                cache_hits = prepare.cache_info().hits
                start = perf_counter()
                sql, preparation = prepare(route, hunt)
                planned = perf_counter()
                result = execute(engine, sql, {"iceberg_snapshot_id": hunt.snapshot, "use_query_cache": 0})
                end = perf_counter()
                actual = sorted((r["id"], r["msg"], r["evidence"]) for r in result["data"])
                assert actual == oracle, (case, route)
                hit = prepare.cache_info().hits > cache_hits
                report["samples"].append(
                    {
                        "route": route,
                        "case": case,
                        "round": round_id,
                        "step": step,
                        "cache_hit": hit,
                        "start_us": hunt.start,
                        "end_us": hunt.end,
                        **{k: 0.0 if hit else v for k, v in preparation.items()},
                        "plan_ms": (planned - start) * 1000,
                        "total_ms": (end - start) * 1000,
                        "sql_sha256": sha256(sql.encode()).hexdigest(),
                        "hits": len(actual),
                        "io": dict(store.counts() - before),
                        "query_id": result["query_id"],
                    }
                )

            widths = {"narrow": timedelta(seconds=384), "day": timedelta(days=1), "month": END - ORIGIN}
            settings = [("indexed", width, pattern) for width, pattern in product(widths, PATTERNS)]
            settings += [(source, "month", "rare") for source in ("tight", "wide")]
            cases = {}
            report["cases"] = {}
            for source, width, name in settings:
                meta, snap = snapshots[source]
                pattern = PATTERNS[name]
                base = Hunt(
                    BINDING_SCOPE,
                    table_uuid,
                    meta,
                    snap,
                    descriptor_digest,
                    us(ORIGIN),
                    us(ORIGIN + widths[width]),
                    pattern,
                )
                shifted = replace(base, start=base.start + 24_000_000, end=base.end + 24_000_000)
                rows = original + extras[source]

                case = f"{source}-{width}-{name}"
                first = expected(rows, base)
                cases[case] = ((base, first), (base, first), (shifted, expected(rows, shifted)))
                report["cases"][case] = {step: len(oracle) for step, (_, oracle) in zip(STEPS, cases[case])}
                assert first, case
            assert report["cases"]["tight-month-rare"] == report["cases"]["wide-month-rare"]
            assert (
                report["cases"]["tight-month-rare"]["first"]
                == report["cases"]["indexed-month-rare"]["first"] + 2
            )
            for round_id in range(len(ORDERS)):
                for case, variants in cases.items():
                    prepare.cache_clear()
                    for order_offset, (step, (hunt, oracle)) in enumerate(zip(STEPS, variants)):
                        order = ORDERS[(round_id + service - 1 + order_offset) % len(ORDERS)]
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
    expected = report["cases"]
    expected_keys = set(product(expected, ROUTES, range(len(ORDERS)), STEPS))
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
        "native": 0,
        "coverage_check": group_size,
        "file": file_size,
        "groups": file_size + group_size,
        "branches": file_size + group_size,
        "group_only": group_size,
    }
    for r in samples:
        case, route, round_id, step = (r[k] for k in ("case", "route", "round", "step"))
        assert r["hits"] == expected[case][step]
        hit = step == "repeat"
        assert r["cache_hit"] == hit
        assert r["io"].get("puffin.bytes", 0) == (0 if hit else sidecar_bytes[route])
        assert r["io"].get("descriptor.bytes", 0) == (
            0 if hit or route == "native" else report["descriptor_bytes"]
        )
        if route == "native" or hit:
            assert not r["io"].get("puffin.requests") and not r["io"].get("descriptor.requests")
        if route == "group_only":
            prior = indexed[case, "branches", round_id, step]
            assert r["groups"] == prior["groups"]
        if case == "wide-month-rare" and route == "group_only":
            assert r["groups"] < indexed[case, "file", round_id, step]["groups"]
    for case in expected:
        for route in ROUTES:
            for step in STEPS:
                subset = [r for r in samples if (r["case"], r["route"], r["step"]) == (case, route, step)]
                metrics = [
                    len(subset),
                    round(median(r["total_ms"] for r in subset), 1),
                    round(median(r["plan_ms"] for r in subset), 2),
                    median(r["io"].get("puffin.bytes", 0) for r in subset),
                    median(r["groups"] for r in subset),
                    median(r["io"].get("parquet.requests", 0) for r in subset),
                    median(r["io"].get("parquet.bytes", 0) for r in subset),
                ]
                summary.append("| " + " | ".join(map(str, [case, route, step, *metrics])) + " |")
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
