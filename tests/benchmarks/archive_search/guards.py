# SPDX-License-Identifier: Apache-2.0
"""SQL guards for the owned archive-search fixtures."""


def quote(text):
    return "'" + text.replace("\\", "\\\\").replace("'", "\\'") + "'"


def covered_branches(plan, live_paths):
    """Remove only a recognized fallback proven empty by the pinned inventory."""
    branches, files = plan["branches"], plan["files"]
    if plan["full_scan"] or not files:
        return ["1"], False
    known, candidates, seen = [], [], set()
    for f in files:
        path, ranges = f["path"], f["ranges"]
        if not isinstance(path, str) or not path or path in seen:
            return ["1"], False
        seen.add(path)
        if ranges is not None:
            if not isinstance(ranges, list):
                return ["1"], False
            known.append(path)
            if ranges:
                candidates.append(path)
    if not known:
        return ["1"], False
    fallback = "_path NOT IN (" + ", ".join(map(quote, known)) + ")"
    if len(branches) != 1 + bool(candidates) or branches.count(fallback) != 1:
        return ["1"], False
    covered = [branch for branch in branches if branch != fallback]
    if candidates:
        prefix = "_path IN (" + ", ".join(map(quote, candidates)) + ") AND ("
        if not covered[0].startswith(prefix) or not covered[0].endswith(")"):
            return ["1"], False
    if not set(live_paths).issubset(known):
        return branches, False
    return covered or ["0"], True
