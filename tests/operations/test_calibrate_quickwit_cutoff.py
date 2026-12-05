# SPDX-License-Identifier: Apache-2.0
import copy
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import calibrate_quickwit_cutoff as cc


def sample(count, hot, source, name):
    return {
        "pattern": name,
        "candidate_upper": count,
        "visible": 100,
        "paired_ns": [[hot, source]],
    }


def dataset():
    return {
        "role": "training",
        "deployment": "qa",
        "snapshot": "1",
        "patterns": [
            sample(10, 1, 7, "a"),
            sample(10, 1, 7, "b"),
            sample(90, 11, 2, "c"),
            sample(90, 11, 2, "d"),
        ],
    }


class CalibrationTest(unittest.TestCase):
    def test_separates_equal_density_groups_and_preserves_a_baseline_tie(self):
        data = dataset()
        result = cc.calibrate(data)
        self.assertEqual(result["candidate_cutoff_bp"], 5000)
        self.assertLess(
            result["leave_one_pattern_out_twice_ns"], result["always_hot_twice_ns"]
        )
        data["patterns"].reverse()
        self.assertEqual(cc.calibrate(data), result)
        for p in data["patterns"]:
            p["paired_ns"] = [[1, 1], [9, 9]]
        self.assertIsNone(cc.calibrate(data)["candidate_cutoff_bp"])

    def test_handles_uninformative_and_unrepresentable_samples(self):
        data = dataset()
        data["patterns"] = data["patterns"][:1]
        self.assertIsNone(cc.calibrate(data)["candidate_cutoff_bp"])
        a = sample(1, 1, 100, "left")
        b = sample(2, 100, 1, "right")
        a["visible"] = b["visible"] = 100000
        data["patterns"] = [a, b]
        self.assertIsNone(cc.calibrate(data)["candidate_cutoff_bp"])
        self.assertEqual(cc.twice_median([0, 5]), 5)

    def test_cost_tie_prefers_more_hot_queries(self):
        data = dataset()
        data["patterns"] += [sample(50, 5, 5, "middle")]
        self.assertEqual(cc.fit(cc.training(data)), 7000)
        for p in data["patterns"]:
            p["paired_ns"] = [[100, 1]]
        self.assertEqual(cc.calibrate(data)["candidate_cutoff_bp"], 0)

    def test_rejects_bad_counts_unpaired_data_and_test_information(self):
        for key, bad in [
            ("candidate_upper", 101),
            ("visible", 0),
            ("visible", True),
            ("candidate_upper", -1),
            ("paired_ns", [[1]]),
            ("paired_ns", []),
            ("paired_ns", [[1.5, 2]]),
            ("paired_ns", [[0, 2**64]]),
        ]:
            data = dataset()
            data["patterns"][0][key] = bad
            with self.assertRaises(ValueError):
                cc.calibrate(data)
        for mutate in [
            lambda d: d.update(heldout=[]),
            lambda d: d.update(role="test"),
            lambda d: d["patterns"].append(copy.copy(d["patterns"][0])),
        ]:
            data = dataset()
            mutate(data)
            with self.assertRaises(ValueError):
                cc.calibrate(data)

    def test_rejects_duplicate_fields_deep_json_and_oversize_file(self):
        with tempfile.TemporaryDirectory() as root:
            file = Path(root) / "training.json"
            for body in [
                b'{"role":"test","role":"training"}',
                b"[" * 8192 + b"]" * 8192,
                b" " * (cc.MAX_BYTES + 1),
            ]:
                file.write_bytes(body)
                with self.assertRaises(ValueError):
                    cc.run(file)
