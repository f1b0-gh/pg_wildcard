"""Qualify a PG19 quickwit_fdw package on one private live Quickwit index.

PG_DSN supplies an administrative connection to a disposable database.
The HTTP URLs must reach the same private server from Python and PostgreSQL.
"""

import argparse
import gzip
import itertools
import json
import os
import random
import threading
import time
import uuid
from contextlib import contextmanager
from pathlib import Path
from statistics import median

import psycopg
import requests
from psycopg import sql

PATTERNS = ("net-*", "*landing*")


def check(ok, reason):
    if not ok:
        raise ValueError(reason)


def matches(message, pattern):
    return (
        pattern.strip("*") in message
        if pattern.startswith("*")
        else message.startswith(pattern[:-1])
    )


def originals(path):
    with gzip.open(path, "rb") as f:
        return {
            i: row.removesuffix(b"\n").decode("ascii")
            for i, row in enumerate(itertools.islice(f, 32768), 1)
        }


def gram_document(oid, message, corrupt):
    data = message.encode()
    overflow = len(data) > 255
    keys = (
        set()
        if overflow or oid == corrupt
        else (
            {data[i : i + 3].hex() for i in range(len(data) - 2)}
            | {"p" + data[:n].hex() for n in range(3, min(8, len(data)) + 1)}
        )
    )
    return {
        "occurrence_id": oid,
        "message": message,
        "keys": sorted(keys),
        "overflow": overflow,
    }


class Index:
    def __init__(self, base, index):
        self.base, self.index = base.rstrip("/"), index
        self.client = requests.Session()

    def request(self, method, path, **kwargs):
        response = self.client.request(
            method, self.base + "/api/v1/" + path, timeout=60, **kwargs
        )
        response.raise_for_status()
        return response.json()

    def ingest(self, rows):
        self.ingest_documents({"occurrence_id": i, "message": msg} for i, msg in rows)

    def ingest_documents(self, documents):
        data = b"\n".join(json.dumps(doc).encode() for doc in documents)
        reply = self.request("POST", self.index + "/ingest?commit=force", data=data)
        check(
            reply["num_docs_for_processing"] == len(data.splitlines()), "short ingest"
        )

    def create(self, data, covered, grams, corrupt):
        self.request(
            "POST",
            "indexes",
            json={
                "version": "0.8",
                "index_id": self.index,
                "doc_mapping": {
                    "mode": "strict",
                    "field_mappings": [
                        {"name": "occurrence_id", "type": "i64", "fast": True},
                        {
                            "name": "message",
                            "type": "text",
                            "tokenizer": "raw",
                            "stored": True,
                        },
                    ]
                    + (
                        [
                            {
                                "name": "keys",
                                "type": "array<text>",
                                "tokenizer": "raw",
                                "stored": True,
                            },
                            {"name": "overflow", "type": "bool", "stored": True},
                        ]
                        if grams
                        else []
                    ),
                },
            },
        )
        try:
            docs = sorted(covered | {32769}) if grams else sorted(covered)
            for start in range(0, len(docs), 4096):
                chunk = docs[start : start + 4096]
                if grams:
                    self.ingest_documents(
                        gram_document(i, data[i], corrupt) for i in chunk
                    )
                else:
                    self.ingest((i, data[i]) for i in chunk)
        except BaseException:
            self.request("DELETE", "indexes/" + self.index)
            raise

    def binding(self):
        uid = self.request("GET", "indexes/" + self.index)["index_uid"]
        splits = self.request(
            "GET", "indexes/" + self.index + "/splits?split_states=Published"
        )["splits"]
        return uid, sorted(s["split_id"] for s in splits)

    def direct(self, pattern, data, covered, size):
        binding = self.binding()
        holes = sorted(
            i for i, msg in data.items() if i not in covered and matches(msg, pattern)
        )
        first = received = 0
        total = last = None
        results = []
        while total is None or received < total:
            body = {
                "query": {
                    "wildcard": {
                        "message": {"value": pattern, "case_insensitive": False}
                    }
                },
                "_source": ["occurrence_id"],
                "size": size,
                "track_total_hits": True,
                "sort": [{"occurrence_id": "asc"}],
            }
            if last is not None:
                body["search_after"] = [last]
            response = self.request(
                "POST", "_elastic/" + self.index + "/_search", json=body
            )
            shards = response["_shards"]
            check(
                shards["successful"] == shards["total"]
                and shards["failed"] == 0
                and not response["timed_out"],
                "partial direct search",
            )
            matches_total = response["hits"]["total"]
            check(
                matches_total["relation"] == "eq"
                and total in (None, matches_total["value"]),
                "incorrect candidate count",
            )
            total = matches_total["value"]
            ids = [row["_source"]["occurrence_id"] for row in response["hits"]["hits"]]
            check(
                ids == sorted(set(ids)) and (not ids or last is None or ids[0] > last),
                "bad continuation",
            )
            received += len(ids)
            check(
                received <= total and (ids or received == total),
                "truncated direct page",
            )
            if ids:
                last = ids[-1]
            check(binding == self.binding(), "generation changed")
            pending = [i for i in ids if i in covered and matches(data[i], pattern)]
            while holes and (received == total or holes[0] <= last):
                pending.append(holes.pop(0))
            results.extend(sorted(pending))
            if not first and len(results) >= 8:
                first = time.perf_counter_ns()
        return results, first


@contextmanager
def data_set(conn, idx, url, rows, page_size, grpc_url):
    # All SQL object names and the generation are unique; no shared fixture is dropped.
    tag = "qw" + uuid.uuid4().hex[:12]
    server, schema = sql.Identifier(tag), sql.Identifier(tag)
    table = sql.Identifier(tag, "logs")
    with conn.transaction(), conn.cursor() as c:
        options = sql.SQL("url {}").format(sql.Literal(url))
        if grpc_url:
            options += sql.SQL(",grpc_url {}").format(sql.Literal(grpc_url))
        c.execute(
            sql.SQL(
                "CREATE SERVER {} FOREIGN DATA WRAPPER quickwit_fdw OPTIONS ({})"
            ).format(server, options)
        )
        c.execute(
            sql.SQL("CREATE USER MAPPING FOR CURRENT_USER SERVER {}").format(server)
        )
        c.execute(sql.SQL("CREATE SCHEMA {}").format(schema))
        c.execute(
            sql.SQL(
                "CREATE FOREIGN TABLE {}(occurrence_id bigint,message text) SERVER {} OPTIONS (index_id {}, generation {}, page_size {}, transport {})"
            ).format(
                table,
                server,
                sql.Literal(idx.index),
                sql.Literal(tag),
                sql.Literal(str(page_size)),
                sql.Literal("leaf" if grpc_url else "compact"),
            )
        )
        with c.copy(
            "COPY wildcard_qw.original(generation,occurrence_id,message) FROM STDIN"
        ) as copy:
            for i, msg in rows.items():
                copy.write_row((tag, i, msg))
    try:
        yield tag, table
    finally:
        if not conn.broken:
            with conn.transaction(), conn.cursor() as c:
                c.execute(sql.SQL("DROP SCHEMA {} CASCADE").format(schema))
                c.execute(sql.SQL("DROP SERVER {} CASCADE").format(server))
                c.execute("DELETE FROM wildcard_qw.original WHERE generation=%s", [tag])
                c.execute("DELETE FROM wildcard_qw.manifest WHERE generation=%s", [tag])


@contextmanager
def antalya_table(conn, args, generation, rows):
    """Use the operator's disposable, bearer-authenticated real Antalya service."""
    if not args.pg_antalya_url:
        yield None
        return
    token = os.environ["ANTALYA_TEST_TOKEN"]
    client = requests.Session()
    client.trust_env = False
    client.headers["Authorization"] = "Bearer " + token
    name = "wc_" + generation

    def execute(statement):
        r = client.post(os.environ["ANTALYA_TEST_URL"], data=statement, timeout=60)
        r.raise_for_status()
        return r.text

    execute(
        f"CREATE TABLE {name} (occurrence_id Int64,message String,INDEX message_grams message TYPE text(tokenizer='ngrams')) ENGINE=MergeTree ORDER BY occurrence_id".encode()
    )
    server = sql.Identifier(name)
    table = sql.Identifier(generation, "antalya")
    try:
        data = b"\n".join(
            json.dumps({"occurrence_id": i, "message": m}).encode()
            for i, m in rows.items()
        )
        execute(f"INSERT INTO {name} FORMAT JSONEachRow\n".encode() + data)
        check(
            int(execute(f"SELECT count() FROM {name}".encode())) == len(rows),
            "Antalya fixture size differs",
        )
        with conn.transaction():
            conn.execute(
                sql.SQL(
                    "CREATE SERVER {} FOREIGN DATA WRAPPER wildcard_fdw OPTIONS (url {},terminal_policy {})"
                ).format(
                    server,
                    sql.Literal(args.pg_antalya_url),
                    sql.Literal(args.antalya_terminal),
                )
            )
            conn.execute(
                sql.SQL(
                    "CREATE USER MAPPING FOR CURRENT_USER SERVER {} OPTIONS (bearer_token {})"
                ).format(server, sql.Literal(token))
            )
            conn.execute(
                sql.SQL(
                    "CREATE FOREIGN TABLE {}(occurrence_id bigint,message text) SERVER {} OPTIONS (table {},candidate_columns 'message',candidate_prewhere 'true')"
                ).format(table, server, sql.Literal(name))
            )
        try:
            yield table
        finally:
            conn.execute(sql.SQL("DROP SERVER {} CASCADE").format(server))
    finally:
        try:
            execute(f"DROP TABLE {name}".encode())
        finally:
            client.close()


def query(table, pattern):
    return sql.SQL(
        "SELECT occurrence_id FROM {} WHERE wc_match(message,{},'raw') ORDER BY occurrence_id"
    ).format(table, sql.Literal(pattern))


def pg_run(conn, statement):
    with conn.transaction(), conn.cursor(name="qw_ranked") as cur:
        cur.execute(statement)
        ids = [r[0] for r in cur.fetchmany(8)]
        first = time.perf_counter_ns()
        ids.extend(r[0] for r in cur.fetchall())
    return ids, first


def run(args):
    rows = originals(args.trace)
    check(len(rows) == 32768, "incorrect input corpus")
    indexed = {i for i in rows if (i - 1) // 256 != 5}
    local_only = set(rows) - indexed
    rows[32769] = "net-" + "z" * 260 + "landing"
    local_only.add(32769)
    idx = Index(args.url, args.existing_index or "wc-pg19-" + uuid.uuid4().hex[:12])
    created = not args.existing_index
    corrupt = next(i for i in sorted(indexed) if rows[i].startswith("net-"))
    if created:
        idx.create(rows, indexed, args.candidate_grams, corrupt)
    direct_covered = {i for i in indexed if 0 < len(rows[i].encode()) <= 255}
    if args.candidate_grams:
        direct_covered.discard(corrupt)
        local_only.add(corrupt)
    try:
        with psycopg.connect(os.environ["PG_DSN"], autocommit=True) as db:
            db.execute("CREATE EXTENSION IF NOT EXISTS pg_wildcard")
            with (
                data_set(
                    db, idx, args.pg_url, rows, args.page_size, args.pg_leaf_url
                ) as (generation, table),
                antalya_table(db, args, generation, rows) as antalya,
            ):
                source_name = generation + ".logs"

                def seal():
                    return db.execute(
                        "SELECT wc_quickwit_seal(%s::regclass)", [source_name]
                    ).fetchone()[0]

                ids = {
                    p: sorted(i for i, s in rows.items() if matches(s, p))
                    for p in PATTERNS
                }
                for p in PATTERNS:
                    oracle = db.execute(
                        "SELECT occurrence_id FROM wildcard_qw.original WHERE generation=%s AND wc_match(message,%s,'raw') ORDER BY occurrence_id",
                        [generation, p],
                    )
                    check(
                        [r[0] for r in oracle] == ids[p],
                        "full libwildcard scan differs from reference",
                    )
                setup_start = time.perf_counter_ns()
                check(seal() == len(direct_covered), "seal coverage count differs")
                sealed_ms = (time.perf_counter_ns() - setup_start) / 1e6

                def explain(stmt):
                    return db.execute(
                        sql.SQL("EXPLAIN (ANALYZE,MEMORY,FORMAT JSON) ") + stmt
                    ).fetchone()[0][0]

                def scan(node):
                    if node["Node Type"] == "Foreign Scan":
                        return node
                    for child in node.get("Plans", []):
                        result = scan(child)
                        if result:
                            return result
                    return None

                plans = {p: explain(query(table, p)) for p in PATTERNS}
                for p in PATTERNS:
                    check(
                        set(ids[p]) & local_only and len(ids[p]) > args.page_size,
                        "missing witness",
                    )
                    check(
                        scan(plans[p]["Plan"])["Quickwit pages"] >= 2,
                        "no remote pagination",
                    )
                limit = sql.SQL(" LIMIT 8")
                check(
                    pg_run(db, query(table, PATTERNS[0]) + limit)[0]
                    == ids[PATTERNS[0]][:8],
                    "LIMIT lost order",
                )
                db.execute("SET enable_material=off")
                repeat = sql.SQL(
                    "SELECT count(*) FROM (VALUES(0),(1)) x(k) CROSS JOIN LATERAL (SELECT occurrence_id FROM {} WHERE wc_match(message,'net-*','raw') AND occurrence_id % 2=x.k OFFSET 0) h"
                ).format(table)
                rescan = explain(repeat)
                check(
                    scan(rescan["Plan"])["Actual Loops"] == 2
                    and scan(rescan["Plan"])["Projection replays"] == 1
                    and db.execute(repeat).fetchone()[0] == len(ids[PATTERNS[0]]),
                    "rescan mismatch",
                )
                db.execute("RESET enable_material")
                # The cursor admits every signed bigint ID, including both endpoints.
                with db.transaction() as tx:
                    extremes = [-(2**63), 2**63 - 1]
                    for oid in extremes:
                        db.execute(
                            "INSERT INTO wildcard_qw.original(generation,occurrence_id,message) VALUES(%s,%s,'net-extreme')",
                            [generation, oid],
                        )
                    check(
                        pg_run(db, query(table, PATTERNS[0]))[0]
                        == sorted(extremes + ids[PATTERNS[0]]),
                        "signed cursor endpoints missing",
                    )
                    raise psycopg.Rollback(tx)
                # Changing an original must immediately restore it to fallback.
                witness = next(
                    i for i in sorted(direct_covered) if i not in ids[PATTERNS[0]]
                )
                with db.transaction():
                    db.execute(
                        "UPDATE wildcard_qw.original SET message='net-new' WHERE generation=%s AND occurrence_id=%s",
                        [generation, witness],
                    )
                    updated = pg_run(db, query(table, PATTERNS[0]))[0]
                    check(
                        updated == sorted(ids[PATTERNS[0]] + [witness]),
                        "stale source false negative",
                    )
                    db.execute(
                        "UPDATE wildcard_qw.original SET message=%s WHERE generation=%s AND occurrence_id=%s",
                        [rows[witness], generation, witness],
                    )
                # Its original value is now locally verified even without republishing.
                # A cursor retains its original PG snapshot even when its
                # transaction already acquired an XID and a source row changes.
                later = next(
                    i for i in sorted(rows, reverse=True) if i not in ids[PATTERNS[0]]
                )
                with psycopg.connect(os.environ["PG_DSN"], autocommit=True) as writer:
                    try:
                        with db.transaction(), db.cursor(name="qw_snapshot") as cursor:
                            db.execute("SELECT pg_current_xact_id()")
                            cursor.execute(query(table, PATTERNS[0]))
                            head = [r[0] for r in cursor.fetchmany(8)]
                            writer.execute(
                                "UPDATE wildcard_qw.original SET message='net-concurrent' WHERE generation=%s AND occurrence_id=%s",
                                [generation, later],
                            )
                            check(
                                head + [r[0] for r in cursor.fetchall()]
                                == ids[PATTERNS[0]],
                                "cursor changed snapshots",
                            )
                        check(
                            pg_run(db, query(table, PATTERNS[0]))[0]
                            == sorted(ids[PATTERNS[0]] + [later]),
                            "next statement missed updated original",
                        )
                    finally:
                        writer.execute(
                            "UPDATE wildcard_qw.original SET message=%s WHERE generation=%s AND occurrence_id=%s",
                            [rows[later], generation, later],
                        )
                db.execute("SET plan_cache_mode=force_generic_plan")
                db.execute(
                    sql.SQL(
                        "PREPARE qw_dynamic(text) AS SELECT occurrence_id FROM {} WHERE wc_match(message,$1,'raw') ORDER BY occurrence_id"
                    ).format(table)
                )
                warnings = []

                def capture_warning(diag):
                    if diag.severity_nonlocalized == "WARNING":
                        warnings.append(diag.message_primary)

                db.add_notice_handler(capture_warning)
                try:
                    for pattern in PATTERNS:
                        execute = sql.SQL("EXECUTE qw_dynamic({})").format(sql.Literal(pattern))
                        check(
                            [r[0] for r in db.execute(execute)] == ids[pattern],
                            "generic parameter mismatch",
                        )
                finally:
                    db.remove_notice_handler(capture_warning)
                check(
                    sum("parameterized pattern stays local" in w for w in warnings) == 1,
                    "expected one local-scan warning for the cached plan",
                )
                db.execute("DEALLOCATE qw_dynamic")
                db.execute("RESET plan_cache_mode")

                def page_size(size):
                    db.execute(
                        sql.SQL(
                            "ALTER FOREIGN TABLE {} OPTIONS (SET page_size {})"
                        ).format(table, sql.Literal(str(size)))
                    )

                measured_size = args.benchmark_page_size or args.page_size
                page_size(measured_size)

                def transport(name):
                    db.execute(
                        sql.SQL(
                            "ALTER FOREIGN TABLE {} OPTIONS (SET transport {})"
                        ).format(table, sql.Literal(name))
                    )

                antalya_plans = (
                    {p: explain(query(antalya, p)) for p in PATTERNS} if antalya else {}
                )
                native_plans = {}
                skip_plan = None
                degraded_plan = None
                publication_cost = None
                if args.pg_leaf_url:
                    transport("leaf")
                    native_plans = {p: explain(query(table, p)) for p in PATTERNS}
                    check(
                        all(
                            scan(v["Plan"])["Quickwit native pages"] >= 1
                            for v in native_plans.values()
                        ),
                        "missing pinned LeafSearch RPC",
                    )
                    skip_query = query(table, "*zzzzneverww*")
                    skip_plan = explain(skip_query)
                    n = scan(skip_plan["Plan"])
                    publication_cost = db.execute(
                        "SELECT jsonb_build_object('splits',jsonb_array_length(binding::jsonb#>'{native,inventory,splits}'),'certificates',jsonb_array_length(binding::jsonb#>'{native,summaries}'),'ownership_pages',binding::jsonb#>'{native,ownership_pages}','manifest_bytes',octet_length(binding)) FROM wildcard_qw.manifest WHERE generation=%s",
                        [generation],
                    ).fetchone()[0]
                    check(
                        not pg_run(db, skip_query)[0]
                        and n["Quickwit certified splits"] > 0,
                        "native split certification missing",
                    )
                    if args.require_split_skip:
                        check(
                            0
                            < n["Quickwit selected splits"]
                            < n["Quickwit sealed splits"],
                            "missing conservative split exclusion",
                        )
                        with db.transaction() as tx:
                            db.execute(
                                "UPDATE wildcard_qw.manifest SET binding=(binding::jsonb #- '{native,summaries}')::text WHERE generation=%s",
                                [generation],
                            )
                            degraded_plan = explain(skip_query)
                            fallback = scan(degraded_plan["Plan"])
                            check(
                                fallback["Quickwit certified splits"] == 0
                                and fallback["Quickwit selected splits"]
                                == n["Quickwit sealed splits"]
                                and not pg_run(db, skip_query)[0],
                                "legacy seal lost eligible splits",
                            )
                            raise psycopg.Rollback(tx)
                        with db.transaction() as tx:
                            db.execute(
                                "ALTER TABLE wildcard_qw.manifest DROP COLUMN binding_digest CASCADE"
                            )
                            check(
                                pg_run(db, query(table, PATTERNS[0]))[0]
                                == ids[PATTERNS[0]],
                                "pre-digest manifest visibility fallback failed",
                            )
                            raise psycopg.Rollback(tx)
                transport("hits")
                hit_plans = {p: explain(query(table, p)) for p in PATTERNS}
                transport("compact")
                broad = query(table, "*apollo-13*")
                fixed_broad = explain(broad)
                db.execute(
                    sql.SQL("ALTER FOREIGN TABLE {} OPTIONS (DROP page_size)").format(
                        table
                    )
                )
                adaptive_broad = explain(broad)
                check(
                    [r[0] for r in db.execute(broad)]
                    == sorted(i for i, s in rows.items() if "apollo-13" in s),
                    "adaptive candidate IDs differ",
                )
                if measured_size == 128:
                    check(
                        scan(adaptive_broad["Plan"])["Quickwit pages"]
                        < scan(fixed_broad["Plan"])["Quickwit pages"],
                        "continuation batch did not adapt",
                    )
                db.execute(
                    sql.SQL("ALTER FOREIGN TABLE {} OPTIONS (ADD page_size {})").format(
                        table, sql.Literal(str(measured_size))
                    )
                )
                measured_plans = {p: explain(query(table, p)) for p in PATTERNS}
                for p in PATTERNS:
                    node = scan(measured_plans[p]["Plan"])
                    check(
                        node["Quickwit transport"] == "compact IDs"
                        and node["Quickwit pages"] >= 1,
                        "missing compact transport",
                    )
                    if args.candidate_grams:
                        check(
                            "byte grams" in node["Quickwit strategy"],
                            "missing audited key predicate",
                        )

                # Capture PostgreSQL-owned allocations and Linux process RSS
                # outside the timing blocks, using the same open server cursor.
                def memory():
                    contexts = db.execute(
                        "SELECT sum(total_bytes) FROM pg_backend_memory_contexts"
                    ).fetchone()[0]
                    status = (
                        db.execute(
                            "SELECT pg_read_file('/proc/self/status',0,65536,true)"
                        ).fetchone()[0]
                        or ""
                    )
                    rss = next(
                        (
                            int(line.split()[1]) * 1024
                            for line in status.splitlines()
                            if line.startswith("VmRSS:")
                        ),
                        None,
                    )
                    return {
                        "postgres_context_bytes": int(contexts),
                        "process_rss_bytes": rss,
                    }

                memory_profiles = {}
                for p in PATTERNS:
                    before = memory()
                    with db.transaction(), db.cursor(name="qw_memory") as cursor:
                        cursor.execute(query(table, p))
                        cursor.fetchmany(8)
                        first_page = memory()
                        cursor.fetchall()
                        exhausted = memory()
                    memory_profiles[p] = {
                        "before": before,
                        "first_page": first_page,
                        "exhausted": exhausted,
                    }
                samples = []
                rng = random.Random(319)
                for block in range(args.repeats):
                    arms = (
                        ("compact", "hits", "direct", "leaf")
                        if args.pg_leaf_url
                        else ("compact", "hits", "direct")
                    )
                    if antalya:
                        arms += ("antalya",)
                    order = [(p, arm) for p in PATTERNS for arm in arms]
                    rng.shuffle(order)
                    for p, arm in order:
                        if arm not in ("direct", "antalya"):
                            transport(arm)
                        start = time.perf_counter_ns()
                        result, first = (
                            pg_run(db, query(antalya if arm == "antalya" else table, p))
                            if arm != "direct"
                            else idx.direct(p, rows, direct_covered, measured_size)
                        )
                        end = time.perf_counter_ns()
                        check(
                            result == ids[p],
                            arm + " emitted incorrect complete occurrence IDs",
                        )
                        samples.append(
                            {
                                "block": block,
                                "pattern": p,
                                "route": arm,
                                "first_ms": (first - start) / 1e6,
                                "all_ms": (end - start) / 1e6,
                            }
                        )
                transport("leaf" if args.pg_leaf_url else "compact")
                page_size(args.page_size)
                # Cancel an actively executing second FETCH after delivering a verified page.
                aborted = False
                with psycopg.connect(os.environ["PG_DSN"], autocommit=True) as control:
                    try:
                        with db.transaction(), db.cursor(name="cancel_me") as cursor:
                            cursor.execute(query(table, "*GET*"))
                            check(len(cursor.fetchmany(8)) == 8, "no first page")
                            timer = threading.Timer(
                                0.05,
                                lambda: control.execute(
                                    "SELECT pg_cancel_backend(%s)",
                                    [db.info.backend_pid],
                                ),
                            )
                            timer.start()
                            try:
                                cursor.fetchall()
                            finally:
                                timer.join()
                    except psycopg.errors.QueryCanceled:
                        aborted = True
                check(
                    aborted
                    and pg_run(db, query(table, PATTERNS[0]))[0] == ids[PATTERNS[0]],
                    "cancel/retry failed",
                )
                # Commit a new split between cursor pages. A successful partial result is forbidden.
                # One cursor already holds every remote candidate; another still needs
                # continuation. Both must fail if the published inventory changes.
                full_table = sql.Identifier(generation, "wide_window")
                db.execute(
                    sql.SQL(
                        "CREATE FOREIGN TABLE {}(occurrence_id bigint,message text) SERVER {} OPTIONS (index_id {},generation {},page_size '128',transport {})"
                    ).format(
                        full_table,
                        sql.Identifier(generation),
                        sql.Literal(idx.index),
                        sql.Literal(generation),
                        sql.Literal("leaf" if args.pg_leaf_url else "compact"),
                    )
                )
                with psycopg.connect(os.environ["PG_DSN"], autocommit=True) as early:
                    early.execute("BEGIN")
                    early.execute(
                        sql.SQL("DECLARE close_after_page CURSOR FOR ")
                        + query(full_table, PATTERNS[0])
                    )
                    check(
                        [
                            row[0]
                            for row in early.execute("FETCH 8 FROM close_after_page")
                        ]
                        == ids[PATTERNS[0]][:8],
                        "early close first page differs",
                    )
                    failed = False
                    try:
                        with db.transaction(), db.cursor(name="rotate_split") as cursor:
                            cursor.execute(query(table, PATTERNS[0]))
                            check(
                                [r[0] for r in cursor.fetchmany(8)]
                                == ids[PATTERNS[0]][:8],
                                "provisional page differs",
                            )
                            wide = time.time_ns()
                            if args.candidate_grams:
                                idx.ingest_documents(
                                    [gram_document(wide, "wide-precision", None)]
                                )
                            else:
                                idx.ingest([(wide, "wide-precision")])
                            cursor.fetchall()
                    except psycopg.DatabaseError as exc:
                        if "generation changed" not in str(
                            exc
                        ) and "stale generation" not in str(exc):
                            raise
                        failed = True
                    check(failed, "split change produced successful partial result")
                    try:
                        early.execute("CLOSE close_after_page")
                    except psycopg.DatabaseError as exc:
                        check(
                            "generation changed" in str(exc)
                            or "stale generation" in str(exc),
                            "unexpected early-close error",
                        )
                    else:
                        raise AssertionError(
                            "early CLOSE acknowledged a rotated generation"
                        )
                    finally:
                        early.execute("ROLLBACK")
                db.execute(
                    "INSERT INTO wildcard_qw.original(generation,occurrence_id,message) VALUES(%s,%s,'wide-precision')",
                    [generation, wide],
                )
                check(seal() == len(direct_covered) + 1, "failed to refresh coverage")
                native_wide = None
                if args.pg_leaf_url:
                    native_wide = explain(query(table, "wide-precision"))
                    check(
                        scan(native_wide["Plan"])["Quickwit native pages"] >= 1
                        and [r[0] for r in db.execute(query(table, "wide-precision"))]
                        == [wide],
                        "native signed wide integer mismatch",
                    )
                transport("compact")
                wide_plan = explain(query(table, "wide-precision"))
                check(
                    scan(wide_plan["Plan"])["Quickwit integer seek fallback"]
                    and [r[0] for r in db.execute(query(table, "wide-precision"))]
                    == [wide],
                    "wide integer lost in compact aggregation",
                )
                check(
                    pg_run(db, query(table, PATTERNS[0]))[0] == ids[PATTERNS[0]],
                    "refresh/retry failed",
                )
                if args.pg_leaf_url:
                    transport("leaf")
                    if args.pg_leaf_url.startswith("http:"):
                        with db.transaction() as tx:
                            db.execute(
                                sql.SQL(
                                    "ALTER USER MAPPING FOR CURRENT_USER SERVER {} OPTIONS(ADD leaf_bearer_token 'private-test')"
                                ).format(sql.Identifier(generation))
                            )
                            try:
                                with db.transaction():
                                    pg_run(db, query(table, PATTERNS[0]))
                            except psycopg.DatabaseError as exc:
                                check(
                                    "insecure credential transport" in str(exc),
                                    "unexpected cleartext credential rejection",
                                )
                            else:
                                raise AssertionError("cleartext gRPC bearer accepted")
                            raise psycopg.Rollback(tx)
                # A reader subject to source RLS gets only its PostgreSQL
                # projection and no disclosure through remote search counters.
                with db.transaction() as tx:
                    role = sql.Identifier(generation + "_reader")
                    db.execute(sql.SQL("CREATE ROLE {}").format(role))
                    db.execute(
                        sql.SQL("GRANT USAGE ON SCHEMA {}, wildcard_qw TO {}").format(
                            sql.Identifier(generation), role
                        )
                    )
                    db.execute(
                        sql.SQL(
                            "GRANT SELECT ON {},wildcard_qw.original,wildcard_qw.manifest TO {}"
                        ).format(table, role)
                    )
                    db.execute(
                        sql.SQL("CREATE USER MAPPING FOR {} SERVER {}").format(
                            role, sql.Identifier(generation)
                        )
                    )
                    db.execute(
                        "ALTER TABLE wildcard_qw.original ENABLE ROW LEVEL SECURITY"
                    )
                    db.execute(
                        sql.SQL(
                            "CREATE POLICY even_ids ON wildcard_qw.original TO {} USING (occurrence_id%2=0)"
                        ).format(role)
                    )
                    db.execute(
                        sql.SQL(
                            "GRANT UPDATE ON wildcard_qw.original,wildcard_qw.manifest TO {}"
                        ).format(role)
                    )
                    db.execute(
                        sql.SQL(
                            "GRANT EXECUTE ON FUNCTION wc_quickwit_seal(oid) TO {}"
                        ).format(role)
                    )
                    db.execute(sql.SQL("SET LOCAL ROLE {}").format(role))
                    try:
                        with db.transaction():
                            seal()
                    except psycopg.DatabaseError as exc:
                        check(
                            "publishing requires unrestricted access" in str(exc),
                            "unexpected publisher rejection",
                        )
                    else:
                        raise AssertionError(
                            "an RLS-limited publisher replaced global coverage"
                        )
                    visible = pg_run(db, query(table, PATTERNS[0]))[0]
                    check(
                        visible == [i for i in ids[PATTERNS[0]] if i % 2 == 0],
                        "RLS-sensitive result mismatch",
                    )
                    check(
                        scan(explain(query(table, PATTERNS[0]))["Plan"])[
                            "Quickwit pages"
                        ]
                        == 0,
                        "RLS reader dispatched remote work",
                    )
                    raise psycopg.Rollback(tx)
                summary = {
                    f"{p} {r}": {
                        t: median(
                            row[t]
                            for row in samples
                            if row["pattern"] == p and row["route"] == r
                        )
                        for t in ("first_ms", "all_ms")
                    }
                    for p in PATTERNS
                    for r in arms
                }
                result = {
                    "server": db.info.server_version,
                    "extension": db.execute(
                        "SELECT extversion FROM pg_extension WHERE extname='pg_wildcard'"
                    ).fetchone()[0],
                    "index": idx.index,
                    "initial_seal_ms": sealed_ms,
                    "source_rows": len(rows),
                    "covered_rows": len(direct_covered),
                    "counts": {p: len(v) for p, v in ids.items()},
                    "page_size": measured_size,
                    "correctness_page_size": args.page_size,
                    "samples": samples,
                    "summary": summary,
                    "plans": measured_plans,
                    "stored_hit_plans": hit_plans,
                    "native_plans": native_plans,
                    "antalya_plans": antalya_plans,
                    "antalya_terminal": args.antalya_terminal if antalya else None,
                    "split_skipping": skip_plan,
                    "legacy_seal": degraded_plan,
                    "publication": publication_cost,
                    "wide_native_integer": native_wide,
                    "corrupt_key_id": corrupt if args.candidate_grams else None,
                    "pagination_plans": plans,
                    "memory": memory_profiles,
                    "rescan": rescan,
                    "adaptive_candidates": {
                        "fixed": fixed_broad,
                        "adaptive": adaptive_broad,
                    },
                    "wide_integer_fallback": wide_plan,
                    "limit": 8,
                    "late_split_failure": failed,
                    "late_cursor_close_failure": True,
                    "remote_cancellation": aborted,
                    "changed_original": witness,
                    "concurrent_cursor_snapshot": True,
                    "generic_parameters": True,
                    "signed_bigint_endpoints": True,
                    "rls_local_fallback": True,
                }
                args.output.write_text(
                    json.dumps(result, indent=2, sort_keys=True) + "\n"
                )
    finally:
        if created:
            idx.request("DELETE", "indexes/" + idx.index)
        idx.client.close()


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    for key in ("url", "pg-url"):
        p.add_argument("--" + key, required=True)
    p.add_argument("--trace", type=Path, required=True)
    p.add_argument("--output", type=Path, required=True)
    p.add_argument(
        "--existing-index",
        help="Disposable, owned index to reuse. The fault test appends one document.",
    )
    p.add_argument("--page-size", type=int, default=16)
    p.add_argument(
        "--benchmark-page-size", type=int, choices=range(1, 129), metavar="N"
    )
    p.add_argument(
        "--pg-leaf-url",
        help="Optional explicit Quickwit 0.9.1 gRPC URL reachable by PostgreSQL",
    )
    p.add_argument(
        "--pg-antalya-url",
        help="Private bearer-authenticated Antalya from PG; ANTALYA_TEST_URL and ANTALYA_TEST_TOKEN must reference the same disposable service",
    )
    p.add_argument(
        "--antalya-terminal", choices=("flush_first", "in_band"), default="flush_first"
    )
    p.add_argument(
        "--require-split-skip",
        action="store_true",
        help="Require an index with multiple clean splits and one incomplete split",
    )
    p.add_argument("--candidate-grams", action="store_true")
    p.add_argument("--repeats", type=int, default=8)
    run(p.parse_args())
