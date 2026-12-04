#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Calibrate libwildcard's optional Quickwit candidate-density cutoff from training data."""

import argparse
from dataclasses import dataclass
from fractions import Fraction
import hashlib
import json
from pathlib import Path
import sys

MAX_BYTES = 4 << 20
MAX_PATTERNS = 256
MAX_PAIRS = 1024
BASIS = 10_000
U64_MAX = (1 << 64) - 1


@dataclass(frozen=True)
class Trial:
    density: Fraction
    demand: int
    hot: int
    source: int


def require(condition, message):
    if not condition:
        raise ValueError(message)


def fields(obj, names):
    require(
        isinstance(obj, dict) and obj.keys() == set(names), "unexpected input fields"
    )


def label(value):
    require(
        isinstance(value, str) and 0 < len(value.encode("utf-8")) <= 512,
        "labels must be nonempty and at most 512 UTF-8 bytes",
    )
    return value


def natural(value, maximum):
    require(
        type(value) is int and 0 <= value <= maximum, "unsigned integer out of range"
    )
    return value


def twice_median(values):
    values.sort()
    mid = len(values) // 2
    return values[mid] + values[(len(values) - 1) // 2]


def training(data):
    fields(data, ["role", "deployment", "snapshot", "patterns"])
    require(data["role"] == "training", "expected training data only")
    label(data["deployment"])
    label(data["snapshot"])
    samples = data["patterns"]
    require(
        isinstance(samples, list) and 1 <= len(samples) <= MAX_PATTERNS,
        "expected 1 through 256 training patterns",
    )
    seen = set()
    rows = []
    for sample in samples:
        fields(sample, ["pattern", "candidate_upper", "visible", "paired_ns"])
        name = label(sample["pattern"])
        require(name not in seen, "duplicate training pattern")
        seen.add(name)
        visible = natural(sample["visible"], U64_MAX)
        require(visible > 0, "visible row count must be positive")
        count = natural(sample["candidate_upper"], visible)
        pairs = sample["paired_ns"]
        require(
            isinstance(pairs, list) and 1 <= len(pairs) <= MAX_PAIRS,
            "expected 1 through 1024 paired observations per pattern",
        )
        hot, source = [], []
        for pair in pairs:
            require(
                isinstance(pair, list) and len(pair) == 2,
                "expected paired [hot_ns, source_ns]",
            )
            hot.append(natural(pair[0], U64_MAX))
            source.append(natural(pair[1], U64_MAX))
        # CandidateCutoff::choose selects Quickwit exactly when demand <= cutoff.
        demand = (count * BASIS + visible - 1) // visible
        rows.append(
            Trial(
                Fraction(count, visible),
                demand,
                twice_median(hot),
                twice_median(source),
            )
        )
    return sorted(rows, key=lambda r: r.density)


def fit(rows):
    # Rows with the same required integer cutoff cannot be split by the deployed API.
    cuts = [0]
    for lower, upper in zip(rows, rows[1:]):
        if lower.demand < upper.demand:
            midpoint = int((lower.density + upper.density) * (BASIS // 2))
            cuts.append(max(lower.demand, min(upper.demand - 1, midpoint)))
    if len(cuts) == 1:
        return None
    cuts.append(BASIS)
    loss = sum(row.source for row in rows)
    best = None
    i = 0
    for cut in cuts:
        while i < len(rows) and rows[i].demand <= cut:
            loss += rows[i].hot - rows[i].source
            i += 1
        candidate = (loss, -cut)
        if best is None or candidate < best:
            best = candidate
    return -best[1]


def calibrate(data):
    rows = training(data)
    baseline = sum(r.hot for r in rows)
    cv = 0
    for i, row in enumerate(rows):
        cut = fit(rows[:i] + rows[i + 1 :])
        cv += row.hot if cut is None or row.demand <= cut else row.source
    cut = fit(rows) if cv < baseline else None
    if cut == BASIS:
        cut = None
    return {
        "deployment": data["deployment"],
        "training_snapshot": data["snapshot"],
        "patterns": len(rows),
        "candidate_cutoff_bp": cut,
        # Keep half-nanosecond medians exact without floating-point costs.
        "always_hot_twice_ns": baseline,
        "leave_one_pattern_out_twice_ns": cv,
    }


def distinct(pairs):
    out = {}
    for key, value in pairs:
        require(key not in out, "duplicate JSON key")
        out[key] = value
    return out


def integer(text):
    require(len(text) <= 20, "integer is too long")
    return int(text)


def run(path):
    with path.open("rb") as stream:
        raw = stream.read(MAX_BYTES + 1)
    require(len(raw) <= MAX_BYTES, "training input exceeds 4 MiB")
    try:
        data = json.loads(raw, object_pairs_hook=distinct, parse_int=integer)
    except (UnicodeError, RecursionError, json.JSONDecodeError) as error:
        raise ValueError("invalid training JSON") from error
    result = calibrate(data)
    result["training_sha256"] = hashlib.sha256(raw).hexdigest()
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("training", type=Path)
    try:
        print(json.dumps(run(parser.parse_args().training), indent=2))
    except (OSError, ValueError) as exc:
        print(str(exc), file=sys.stderr)
        sys.exit(2)
