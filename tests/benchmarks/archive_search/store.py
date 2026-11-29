# SPDX-License-Identifier: Apache-2.0
"""An owned loopback object store and read-only forwarding endpoint for byte counters."""

import logging
import subprocess
from collections import Counter
from contextlib import contextmanager
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from secrets import token_hex
from threading import Condition, Thread
from time import monotonic, sleep
from urllib.parse import urlsplit

from pyarrow import fs

IMAGE = "rustfs/rustfs@sha256:ed9210d6411d77ffceb70d94b964a3cb7d225983368bc25bebe01e995293dcc2"


class ReadHandler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        logging.getLogger(__name__).debug(fmt, *args)

    def forward(self):
        connection = HTTPConnection("127.0.0.1", self.server.upstream, timeout=30)
        category = Path(urlsplit(self.path).path).suffix.removeprefix(".") or "list"
        metrics = Counter({f"{category}.requests": 1})
        with self.server.lock:
            self.server.active += 1
        try:
            headers = {k: v for k, v in self.headers.items() if k.lower() != "connection"}
            connection.request(self.command, self.path, headers=headers)
            upstream = connection.getresponse()
            self.send_response_only(upstream.status)
            for k, v in upstream.getheaders():
                if k.lower() not in {"connection", "transfer-encoding"}:
                    self.send_header(k, v)
            self.end_headers()
            if self.command == "GET":
                while chunk := upstream.read(65536):
                    self.wfile.write(chunk)
                    metrics[f"{category}.bytes"] += len(chunk)
        except (BrokenPipeError, ConnectionResetError):
            metrics[f"{category}.canceled"] += 1
        finally:
            connection.close()
            with self.server.lock:
                self.server.metrics.update(metrics)
                self.server.active -= 1
                self.server.lock.notify_all()

    do_GET = do_HEAD = forward


class Store:
    def __init__(self, port, proxy):
        self.port = port
        self.proxy = proxy
        self.key = "fixture-access"
        self.secret = token_hex(16)

    def properties(self, reader):
        port = self.proxy.server_port if reader else self.port
        return {
            "s3.endpoint": f"http://127.0.0.1:{port}",
            "s3.region": "us-east-1",
            "s3.access-key-id": self.key,
            "s3.secret-access-key": self.secret,
            "py-io-impl": "pyiceberg.io.pyarrow.PyArrowFileIO",
        }

    def filesystem(self, reader):
        p = self.properties(reader)
        return fs.S3FileSystem(
            access_key=self.key,
            secret_key=self.secret,
            region="us-east-1",
            endpoint_override=p["s3.endpoint"],
            scheme="http",
            allow_bucket_creation=True,
        )

    def counts(self):
        with self.proxy.lock:
            if not self.proxy.lock.wait_for(lambda: self.proxy.active == 0, timeout=30):
                raise TimeoutError("object requests did not finish")
            return self.proxy.metrics.copy()


@contextmanager
def storage():
    name = "wildcard-s3-" + token_hex(6)
    with ThreadingHTTPServer(("127.0.0.1", 0), ReadHandler) as proxy:
        store = Store(0, proxy)
        subprocess.run(
            [
                "docker",
                "run",
                "--pull=never",
                "-d",
                "--name",
                name,
                "--memory",
                "1g",
                "-p",
                "127.0.0.1::9000",
                "-e",
                f"RUSTFS_ACCESS_KEY={store.key}",
                "-e",
                f"RUSTFS_SECRET_KEY={store.secret}",
                IMAGE,
            ],
            check=True,
            capture_output=True,
        )
        try:
            address = subprocess.check_output(["docker", "port", name, "9000/tcp"], text=True)
            store.port = proxy.upstream = int(address.strip().split(":")[-1])
            proxy.metrics = Counter()
            proxy.lock = Condition()
            proxy.active = 0
            thread = Thread(target=proxy.serve_forever, daemon=True)
            thread.start()
            try:
                deadline = monotonic() + 45
                while True:
                    try:
                        store.filesystem(False).create_dir("wc-archive")
                        break
                    except OSError:
                        if monotonic() > deadline:
                            raise
                        sleep(0.3)
                yield store
            finally:
                proxy.shutdown()
                thread.join()
        finally:
            subprocess.run(["docker", "rm", "-fv", name], check=True, capture_output=True)
