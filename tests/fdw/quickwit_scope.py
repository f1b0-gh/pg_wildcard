"""Qualify PostgreSQL integer-qual and witnessed native-split pruning on NASA originals."""

import argparse
import gzip
import itertools
import json
import os
import time
import uuid
from pathlib import Path
from statistics import median

import psycopg
from psycopg import sql
from psycopg.types.json import Jsonb
from quickwit import Index, antalya_table, check, data_set, gram_document, pg_run

MIN = -(2**63)
MAX = 2**63 - 1
HOLES = {-15, -9, -1, 0, 1, 2, 4}
PATTERN = "*HTTP*"


def fixture(trace):
    with gzip.open(trace, "rb") as f:
        lines = list(itertools.islice(f, 3200))
    check(len(lines) == 3200, "missing source rows")
    ids = list(range(-1599, 1601))
    ids[0], ids[-1] = MIN, MAX
    rows = {
        oid: line.removesuffix(b"\n").decode("ascii")
        for oid, line in zip(ids, lines, strict=True)
    }
    return rows, {oid: i // 32 for i, oid in enumerate(ids)}


def publish(idx, mapping, rows, parts):
    config = json.loads(mapping.read_bytes())
    config["index_id"] = idx.index
    doc = config["doc_mapping"]
    doc["field_mappings"].append({"name": "partition", "type": "u64", "fast": True})
    doc.update(partition_key="partition", max_num_partitions=200)
    config["indexing_settings"] = {
        "commit_timeout_secs": 300,
        "merge_policy": {"type": "no_merge"},
    }
    idx.request("POST", "indexes", json=config)
    try:
        # The independent complete ownership proof must also work for the split
        # containing this deliberately corrupted term projection.
        idx.ingest_documents(
            dict(gram_document(i, m, -1000), partition=parts[i])
            for i, m in rows.items()
            if i not in HOLES
        )
        check(len(idx.binding()[1]) == 100, "expected 100 independent split partitions")
    except BaseException:
        idx.request("DELETE", "indexes/" + idx.index)
        raise


def storage_counters(idx):
    """Sample the private Quickwit process' object-store counters outside SQL timing."""
    response = idx.client.get(idx.base + "/metrics", timeout=10)
    response.raise_for_status()
    fields = {
        "quickwit_storage_object_storage_gets_total": "gets",
        "quickwit_storage_object_storage_download_num_bytes": "download_bytes",
        "quickwit_storage_object_storage_puts_total": "puts",
        "quickwit_storage_object_storage_upload_num_bytes": "upload_bytes",
    }
    counters = {}
    requests = 0
    actions = 0
    for line in response.text.splitlines():
        if line.startswith("#") or " " not in line:
            continue
        name, value = line.rsplit(" ", 1)
        if name in fields:
            counters[fields[name]] = int(value)
        if name.startswith(
            "quickwit_storage_object_storage_request_duration_seconds_count{action="
        ):
            requests += int(value)
            actions += 1
    check(
        len(counters) == len(fields) and actions,
        "missing Quickwit object-store counters",
    )
    counters["requests"] = requests
    return counters


def storage_delta(before, after):
    delta = {k: after[k] - v for k, v in before.items()}
    check(
        all(v >= 0 for v in delta.values()),
        "object-store counters reset during SQL qualification",
    )
    return delta


def exercise(db, generation, table, rows, antalya, repeats, idx):
    uname = sql.Identifier(generation)
    pattern = sql.Literal(PATTERN)

    def statement(condition, source=table):
        return sql.SQL(
            "SELECT occurrence_id FROM {} WHERE wc_match(message,{},'raw') AND ({}) ORDER BY occurrence_id"
        ).format(source, pattern, condition)

    def plan(stmt):
        tree = db.execute(sql.SQL("EXPLAIN (ANALYZE,FORMAT JSON) ") + stmt).fetchone()[
            0
        ][0]["Plan"]
        pending = [tree]
        while pending:
            node = pending.pop()
            if node["Node Type"] == "Foreign Scan":
                return node
            pending.extend(node.get("Plans", []))
        return tree

    def verify(condition):
        qry = statement(sql.SQL(condition))
        oracle = db.execute(
            sql.SQL(
                "SELECT occurrence_id FROM wildcard_qw.original WHERE generation={} AND wc_match(message,{},'raw') AND ({}) ORDER BY occurrence_id"
            ).format(sql.Literal(generation), pattern, sql.SQL(condition))
        )
        expected = [r[0] for r in oracle]
        check(
            pg_run(db, qry)[0] == expected,
            "scoped result differs from local exact scan",
        )
        return qry, expected, plan(qry)

    before_seal = storage_counters(idx)
    start = time.perf_counter_ns()
    covered = db.execute(
        "SELECT wc_quickwit_seal(%s::regclass)", [generation + ".logs"]
    ).fetchone()[0]
    seal_ms = (time.perf_counter_ns() - start) / 1e6
    seal_storage = storage_delta(before_seal, storage_counters(idx))
    receipt_bytes, ownership_pages = db.execute(
        "SELECT octet_length((binding::jsonb#>'{native,id_ranges}')::text),(binding::jsonb#>>'{native,ownership_pages}')::bigint FROM wildcard_qw.manifest WHERE generation=%s",
        [generation],
    ).fetchone()
    _whole, all_ids, unscoped = verify("true")
    clause = "occurrence_id >= (-319)::bigint AND occurrence_id <= 0::bigint"
    scoped, ids, window = verify(clause)
    check(
        unscoped["Quickwit selected splits"] == 100
        and window["Quickwit selected splits"] == 10,
        "scope must narrow 100 splits to ten",
    )
    check(
        window["Occurrence ID lower bound"] == -319
        and window["Occurrence ID upper bound"] == 0
        and set(ids) & HOLES,
        "scope lost the uncovered rows",
    )
    _, reverse, reverse_plan = verify(
        "(-319)::smallint <= occurrence_id AND 0::bigint >= occurrence_id"
    )
    check(
        reverse == ids and reverse_plan["Quickwit selected splits"] == 10,
        "commuted cross-type scope differs",
    )
    check(window["Originals returned"] <= 320, "uncovered projection ignored ID scope")
    _, hidden_only, empty_remote = verify("occurrence_id BETWEEN -1 AND 2")
    check(
        hidden_only
        and set(hidden_only) <= HOLES
        and empty_remote["Quickwit selected splits"] == 0
        and empty_remote["Quickwit native pages"] == 0,
        "scope skipped uncovered originals in the gap between split ranges",
    )
    originals_only = sql.SQL(
        "SELECT occurrence_id FROM {} WHERE {} ORDER BY occurrence_id"
    ).format(table, sql.SQL(clause))
    plain = plan(originals_only)
    check(
        pg_run(db, originals_only)[0] == sorted(i for i in rows if -319 <= i <= 0)
        and plain["Quickwit pages"] == 0
        and plain["Originals returned"] == 320,
        "plain local projection did not retain the scope",
    )
    with db.transaction() as tx:
        db.execute(
            sql.SQL(
                "ALTER FOREIGN TABLE {} OPTIONS (SET transport 'compact', SET page_size '1024')"
            ).format(table)
        )
        check(
            pg_run(db, scoped)[0] == ids
            and plan(scoped)["Quickwit transport"] == "compact IDs",
            "REST scoped hydration differs",
        )
        raise psycopg.Rollback(tx)
    # Crossing both ends of a boundary split must still exclude its other rows.
    _, _, boundary = verify("occurrence_id > -320 AND occurrence_id < -314")
    check(boundary["Quickwit selected splits"] == 1, "boundary split was not pruned")
    extreme = {}
    for v in (MIN, MAX):
        _, matches, node = verify(f"occurrence_id = '{v}'::bigint")
        check(
            node["Quickwit selected splits"] == 1,
            "signed extreme selected the wrong split",
        )
        extreme[str(v)] = matches
    for condition in (
        f"occurrence_id < '{MIN}'::bigint",
        f"occurrence_id > '{MAX}'::bigint",
        "occurrence_id>1 AND occurrence_id<0",
    ):
        _, empty, node = verify(condition)
        check(
            not empty and node.get("Quickwit pages", 0) == 0,
            "impossible bounds must be empty",
        )
    _, _, disjunction = verify("occurrence_id BETWEEN -319 AND 0 OR occurrence_id=1234")
    check(
        disjunction["Quickwit selected splits"] == 100,
        "a disjunction was narrowed unsafely",
    )
    # An operator with the builtin spelling and identical argument types has
    # no pruning authority outside PostgreSQL's integer btree operator family.
    db.execute(
        sql.SQL(
            "CREATE FUNCTION {}.always_true(bigint,bigint) RETURNS boolean LANGUAGE plpgsql IMMUTABLE AS 'BEGIN RETURN true; END'"
        ).format(uname)
    )
    db.execute(
        sql.SQL(
            "CREATE OPERATOR {}.< (FUNCTION={}.always_true,LEFTARG=bigint,RIGHTARG=bigint)"
        ).format(uname, uname)
    )
    _, unknown, node = verify(f"occurrence_id OPERATOR({generation}.<) 0::bigint")
    check(
        unknown == all_ids and node["Quickwit selected splits"] == 100,
        "custom operator restricted originals",
    )
    db.execute("SET plan_cache_mode=force_generic_plan")
    try:
        db.execute(
            sql.SQL("PREPARE scope_param(bigint) AS ")
            + statement(sql.SQL("occurrence_id=$1"))
        )
        generic = plan(sql.SQL("EXECUTE scope_param(-15)"))
        check(
            generic["Quickwit selected splits"] == 100
            and [r[0] for r in db.execute("EXECUTE scope_param(-15)")]
            == [i for i in ids if i == -15],
            "generic parameter assumed constant",
        )
    finally:
        db.execute("DEALLOCATE scope_param")
        db.execute("RESET plan_cache_mode")
    db.execute("SET enable_material=off")
    try:
        repeated = sql.SQL(
            "SELECT count(*) FROM (VALUES(0),(1)) x(k) CROSS JOIN LATERAL (SELECT occurrence_id FROM {} WHERE wc_match(message,{},'raw') AND ({}) AND occurrence_id%2=x.k OFFSET 0) h"
        ).format(table, pattern, sql.SQL(clause))
        expected = sum(
            i % 2 == 0 for i in ids
        )  # PostgreSQL signed remainder yields -1 for a negative odd ID.
        rescan_plan = plan(repeated)
        check(
            rescan_plan["Actual Loops"] == 2
            and db.execute(repeated).fetchone()[0] == expected,
            "scoped rescan lost local rows",
        )
    finally:
        db.execute("RESET enable_material")
    ranges = db.execute(
        "SELECT binding::jsonb#>'{native,id_ranges}' FROM wildcard_qw.manifest WHERE generation=%s",
        [generation],
    ).fetchone()[0]
    check(len(ranges) == 100, "publisher did not witness all split extrema")
    swapped = [
        dict(item, split=ranges[(i + 1) % len(ranges)]["split"])
        for i, item in enumerate(ranges)
    ]
    degraded = {}
    for variant, receipts in (("legacy", []), ("stale", swapped)):
        with db.transaction() as tx:
            db.execute(
                "UPDATE wildcard_qw.manifest SET binding=jsonb_set(binding::jsonb,'{native,id_ranges}',%s)::text WHERE generation=%s",
                [Jsonb(receipts), generation],
            )
            degraded[variant] = plan(scoped)
            check(
                degraded[variant]["Quickwit selected splits"] == 100
                and pg_run(db, scoped)[0] == ids,
                variant + " range evidence excluded a live split",
            )
            raise psycopg.Rollback(tx)
    with db.transaction() as tx:
        role = sql.Identifier(generation + "_reader")
        db.execute(sql.SQL("CREATE ROLE {}").format(role))
        db.execute(
            sql.SQL("GRANT USAGE ON SCHEMA {},wildcard_qw TO {}").format(uname, role)
        )
        db.execute(
            sql.SQL(
                "GRANT SELECT ON {},wildcard_qw.original,wildcard_qw.manifest TO {}"
            ).format(table, role)
        )
        db.execute(sql.SQL("CREATE USER MAPPING FOR {} SERVER {}").format(role, uname))
        db.execute("ALTER TABLE wildcard_qw.original ENABLE ROW LEVEL SECURITY")
        db.execute(
            sql.SQL(
                "CREATE POLICY evens ON wildcard_qw.original TO {} USING (occurrence_id%2=0)"
            ).format(role)
        )
        db.execute(sql.SQL("SET LOCAL ROLE {}").format(role))
        check(
            pg_run(db, scoped)[0] == [i for i in ids if i % 2 == 0]
            and plan(scoped)["Quickwit pages"] == 0,
            "RLS did remote work or exposed hidden rows",
        )
        raise psycopg.Rollback(tx)
    # Use the same ordered predicate and cursor across every engine. The
    # rotations put each arm in each position every four blocks.
    samples = {"scoped_receipts": [], "unscoped_receipts": []}
    if antalya:
        samples.update(compact=[], antalya=[])
    routes = list(samples)
    plans = {"unbounded": unscoped, "scoped": window, **degraded}
    for block in range(repeats):
        shift = block % len(routes)
        for position, route in enumerate(routes[shift:] + routes[:shift]):
            with db.transaction() as tx:
                if route == "unscoped_receipts":
                    db.execute(
                        "UPDATE wildcard_qw.manifest SET binding=(binding::jsonb#-'{native,id_ranges}')::text WHERE generation=%s",
                        [generation],
                    )
                elif route == "compact":
                    db.execute(
                        sql.SQL(
                            "ALTER FOREIGN TABLE {} OPTIONS (SET transport 'compact')"
                        ).format(table)
                    )
                qry = (
                    statement(sql.SQL(clause), antalya)
                    if route == "antalya"
                    else scoped
                )
                if block == 0:
                    plans[route] = plan(qry)
                check(pg_run(db, qry)[0] == ids, "warm scope differs for " + route)
                before_sql = storage_counters(idx)
                start = time.perf_counter_ns()
                got, first = pg_run(db, qry)
                end = time.perf_counter_ns()
                io = storage_delta(before_sql, storage_counters(idx))
                check(got == ids, "timed scope differs for " + route)
                samples[route].append(
                    {
                        "block": block,
                        "position": position,
                        "object_storage": io,
                        "first_ms": (first - start) / 1e6,
                        "all_ms": (end - start) / 1e6,
                    }
                )
                raise psycopg.Rollback(tx)
    return {
        "source_rows": len(rows),
        "covered_rows": covered,
        "seal_object_storage": seal_storage,
        "range_receipts_json_bytes": receipt_bytes,
        "ownership_pages": ownership_pages,
        "seal_ms": seal_ms,
        "sealed_splits": 100,
        "unbounded_ids": len(all_ids),
        "scoped_ids": len(ids),
        "holes": sorted(HOLES),
        "scope": [-319, 0],
        "selected_before": unscoped["Quickwit selected splits"],
        "selected_after": window["Quickwit selected splits"],
        "boundary_selected": boundary["Quickwit selected splits"],
        "gap_only_ids": hidden_only,
        "gap_only_pages": empty_remote["Quickwit native pages"],
        "extremes": extreme,
        "legacy_and_stale_widened": True,
        "rls": True,
        "generic_parameter": True,
        "rest_scope": True,
        "local_scope": True,
        "custom_operator": True,
        "rescan": True,
        "plans": plans,
        "samples": samples,
        "median_ms": {
            route: {k: median(x[k] for x in sample) for k in ("first_ms", "all_ms")}
            for route, sample in samples.items()
        },
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("url", "pg-url", "pg-leaf-url"):
        parser.add_argument("--" + key, required=True)
    for key in ("trace", "mapping", "output"):
        parser.add_argument("--" + key, required=True, type=Path)
    parser.add_argument("--existing-index")
    parser.add_argument(
        "--pg-antalya-url",
        help="Optional actual Antalya URL for the same PostgreSQL cursor comparison",
    )
    parser.add_argument(
        "--antalya-terminal", choices=("flush_first", "in_band"), default="in_band"
    )
    parser.add_argument("--repeats", type=int, choices=range(1, 33), default=8)
    args = parser.parse_args()
    rows, parts = fixture(args.trace)
    idx = Index(args.url, args.existing_index or "wc-pg-scope-" + uuid.uuid4().hex[:12])
    try:
        publication_storage = None
        if not args.existing_index:
            before_publish = storage_counters(idx)
            publish(idx, args.mapping, rows, parts)
            publication_storage = storage_delta(before_publish, storage_counters(idx))
        try:
            with psycopg.connect(os.environ["PG_DSN"], autocommit=True) as db:
                db.execute("CREATE EXTENSION IF NOT EXISTS pg_wildcard")
                with (
                    data_set(db, idx, args.pg_url, rows, 128, args.pg_leaf_url) as (
                        generation,
                        table,
                    ),
                    antalya_table(db, args, generation, rows) as antalya,
                ):
                    proof = exercise(
                        db, generation, table, rows, antalya, args.repeats, idx
                    )
                    proof["publication_object_storage"] = publication_storage
                    proof["antalya_terminal"] = (
                        args.antalya_terminal if antalya else None
                    )
                    args.output.write_text(json.dumps(proof, indent=2) + "\n")
        finally:
            if not args.existing_index:
                idx.request("DELETE", "indexes/" + idx.index)
    finally:
        idx.client.close()


if __name__ == "__main__":
    main()
