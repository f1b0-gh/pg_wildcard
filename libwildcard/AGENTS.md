# Contributing

Keep this package independently buildable with its own manifest and lockfile.
Preserve ClickHouse-compatible matching, raw values, sound pruning and bounded
input handling. Do not add unsafe code or production panics. Version format
changes and retain compatibility fixtures. Run default/all-feature tests,
formatting, strict Clippy, package verification and relevant integration tests.
Keep documentation in English and preserve license notices.

## Shared skills

Use [skills-dev](https://github.com/f1b0-gh/skills-dev) for relevant work:
`skills/rust-discipline/SKILL.md` for Rust policy, `skills/rust-skills/` for
selected Rust references, and `skills/clickhouse-sql/SKILL.md` for ClickHouse.
Prefer `../skills-dev` relative to the pg_wildcard repository root, then an installed copy.
Project contracts, dependency constraints and validation commands take precedence over examples.
Keep maintained instructions and documentation in English.

## Antislop

Before completing code changes, run the pinned Antislop tool and policy from
`~/codex/lo` (`scripts/check-antislop.py` and `config/antislop.json`).
Scan the changed source and tests; adapt file selection to this repository.
Review findings in context, fix relevant issues, and explain false positives.
Report an unavailable tool or an unfinished scan instead of claiming a pass.
