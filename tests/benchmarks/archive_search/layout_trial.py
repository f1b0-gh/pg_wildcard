# SPDX-License-Identifier: Apache-2.0
"""Compare daily and UTC age-tiered archives over S3 with pinned, exact RE2 hunts."""

import argparse
import json
import re
import subprocess
import sys
import tempfile
from collections import Counter, defaultdict
from datetime import UTC, datetime, timedelta
from hashlib import sha256
from pathlib import Path
from random import Random
from statistics import median
from time import perf_counter

import pyarrow as pa
import pyarrow.parquet as pq
from native import IMAGE as ENGINE_IMAGE
from native import execute, server
from pyiceberg.catalog.sql import SqlCatalog
from pyiceberg.io.pyarrow import parquet_file_to_data_file
from pyiceberg.table import StaticTable
from pyiceberg.transforms import DayTransform, MonthTransform
from run import BUCKET, DATA_SCHEMA, PATTERN, endpoint, inventory_guard, quote, us
from store import IMAGE as STORE_IMAGE
from store import storage

sys.path.insert(0, str(Path(__file__).resolve().parents[3]))
from tools.archive_layout import archive_bucket

DAY = timedelta(days=1)
HOUR = timedelta(hours=1)
MIN = timedelta(minutes=1)
AS_OF = datetime(2028, 3, 16, 23, 59, tzinfo=UTC)
ROLLOVER = datetime(2028, 3, 1, tzinfo=UTC)
RECENT = AS_OF.replace(hour=10, minute=0)
WINDOWS = {
    "narrow": (RECENT, RECENT + 5 * MIN),
    "boundary": (ROLLOVER - 5 * MIN, ROLLOVER + 5 * MIN),
    "wide": (ROLLOVER - 4 * DAY, AS_OF + MIN),
}
FIXED = ("native", "file", "groups", "group_only", "branches", "coverage_check", "group_only_compacted")
ROUTES = (*FIXED, "selected")
PROJECTION = "id,msg,evidence"
GROUP_ROWS = 16


def source_rows():
    # Sparse historical hours and two complete recent UTC dates. Include hits at both endpoints.
    hours = []
    for offset in (-4, -2, -1, 0, 2, 6, 7, 11):
        hours.extend(ROLLOVER + offset * DAY + hour * HOUR for hour in (0, 8, 23))
    hours.extend(RECENT.replace(hour=0) - DAY + hour * HOUR for hour in range(48))
    rng = Random(308)
    rows = []
    for h, hour in enumerate(hours):
        for tick in range(60):
            ts = hour + tick * MIN
            msg = "common " + rng.randbytes(8).hex()
            if ts in (*WINDOWS["boundary"], ROLLOVER, *WINDOWS["narrow"]) or (h % 7 == 3 and tick == 9):
                msg = "alert 42/v2/19"
            elif tick == 17 and h % 4 == 1:
                msg = "missing digits /v1/19"
            elif tick == 47:
                msg = "private 9/v1/7"
            rows.append(
                {
                    "id": len(rows),
                    "event_time": ts,
                    "tenant": "b" if tick == 47 else "a",
                    "msg": msg,
                    "evidence": rng.randbytes(96).hex(),
                }
            )
    return rows


def multiset(rows):
    return sorted((r["id"], r["msg"], r["evidence"]) for r in rows)


def oracle(rows, window):
    start, end = WINDOWS[window]
    return multiset(
        r
        for r in rows
        if r["tenant"] == "a"
        and start <= r["event_time"] < end
        and re.search(PATTERN, r["msg"], flags=re.ASCII)
    )


def milliseconds(start):
    return (perf_counter() - start) * 1000


def read_object(fs, uri):
    with fs.open_input_file(uri.removeprefix("s3://")) as obj:
        if obj.size() > 16 << 20:
            raise ValueError("Fixture object exceeds read limit")
        return obj.read()


def write_object(fs, uri, data):
    with fs.open_output_stream(uri.removeprefix("s3://")) as out:
        out.write(data)


class Layout:
    def __init__(self, name, catalog, root, store, cli):
        self.name, self.root, self.store, self.cli = name, root, store, cli
        self.writer, self.reader = store.filesystem(False), store.filesystem(True)
        self.table = catalog.create_table("trial." + name, schema=DATA_SCHEMA)
        transform = DayTransform() if name == "daily" else MonthTransform()
        with self.table.update_spec() as edit:
            edit.add_field("event_time", transform, "event_partition")
        self.schema = self.table.schema()
        self.arrow_schema = self.schema.as_arrow()
        self.uuid = str(self.table.metadata.table_uuid)
        self.msg_id = self.schema.find_field("msg").field_id
        self.clock_id = self.schema.find_field("event_time").field_id
        self.column = ["--column", "msg", "--field-id", self.msg_id]
        self.binding = [
            "--table-uuid",
            self.uuid,
            *self.column,
            "--guard",
            "event_time",
            "--guard-type",
            "timestamp_us_utc",
            "--guard-field-id",
            self.clock_id,
        ]
        self.buckets = {}
        self.report = {"uuid": self.uuid, "spec": str(self.table.spec()), "snapshots": {}, "indexes": {}}

    def run_cli(self, *args):
        return subprocess.check_output([str(self.cli), *map(str, args)], text=True).strip()

    def write_parquet(self, bucket, rows):
        uri = f"{self.table.location()}/data/{len(self.buckets):03}-{bucket[0]}.parquet"
        arrow = pa.Table.from_pylist(
            sorted(rows, key=lambda r: (r["event_time"], r["id"])), schema=self.arrow_schema
        )
        stream = pa.BufferOutputStream()
        pq.write_table(
            arrow,
            stream,
            compression="zstd",
            row_group_size=GROUP_ROWS,
            use_dictionary=["tenant"],
            write_statistics=True,
        )
        data = stream.getvalue()
        write_object(self.writer, uri, data)
        self.buckets[uri] = bucket
        return uri, len(data)

    def ingest(self, rows):
        by_hour = defaultdict(list)
        for row in rows:
            by_hour[row["event_time"].replace(minute=0)].append(row)
        start = perf_counter()
        objects = [self.write_parquet(("hour", hour), batch) for hour, batch in by_hour.items()]
        self.table.add_files([uri for uri, _ in objects])
        self.report["ingest"] = {
            "wall_ms": milliseconds(start),
            "files": len(objects),
            "parquet_bytes": sum(size for _, size in objects),
        }

    def compact(self):
        start = perf_counter()
        before = self.store.counts()
        grouped = defaultdict(list)
        tasks = list(self.table.scan().plan_files())
        for task in tasks:
            assert not task.delete_files  # Append-only fixture.
            _, ts = self.buckets[task.file.file_path]
            target = (
                ("day", ts.replace(hour=0, minute=0)) if self.name == "daily" else archive_bucket(ts, AS_OF)
            )
            grouped[target].append(task.file)
        replaced = written = written_bytes = 0
        with self.table.transaction() as transaction, transaction.update_snapshot().overwrite() as change:
            for bucket, files in grouped.items():
                if len(files) == 1 and self.buckets[files[0].file_path] == bucket:
                    continue
                records = []
                for f in files:
                    data = read_object(self.reader, f.file_path)
                    records.extend(pq.ParquetFile(pa.BufferReader(data)).read().to_pylist())
                    change.delete_data_file(f)
                path, size = self.write_parquet(bucket, records)
                change.append_data_file(parquet_file_to_data_file(self.table.io, self.table.metadata, path))
                replaced += len(files)
                written += 1
                written_bytes += size
        io = dict(self.store.counts() - before)
        assert replaced and written and io["parquet.bytes"] > 0
        return {
            "wall_ms": milliseconds(start),
            "replaced": replaced,
            "written": written,
            "parquet_written_bytes": written_bytes,
            "read_io": io,
        }

    def pin(self, stage):
        snap = self.table.current_snapshot()
        files = sorted(
            (t.file for t in self.table.scan(snapshot_id=snap.snapshot_id).plan_files()),
            key=lambda f: f.file_path,
        )
        paths = [f.file_path for f in files]
        assert len(paths) == len(set(paths))
        pin = {
            "metadata": self.table.metadata_location,
            "snapshot": snap.snapshot_id,
            "sequence": snap.sequence_number,
            "files": len(files),
            "parquet_bytes": sum(f.file_size_in_bytes for f in files),
            "tiers": dict(Counter(self.buckets[p][0] for p in paths)),
        }
        self.report["snapshots"][stage] = pin
        return pin, paths

    def refresh(self, stage, pin, paths):
        start = perf_counter()
        indexes, costs = {}, {}
        for kind in ("file", "groups", "compacted"):
            before = self.store.counts()
            tick = perf_counter()
            inputs = (
                paths
                if kind != "compacted"
                else [p for p in paths if archive_bucket(self.buckets[p][1], AS_OF)[0] != "hour"]
            )
            refs = []
            for i, uri in enumerate(inputs):
                local = self.root / f"index-input-{i}.parquet"
                local.write_bytes(read_object(self.reader, uri))
                refs.append(f"{local}={uri}")
            path = self.root / "built.puffin"
            opts = ["index", *self.column] if kind == "file" else ["index-groups", *self.binding]
            self.run_cli(
                *opts,
                "--views",
                "raw",
                "--out",
                path,
                "--snapshot-id",
                pin["snapshot"],
                "--sequence-number",
                pin["sequence"],
                *refs,
            )
            data = path.read_bytes()
            digest = sha256(data).hexdigest()
            write_object(self.writer, f"s3://{BUCKET}/indexes/{digest}.puffin", data)
            indexes[kind] = {"sha256": digest, "bytes": len(data), "files": len(inputs)}
            costs[kind] = {
                **indexes[kind],
                "refresh_ms": milliseconds(tick),
                "read_io": dict(self.store.counts() - before),
            }
        assert 0 < indexes["compacted"]["files"] < 32
        if self.name == "tiered":
            assert indexes["groups"]["files"] >= 32
        directory = json.dumps(
            {"uuid": self.uuid, "snapshot": pin["snapshot"], "binding": self.binding, "indexes": indexes}
        ).encode()
        digest = sha256(directory).hexdigest()
        write_object(self.writer, f"s3://{BUCKET}/indexes/{digest}.json", directory)
        self.report["indexes"][stage] = {
            "total_ms": milliseconds(start),
            "sidecars": costs,
            "directory_sha256": digest,
            "directory_bytes": len(directory),
        }
        return digest

    def inventory(self, pin):
        snapshot = StaticTable.from_metadata(pin["metadata"], properties=self.store.properties(True))
        assert (
            str(snapshot.metadata.table_uuid) == self.uuid
            and snapshot.current_snapshot().snapshot_id == pin["snapshot"]
        )
        bounds = {}
        for task in snapshot.scan(snapshot_id=pin["snapshot"]).plan_files():
            f = task.file
            lower, upper = ((values or {}).get(self.clock_id) for values in (f.lower_bounds, f.upper_bounds))
            bounds[f.file_path] = None
            if lower and upper and len(lower) == len(upper) == 8:
                pair = tuple(int.from_bytes(b, "little", signed=True) for b in (lower, upper))
                if pair[0] <= pair[1]:
                    bounds[f.file_path] = pair
        return bounds

    def prepare(self, route, window, pin, directory_digest, index_snapshot):
        lo, hi = map(us, WINDOWS[window])
        where = f"tenant='a' AND event_time >= {endpoint(lo)} AND event_time < {endpoint(hi)}"
        exact = f"match(msg, {quote(PATTERN)})"
        base = f"SELECT {PROJECTION} FROM {self.name} WHERE ({where}) AND ({exact})"
        if route == "native" or (route == "selected" and hi - lo <= 3600_000_000):
            return base, {"chosen": "native"}
        directory = read_object(self.reader, f"s3://{BUCKET}/indexes/{directory_digest}.json")
        assert sha256(directory).hexdigest() == directory_digest
        manifest = json.loads(directory)
        assert (manifest["uuid"], manifest["snapshot"]) == (self.uuid, index_snapshot)
        assert manifest["binding"] == self.binding
        indexes = manifest["indexes"]
        if route == "selected":
            route = "group_only_compacted" if "compacted" in indexes else "native"
            if route == "native":
                return base, {"chosen": route}
        details = {"chosen": route}

        def fetch(kind):
            digest = indexes[kind]["sha256"]
            data = read_object(self.reader, f"s3://{BUCKET}/indexes/{digest}.puffin")
            assert sha256(data).hexdigest() == digest and len(data) == indexes[kind]["bytes"]
            path = self.root / f"read-{kind}.puffin"
            path.write_bytes(data)
            return path

        match = ["--kind", "regex", "--view", "raw", "--pattern", PATTERN]
        if route in ("group_only", "group_only_compacted", "coverage_check"):
            mode = "compacted" if route == "group_only_compacted" else "groups"
            sql_mode = "branches" if route == "coverage_check" else "search"
            group = json.loads(
                self.run_cli(
                    "plan-groups",
                    fetch(mode),
                    *self.binding,
                    *match,
                    "--start-us",
                    lo,
                    "--end-us",
                    hi,
                    "--range-sql",
                    sql_mode,
                )
            )
            branches = group["branches"]
            if sql_mode == "search":
                assert group["match_sql"] == exact
            elif not group["full_scan"]:
                bounded = {f["path"] for f in group["files"] if f["ranges"] is not None}
                if self.inventory(pin).keys() <= bounded:
                    assert branches[0].startswith("_path NOT IN (")
                    branches = branches[1:] or ["0"]
                    details["proved_complete"] = True
            details.update(full_scan=group["full_scan"], covered_files=indexes[mode]["files"])
            return " UNION ALL ".join(f"{base} AND ({branch})" for branch in branches), details

        file_sql = self.run_cli(
            "sql",
            fetch("file"),
            *match,
            "--table",
            self.name,
            "--where",
            where,
            "--select",
            PROJECTION + ",_path,event_time",
        ).rstrip(";")
        base = f"SELECT {PROJECTION} FROM ({file_sql})"
        if route == "file":
            return base, details
        mode = "branches" if route == "branches" else "off"
        plan = json.loads(
            self.run_cli(
                "plan-groups",
                fetch("groups"),
                *self.binding,
                *match,
                "--start-us",
                lo,
                "--end-us",
                hi,
                "--range-sql",
                mode,
            )
        )
        details.update(full_scan=plan["full_scan"], covered_files=indexes["groups"]["files"])
        if route == "branches":
            return " UNION ALL ".join(f"{base} WHERE ({branch})" for branch in plan["branches"]), details
        assert route == "groups"
        return f"{base} WHERE ({inventory_guard(plan, self.inventory(pin), lo, hi)})", details


def verify_source(layout, engine, pin, paths, records):
    sql = f"SELECT id,toUnixTimestamp64Micro(event_time) AS ts,tenant,msg,evidence,_path FROM {layout.name}"
    rows = execute(engine, sql, {"iceberg_snapshot_id": pin["snapshot"]})["data"]
    assert {r["_path"] for r in rows} == set(paths)
    expected = sorted((r["id"], us(r["event_time"]), r["tenant"], r["msg"], r["evidence"]) for r in records)
    assert sorted((r["id"], r["ts"], r["tenant"], r["msg"], r["evidence"]) for r in rows) == expected


def sample(layout, engine, stage, pin, digest, indexed_at, window, expected, route, round_id, cache):
    before = layout.store.counts()
    start = perf_counter()
    hit = route in cache
    if not hit:
        cache[route] = layout.prepare(route, window, pin, digest, indexed_at)
    sql, details = cache[route]
    planned = perf_counter()
    result = execute(engine, sql, {"iceberg_snapshot_id": pin["snapshot"]})
    elapsed = milliseconds(start)
    io = dict(layout.store.counts() - before)
    actual = multiset(result["data"])
    assert actual == expected, (layout.name, stage, window, route)
    if details["chosen"] == "native" or hit:
        assert io.get("puffin.requests", 0) == 0
    else:
        assert io["puffin.bytes"] > 0
    if layout.name == "tiered" and details.get("covered_files", 0) >= 32:
        assert details["full_scan"]
    if details["chosen"] == "group_only_compacted":
        assert not details["full_scan"]
    return dict(
        layout=layout.name,
        stage=stage,
        snapshot=pin["snapshot"],
        window=window,
        route=route,
        round=round_id,
        cache="repeat" if hit else "first",
        total_ms=elapsed,
        plan_ms=(planned - start) * 1000,
        hits=len(actual),
        query_id=result["query_id"],
        sql_sha256=sha256(sql.encode()).hexdigest(),
        io=io,
        **details,
    )


def benchmark(root, service, cli):
    records = source_rows()
    expected = {w: oracle(records, w) for w in WINDOWS}
    assert all(expected.values())
    report = {
        "service": service,
        "engine_image": ENGINE_IMAGE,
        "storage_image": STORE_IMAGE,
        "cli_sha256": sha256(cli.read_bytes()).hexdigest(),
        "as_of": AS_OF.isoformat(),
        "windows_us": {k: list(map(us, v)) for k, v in WINDOWS.items()},
        "pattern": PATTERN,
        "rows": len(records),
        "group_rows": GROUP_ROWS,
        "samples": [],
        "layouts": {},
        "selection": "For this fixed rare RE2: <=1h native; otherwise fetch the bound directory "
        "and use compacted group coverage when present. Exact repeats reuse that SQL.",
    }
    with storage() as store, server(root) as (engine, version):
        report["engine"] = version
        catalog = SqlCatalog(
            "trial",
            uri=f"sqlite:///{root}/layout.db",
            warehouse=f"s3://{BUCKET}/wh",
            **store.properties(False),
        )
        catalog.create_namespace("trial")
        layouts = [Layout(name, catalog, root, store, cli) for name in ("daily", "tiered")]
        if service == 2:
            layouts.reverse()
        states = {}
        for layout in layouts:
            report["layouts"][layout.name] = layout.report
            layout.ingest(records)
            layout.pin("hourly")
            layout.report["initial_rewrite"] = layout.compact()
            pin, paths = layout.pin("base")
            if layout.name == "tiered":
                assert pin["tiers"]["hour"] == 48 and {"week", "month"} <= pin["tiers"].keys()
            digest = layout.refresh("base", pin, paths)
            states[layout.name] = pin, digest
            url = store.properties(True)["s3.endpoint"] + "/" + layout.table.location().removeprefix("s3://")
            execute(
                engine,
                f"CREATE TABLE {layout.name} ENGINE=IcebergS3({quote(url)},{quote(store.key)},"
                f"{quote(store.secret)})",
                output=False,
            )
            verify_source(layout, engine, pin, paths, records)
        samples = report["samples"]
        for round_id in range(2):
            for window_no, window in enumerate(WINDOWS):
                ordered = layouts if (round_id + window_no) % 2 == 0 else list(reversed(layouts))
                caches = {layout.name: {} for layout in layouts}
                for repeat in range(2):
                    start = (service + window_no + repeat) % len(ROUTES)
                    order = ROUTES[start:] + ROUTES[:start]
                    for route in reversed(order) if round_id else order:
                        for layout in ordered:
                            pin, digest = states[layout.name]
                            samples.append(
                                sample(
                                    layout,
                                    engine,
                                    "base",
                                    pin,
                                    digest,
                                    pin["snapshot"],
                                    window,
                                    expected[window],
                                    route,
                                    round_id,
                                    caches[layout.name],
                                )
                            )
        duplicate = next(r for r in records if r["event_time"] == ROLLOVER - 5 * MIN)
        late = [duplicate, dict(duplicate, id=-1, msg="late 8/v1/21")]
        updated = records + late
        wanted = oracle(updated, "boundary")
        assert len(wanted) == len(expected["boundary"]) + len(late)
        for layout in layouts:
            base, digest = states[layout.name]
            arrival = perf_counter()
            uri, size = layout.write_parquet(("delta", duplicate["event_time"]), late)
            layout.table.add_files([uri])
            committed = perf_counter()
            # Pin immediately and read through the old compacted sidecar's unknown-file branch.
            stale_pin = {"snapshot": layout.table.current_snapshot().snapshot_id}
            samples.append(
                sample(
                    layout,
                    engine,
                    "late",
                    stale_pin,
                    digest,
                    base["snapshot"],
                    "boundary",
                    wanted,
                    "group_only_compacted",
                    0,
                    {},
                )
            )
            lag = {
                "event_age_us": us(AS_OF) - us(duplicate["event_time"]),
                "append_bytes": size,
                "append_ms": (committed - arrival) * 1000,
                "commit_to_verified_ms": milliseconds(committed),
            }
            pin, paths = layout.pin("late")
            verify_source(layout, engine, pin, paths, updated)
            for route in FIXED:
                if route != "group_only_compacted":
                    samples.append(
                        sample(
                            layout,
                            engine,
                            "late",
                            pin,
                            digest,
                            base["snapshot"],
                            "boundary",
                            wanted,
                            route,
                            0,
                            {},
                        )
                    )
            layout.report["late_rewrite"] = layout.compact()
            pin, paths = layout.pin("reconciled")
            assert uri not in paths
            samples.append(
                sample(
                    layout,
                    engine,
                    "stale_after_rewrite",
                    pin,
                    digest,
                    base["snapshot"],
                    "boundary",
                    wanted,
                    "group_only_compacted",
                    0,
                    {},
                )
            )
            refreshed = layout.refresh("reconciled", pin, paths)
            lag["commit_to_directory_published_ms"] = milliseconds(committed)
            layout.report["late_visibility"] = lag
            verify_source(layout, engine, pin, paths, updated)
            for route in FIXED:
                samples.append(
                    sample(
                        layout,
                        engine,
                        "refreshed",
                        pin,
                        refreshed,
                        pin["snapshot"],
                        "boundary",
                        wanted,
                        route,
                        0,
                        {},
                    )
                )
        execute(engine, "SYSTEM FLUSH LOGS", output=False)
        ids = ",".join(quote(s["query_id"]) for s in samples)
        sql = (
            "SELECT query_id,query_duration_ms,read_rows,read_bytes,ProfileEvents['ParquetReadRowGroups'] "
            "AS groups FROM system.query_log WHERE type='QueryFinish' AND query_id IN (" + ids + ")"
        )
        logged = {r["query_id"]: r for r in execute(engine, sql)["data"]}
        assert len(samples) == len(logged)
        for row in samples:
            row.update(logged[row["query_id"]])
    return report


def summary(report):
    lines = [
        "## UTC archive layouts",
        "",
        "Median request time in milliseconds includes rendering SQL, object reads, execution and decoding.",
        "",
        "| Layout | Window | Route | First ms | Repeat ms | Repeat groups |",
        "| --- | --- | --- | ---: | ---: | ---: |",
    ]
    for name in report["layouts"]:
        for window in WINDOWS:
            for route in ROUTES:
                cell = [
                    s
                    for s in report["samples"]
                    if (s["layout"], s["stage"], s["window"], s["route"]) == (name, "base", window, route)
                ]
                first = [s["total_ms"] for s in cell if s["cache"] == "first"]
                repeat = [s for s in cell if s["cache"] == "repeat"]
                assert len(first) == len(repeat) == 2
                lines.append(
                    f"| {name} | {window} | {route} | {median(first):.1f} | "
                    f"{median(s['total_ms'] for s in repeat):.1f} | {median(s['groups'] for s in repeat)} |"
                )
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--wc-lake", required=True, type=Path)
    parser.add_argument("--service", required=True, type=int, choices=(1, 2))
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as temp:
        result = benchmark(Path(temp), args.service, args.wc_lake.resolve())
    markdown = summary(result)
    args.output.mkdir(parents=True, exist_ok=True)
    (args.output / "layout-results.json").write_text(json.dumps(result, indent=2) + "\n")
    (args.output / "layout-summary.md").write_text(markdown)
    print(markdown)
