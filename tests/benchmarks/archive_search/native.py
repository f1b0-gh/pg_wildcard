# SPDX-License-Identifier: Apache-2.0
"""Start an owned Antalya instance and issue real HTTP queries from the runner."""

import json
import socket
import subprocess
from contextlib import contextmanager
from pathlib import Path
from secrets import token_hex
from time import monotonic, sleep
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import ProxyHandler, Request, build_opener

IMAGE = (
    "altinityinfra/clickhouse-server@sha256:0989fbcd21552463cff9ef8d7a44bd2213a2c8e1879816f856a744a14b28e77a"
)
OPENER = build_opener(ProxyHandler({}))


def execute(engine, sql, settings=None, output=True):
    params = {
        "max_threads": 2,
        "max_memory_usage": 1400000000,
        "max_execution_time": 120,
        "use_query_cache": 0,
        "use_parquet_metadata_cache": 0,
        "use_query_condition_cache": 0,
        "enable_filesystem_cache": 0,
        "output_format_json_quote_64bit_integers": 0,
        "output_format_json_named_tuples_as_objects": 1,
    }
    params.update(settings or {})
    body = (sql + (" FORMAT JSON" if output else "")).encode()
    query = Request(f"{engine}?{urlencode(params)}", data=body, method="POST")
    try:
        with OPENER.open(query, timeout=150) as response:
            raw = response.read()
            result = json.loads(raw) if output else {}
            result["query_id"] = response.headers["X-ClickHouse-Query-Id"]
            return result
    except HTTPError as exc:
        # DDL for the synthetic S3 table contains a disposable access key.
        raise RuntimeError(f"Antalya returned HTTP {exc.code} for {sql.split()[0]}") from exc


@contextmanager
def server(root: Path):
    ports = []
    for _ in range(3):
        reservation = socket.socket()
        reservation.bind(("127.0.0.1", 0))
        ports.append(reservation)
    http, tcp, interserver = [sock.getsockname()[1] for sock in ports]
    run_id = token_hex(12)
    config = root / "archive-search.xml"
    config.write_text(f"""<clickhouse>
<listen_host replace="replace">127.0.0.1</listen_host>
<http_port>{http}</http_port><tcp_port>{tcp}</tcp_port>
<interserver_http_port>{interserver}</interserver_http_port>
<path>/tmp/archive-search/</path>
<max_server_memory_usage>1800000000</max_server_memory_usage>
<background_schedule_pool_size>4</background_schedule_pool_size>
<background_message_broker_schedule_pool_size>2</background_message_broker_schedule_pool_size>
<background_distributed_schedule_pool_size>2</background_distributed_schedule_pool_size>
<mark_cache_size>16777216</mark_cache_size><uncompressed_cache_size>16777216</uncompressed_cache_size>
<macros><archive_run>{run_id}</archive_run></macros>
</clickhouse>""")
    for sock in ports:
        sock.close()
    name = f"wc-antalya-{run_id}"
    url = f"http://127.0.0.1:{http}/"
    container = subprocess.check_output(
        [
            "docker",
            "run",
            "--pull=never",
            "--network",
            "host",
            "-d",
            "--name",
            name,
            "--memory",
            "2g",
            "--cpus",
            "2",
            "--user",
            "0",
            "--entrypoint",
            "/usr/bin/clickhouse-server",
            "-v",
            f"{config}:/etc/clickhouse-server/config.d/archive.xml:ro",
            IMAGE,
            "--config-file=/etc/clickhouse-server/config.xml",
        ],
        text=True,
    ).strip()
    try:
        deadline = monotonic() + 60
        while monotonic() < deadline:
            if (
                subprocess.check_output(
                    ["docker", "inspect", "--format", "{{.State.Running}}", container], text=True
                ).strip()
                != "true"
            ):
                raise RuntimeError("Owned Antalya container exited during startup")
            try:
                identity = execute(url, "SELECT getMacro('archive_run') AS token, version() AS version")[
                    "data"
                ][0]
            except (URLError, OSError, RuntimeError):
                sleep(0.5)
                continue
            if identity["token"] != run_id or identity["version"] != "26.8.34.20001.altinityantalya":
                raise RuntimeError("Unexpected Antalya instance or version")
            yield url, identity["version"]
            return
        raise TimeoutError("Antalya startup timed out")
    finally:
        subprocess.run(["docker", "rm", "-fv", container], check=True, stdout=subprocess.DEVNULL)
