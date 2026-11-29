# SPDX-License-Identifier: Apache-2.0
import unittest

from archive_search.guards import covered_branches


class PinnedCoverageTests(unittest.TestCase):
    def test_remove_only_exact_fallback_in_either_position(self):
        fallback = "_path NOT IN ('a', 'b')"
        covered = "_path IN ('a') AND (ts = 1)"
        files = [
            {"path": "a", "ranges": [[1, 1]]},
            {"path": "b", "ranges": []},
            {"path": "c", "ranges": None},
        ]
        for branches in ([covered, fallback], [fallback, covered]):
            plan = {"full_scan": False, "files": files, "branches": branches}
            self.assertEqual(covered_branches(plan, ["a", "b"]), ([covered], True))
            for unknown in ("c", "appended"):
                self.assertEqual(covered_branches(plan, ["a", unknown]), (branches, False))

    def test_only_excluded_files_and_empty_inventory(self):
        plan = {
            "full_scan": False,
            "files": [{"path": "a", "ranges": []}],
            "branches": ["_path NOT IN ('a')"],
        }
        self.assertEqual(covered_branches(plan, ["a"]), (["0"], True))
        self.assertEqual(covered_branches(plan, []), (["0"], True))
        self.assertEqual(covered_branches(plan, ["new"]), (plan["branches"], False))

    def test_unrecognized_evidence_widens(self):
        f = {"path": "a", "ranges": [[1, 1]]}
        for files, branches in [
            ([f], ["_path NOT IN ('a') AND (1)", "_path IN ('a') AND (1)"]),
            ([f], ["_path NOT IN ('a')"]),
            ([f], ["_path NOT IN ('a')", "_path IN ('other') AND (1)"]),
            ([f, f], ["_path NOT IN ('a', 'a')"]),
            ([{"path": "", "ranges": []}], ["_path NOT IN ('')"]),
            ([], ["1"]),
        ]:
            self.assertEqual(
                covered_branches({"files": files, "branches": branches, "full_scan": False}, []),
                (["1"], False),
            )
