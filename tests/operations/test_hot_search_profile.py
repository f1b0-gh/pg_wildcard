# SPDX-License-Identifier: Apache-2.0
"""Render the production hot-search profile with Nickel."""

import json
import os
import shutil
import subprocess
import unittest
from pathlib import Path

NICKEL = shutil.which(os.getenv("NICKEL", "nickel"))
PROFILE = Path(__file__).resolve().parents[2] / "config/hot-search.ncl"


@unittest.skipUnless(NICKEL, "set NICKEL to the Nickel CLI")
class HotSearchProfileTest(unittest.TestCase):
    def evaluate(self, field, *inputs):
        return subprocess.run(
            [NICKEL, "export", str(PROFILE), "--field", field, "--", *inputs],
            capture_output=True,
            text=True,
            check=False,
            timeout=30,
        )

    def render(self, field, *inputs):
        result = self.evaluate(field, *inputs)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def test_explicit_compact_field_mapping(self):
        compact = "pg_transport='Compact"
        index = self.render("selected.index", compact)
        self.assertNotIn("indexing_settings", index)
        mapping = {row["name"]: row for row in index["doc_mapping"]["field_mappings"]}
        self.assertFalse(mapping["message"]["stored"])
        self.assertNotIn("keys", mapping)
        self.assertEqual(
            self.render("postgres", compact)["table_options"]["transport"], "compact"
        )

    def test_default_and_explicit_leaf_profiles(self):
        for options in [
            (),
            ("pg_transport='Leaf",),
            (
                "pg_transport='Leaf",
                "candidate_grams=false",
                "pg_projection_audit=false",
            ),
        ]:
            with self.subTest(options=options):
                leaf = self.render("selected.index", *options)
                mapping = {
                    row["name"]: row for row in leaf["doc_mapping"]["field_mappings"]
                }
                self.assertTrue(mapping["message"]["stored"])
                self.assertTrue(mapping["keys"]["stored"])
                pg = self.render("postgres", *options)
                self.assertEqual(pg["table_options"]["transport"], "leaf")
                self.assertEqual(
                    pg["server_options"]["grpc_url"], "http://quickwit:7281"
                )

    def test_partial_overrides_preserve_engine_defaults(self):
        for key, value in [("commit_timeout_secs", 1), ("split_num_docs_target", 128)]:
            with self.subTest(key=key):
                index = self.render(
                    "selected.index", f"quickwit_indexing.{key}={value}"
                )
                self.assertEqual(index["indexing_settings"], {key: value})

    def test_merge_and_frozen_layouts(self):
        for policy in [
            {"type": "no_merge"},
            {"type": "stable_log"},
            {
                "type": "stable_log",
                "merge_factor": 4,
                "max_merge_factor": 4,
                "min_level_num_docs": 100000,
                "maturation_period": "48h",
            },
        ]:
            with self.subTest(policy=policy):
                inputs = [
                    f"quickwit_indexing.merge_policy.{key}={json.dumps(value)}"
                    for key, value in policy.items()
                ]
                index = self.render(
                    "selected.index",
                    "quickwit_indexing.commit_timeout_secs=300",
                    *inputs,
                )
                self.assertEqual(
                    index["indexing_settings"],
                    {"commit_timeout_secs": 300, "merge_policy": policy},
                )

    def test_rejects_malformed_settings(self):
        for suffixes in [
            ["commit_timeout_secs=-1"],
            ["split_num_docs_target=1.5"],
            ['merge_policy.type="bogus"'],
            ["merge_policy.merge_factor=4"],
            ['merge_policy.type="no_merge"', "merge_policy.merge_factor=4"],
            ['merge_policy.type="stable_log"', "merge_policy.max_merge_factor=9"],
            ['merge_policy.type="stable_log"', "merge_policy.merge_factor=13"],
            [
                'merge_policy.type="stable_log"',
                "merge_policy.merge_factor=5",
                "merge_policy.max_merge_factor=4",
            ],
        ]:
            with self.subTest(suffixes=suffixes):
                options = [f"quickwit_indexing.{suffix}" for suffix in suffixes]
                self.assertNotEqual(
                    self.evaluate("selected.index", *options).returncode, 0
                )

    def test_antalya_is_independent_of_quickwit_layout(self):
        inputs = ("backend='Antalya", "quickwit_indexing.commit_timeout_secs=30")
        self.assertEqual(
            self.render("selected", *inputs),
            {"url": "http://antalya:8123", "table": "hot_logs"},
        )
        self.assertEqual(self.render("postgres", *inputs)["wrapper"], "wildcard_fdw")


if __name__ == "__main__":
    unittest.main()
