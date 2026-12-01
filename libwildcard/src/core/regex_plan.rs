// SPDX-License-Identifier: Apache-2.0
//! Regex -> gram query.
//!
//! A sound analysis over `regex-syntax`'s HIR: inside each
//! concatenation, maximal runs of literal bytes become AND-ed literal grams;
//! alternations become OR; optional parts and classes become `All`. It never
//! produces false negatives. Bounded prefix/suffix extraction adds grams across
//! finite alternatives and small classes. An otherwise unfiltered pattern can
//! use a finite run of mandatory interior literals and classes.

use regex_syntax::ParserBuilder;
use regex_syntax::hir::literal::{ExtractKind, Extractor};
use regex_syntax::hir::{Class, Hir, HirKind, Look};
use thiserror::Error;

use crate::core::grams;
use crate::core::query::GramQuery;
use crate::core::views::View;

const MAX_CLASS_CHOICES: usize = 16;
const MAX_ALTERNATIVES: usize = 32;
const MAX_EXTRACTED_GRAMS: usize = 128;

#[derive(Debug, Error)]
pub enum PlanError {
    #[error(transparent)]
    TooLong(#[from] crate::core::pattern::PatternTooLong),
    #[error("invalid regex: {0}")]
    Syntax(String),
}

/// Plan a regex searched (unanchored, like Postgres `~`) in `view`.
pub fn plan_regex(
    pattern: &str,
    view: View,
    case_insensitive: bool,
) -> Result<GramQuery, PlanError> {
    crate::core::pattern::check_pattern_len(pattern.as_bytes())?;
    plan_translated_regex(pattern, view, case_insensitive)
}

/// Only called with admitted source or the bounded expansion from `re2::to_rust`.
pub(crate) fn plan_translated_regex(
    pattern: &str,
    view: View,
    case_insensitive: bool,
) -> Result<GramQuery, PlanError> {
    let hir = ParserBuilder::new()
        .utf8(false)
        .case_insensitive(case_insensitive)
        .build()
        .parse(pattern)
        .map_err(|e| PlanError::Syntax(e.to_string()))?;
    Ok(hir_query(&hir, view))
}

fn hir_query(hir: &Hir, view: View) -> GramQuery {
    let plan = literal_and_boundary_query(hir, view);
    if plan.is_all() {
        interior_query(hir, view).unwrap_or(GramQuery::All)
    } else {
        plan
    }
}

fn literal_and_boundary_query(hir: &Hir, view: View) -> GramQuery {
    GramQuery::and(vec![
        walk(hir, view),
        boundary_query(hir, view, ExtractKind::Prefix),
        boundary_query(hir, view, ExtractKind::Suffix),
    ])
}

/// Each match contains at least one of the extracted literals, including when
/// extraction shortens them to fit its limits. Keep ALL alternatives: dropping
/// an OR branch would be unsound. Empty/short literals naturally widen to All.
/// No edge grams are inferred here: a match boundary is not a value boundary.
fn boundary_query(hir: &Hir, view: View, kind: ExtractKind) -> GramQuery {
    let seq = Extractor::new()
        .kind(kind)
        .limit_class(MAX_CLASS_CHOICES)
        .limit_repeat(4)
        .limit_literal_len(64)
        .limit_total(MAX_ALTERNATIVES)
        .extract(hir);
    let Some(literals) = seq.literals() else {
        return GramQuery::All;
    };
    // At most 128 gram occurrences per direction (256 additional overall).
    // This bounds the added posting work, not the legacy plan's size.
    if literals
        .iter()
        .map(|l| l.as_bytes().len().saturating_sub(2))
        .sum::<usize>()
        > MAX_EXTRACTED_GRAMS
    {
        return GramQuery::All;
    }
    GramQuery::or(
        literals
            .iter()
            .map(|l| lit_query(view, l.as_bytes(), false, false))
            .collect(),
    )
}

/// Traverse mandatory concatenations in match order. Captures preserve adjacency.
/// A required repetition contains its body, but a neighbour need not touch a
/// particular copy of that body. Start a fresh run on both sides of it.
fn interior_query(hir: &Hir, view: View) -> Option<GramQuery> {
    if hir.properties().minimum_len()? < 3 {
        return None;
    }
    let mut pending = vec![(std::slice::from_ref(hir), false)];
    let mut run = Vec::with_capacity(3);
    let mut repeated_literal = None;
    // Charge frame exits too. Never enqueue a whole attacker-sized concatenation.
    for _ in 0..256 {
        let Some((nodes, reset_after)) = pending.last_mut() else {
            break;
        };
        let Some((atom, tail)) = nodes.split_first() else {
            if *reset_after {
                run.clear();
            }
            pending.pop();
            continue;
        };
        *nodes = tail;
        match atom.kind() {
            HirKind::Concat(parts) => pending.push((parts, false)),
            HirKind::Capture(c) => pending.push((std::slice::from_ref(&c.sub), false)),
            HirKind::Repetition(r) if r.min > 0 => {
                // Keep the existing interior run if we find one. Otherwise, a
                // short literal repeated consecutively supplies a crossing gram.
                if repeated_literal.is_none()
                    && let HirKind::Literal(literal) = r.sub.kind()
                {
                    repeated_literal = match literal.0.as_ref() {
                        [a] if r.min >= 3 => Some(lit_query(view, &[*a; 3], false, false)),
                        [a, b] if r.min >= 2 => {
                            Some(lit_query(view, &[*a, *b, *a, *b], false, false))
                        }
                        _ => None,
                    };
                }
                run.clear();
                pending.push((std::slice::from_ref(&r.sub), true));
            }
            _ => {
                let Some(choices) = finite_atom_choices(atom) else {
                    run.clear();
                    continue;
                };
                run.push((atom, choices));
                let min_bytes = run
                    .iter()
                    .map(|(h, _)| h.properties().minimum_len())
                    .sum::<Option<usize>>()?;
                if min_bytes < 3 {
                    continue;
                }
                // Every atom contributes at least one byte, so at most three
                // atoms enter this product. Expand once across the whole pattern.
                let alternatives: usize = run.iter().map(|(_, n)| n).product();
                let max_bytes = run
                    .iter()
                    .map(|(h, _)| h.properties().maximum_len())
                    .sum::<Option<usize>>()?;
                if alternatives <= MAX_ALTERNATIVES
                    && alternatives * max_bytes <= 256
                    && alternatives * (max_bytes - 2) <= MAX_EXTRACTED_GRAMS
                {
                    let fragment = Hir::concat(run.iter().map(|(h, _)| (*h).clone()).collect());
                    return Some(boundary_query(&fragment, view, ExtractKind::Prefix));
                }
                run.remove(0);
            }
        }
    }
    repeated_literal
}

/// Bound both the class range scan and the HIR later cloned for extraction.
fn finite_atom_choices(atom: &Hir) -> Option<usize> {
    let count = match atom.kind() {
        HirKind::Literal(l) if (1..=3).contains(&l.0.len()) => 1,
        HirKind::Class(Class::Unicode(c)) if c.ranges().len() <= MAX_CLASS_CHOICES => {
            c.ranges().iter().map(|range| range.len()).sum()
        }
        HirKind::Class(Class::Bytes(c)) if c.ranges().len() <= MAX_CLASS_CHOICES => {
            c.ranges().iter().map(|range| range.len()).sum()
        }
        _ => return None,
    };
    (1..=MAX_CLASS_CHOICES).contains(&count).then_some(count)
}

/// A single-position literal: plain literal bytes, or (in case-folding views)
/// a class that is exactly the upper/lower pair of one ASCII letter.
fn literal_bytes(h: &Hir, view: View) -> Option<Vec<u8>> {
    match h.kind() {
        HirKind::Literal(l) => Some(l.0.to_vec()),
        HirKind::Class(c) if view.folds_case() => {
            let pair: Vec<(u32, u32)> = match c {
                Class::Unicode(u) => u
                    .ranges()
                    .iter()
                    .map(|r| (r.start() as u32, r.end() as u32))
                    .collect(),
                Class::Bytes(b) => b
                    .ranges()
                    .iter()
                    .map(|r| (r.start() as u32, r.end() as u32))
                    .collect(),
            };
            let chars: Vec<u32> = pair.iter().flat_map(|&(a, b)| a..=b).take(3).collect();
            match chars.as_slice() {
                [a, b] if *a < 128 && *b < 128 && (*a as u8).eq_ignore_ascii_case(&(*b as u8)) => {
                    Some(vec![(*a as u8).to_ascii_lowercase()])
                }
                [a] if *a < 128 => Some(vec![*a as u8]),
                _ => None,
            }
        }
        _ => None,
    }
}

fn lit_query(view: View, buf: &[u8], at_start: bool, at_end: bool) -> GramQuery {
    let lit = if view.folds_case() {
        buf.to_ascii_lowercase()
    } else {
        buf.to_vec()
    };
    GramQuery::all_of(grams::literal_grams(view, &lit, at_start, at_end))
}

fn walk(h: &Hir, view: View) -> GramQuery {
    match h.kind() {
        HirKind::Empty | HirKind::Look(_) | HirKind::Class(_) => match literal_bytes(h, view) {
            Some(b) => lit_query(view, &b, false, false),
            None => GramQuery::All,
        },
        HirKind::Literal(l) => lit_query(view, &l.0, false, false),
        HirKind::Repetition(r) if r.min == 0 => GramQuery::All,
        HirKind::Repetition(r) => walk(&r.sub, view),
        HirKind::Capture(c) => walk(&c.sub, view),
        HirKind::Alternation(subs) => GramQuery::or(subs.iter().map(|s| walk(s, view)).collect()),
        HirKind::Concat(subs) => {
            let mut parts = Vec::new();
            let mut buf: Vec<u8> = Vec::new();
            let mut buf_at_start = false;
            // True only right after `\A`: regex search is unanchored by default.
            let mut at_text_start = false;
            for s in subs {
                if let Some(b) = literal_bytes(s, view) {
                    if buf.is_empty() {
                        buf_at_start = at_text_start;
                    }
                    buf.extend(b);
                    continue;
                }
                match s.kind() {
                    HirKind::Look(Look::Start) => {
                        // `\A` (or `^` without multi-line): following literal touches the start
                        if buf.is_empty() {
                            at_text_start = true;
                            continue;
                        }
                    }
                    HirKind::Look(Look::End) => {
                        if !buf.is_empty() {
                            parts.push(lit_query(view, &buf, buf_at_start, true));
                            buf.clear();
                        }
                        continue;
                    }
                    _ => {}
                }
                if !buf.is_empty() {
                    parts.push(lit_query(view, &buf, buf_at_start, false));
                    buf.clear();
                }
                parts.push(walk(s, view));
                at_text_start = false;
            }
            if !buf.is_empty() {
                parts.push(lit_query(view, &buf, buf_at_start, false));
            }
            GramQuery::and(parts)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Diagnostic only: compare the three analyses on the same translated HIR.
    /// Run optimized, --ignored --nocapture. No wall-clock acceptance threshold.
    #[test]
    #[ignore = "manual planner-cost microbenchmark"]
    fn planning_cost_diagnostic() {
        use std::hint::black_box;
        use std::time::Instant;
        for pattern in [
            "ab(cd|ef)gh",
            "a[bc]d",
            "run[0-3][.]exe",
            "^(ab|xy)[0-9]z$",
            "powershell.*encodedcommand",
            "[a-z]{6}",
            r"\d+/v[12]/\d+",
            r"\d+[a-h][i-p][q-x]\d+",
        ] {
            let translated = crate::core::re2::to_rust(pattern).unwrap();
            let hir = ParserBuilder::new()
                .utf8(false)
                .build()
                .parse(&translated)
                .unwrap();
            let mut analyses = [
                ("literal", walk as fn(&Hir, View) -> GramQuery),
                ("boundary", literal_and_boundary_query),
                ("interior", hir_query),
            ];
            for round in 0..4 {
                for (name, analyze) in analyses {
                    let start = Instant::now();
                    for _ in 0..2000 {
                        black_box(analyze(black_box(&hir), View::Raw));
                    }
                    println!(
                        "pattern={pattern:?} analysis={name} round={round} ns_per_plan={}",
                        start.elapsed().as_nanos() / 2000
                    );
                }
                analyses.reverse();
            }
        }
    }

    fn p(re: &str, view: View, ci: bool) -> String {
        format!("{}", plan_regex(re, view, ci).unwrap())
    }

    #[test]
    fn literals_and_alternation() {
        let q = p(
            "powershell(\\.exe)? -enc(odedcommand)? [A-Za-z0-9+/=]{20,}",
            View::Raw,
            false,
        );
        assert!(
            q.contains("raw:\"pow\"") && q.contains("raw:\"-en\""),
            "{q}"
        );
        let q = p("(evil|bad)\\.com", View::Raw, false);
        assert!(q.contains("OR("), "{q}");
        assert_eq!(p(".*", View::Raw, false), "ALL");
        assert_ne!(p("a[bc]d", View::Raw, false), "ALL");
    }

    #[test]
    fn anchors() {
        let q = p("^GET /admin", View::Raw, false);
        assert!(q.contains("raw:\"^GE\""), "{q}");
        let q = p("\\.php$", View::Raw, false);
        assert!(q.contains("raw:\"hp$\""), "{q}");
    }

    #[test]
    fn case_insensitive_uses_folded_literals() {
        let q = p("CMD\\.EXE", View::Lower, true);
        assert!(q.contains("lower:\"cmd\""), "{q}");
        // Small raw-view case alternatives can now be enumerated safely.
        assert_ne!(p("cmd", View::Raw, true), "ALL");
    }

    #[test]
    fn rejects_bad_regex() {
        assert!(plan_regex("(", View::Raw, false).is_err());
    }

    #[test]
    fn finite_boundaries_reject_unrelated_candidates() {
        for (pattern, positives, negative) in [
            ("ab(cd|ef)gh", vec!["xxabcdgh", "abefgh"], "abxxgh"),
            ("a[bc]d", vec!["abd", "acd"], "aed"),
            ("run[0-3][.]exe", vec!["run0.exe", "run3.exe"], "run9.exe"),
            ("^(ab|xy)[0-9]z$", vec!["ab0z", "xy9z"], "qq1z"),
        ] {
            let q = plan_regex(pattern, View::Raw, false).unwrap();
            for value in positives {
                assert!(
                    q.eval_sorted(&grams::value_grams(View::Raw, value.as_bytes())),
                    "{pattern}: {value}"
                );
            }
            assert!(
                !q.eval_sorted(&grams::value_grams(View::Raw, negative.as_bytes())),
                "unfiltered {pattern}: {q}"
            );
        }
    }

    #[test]
    fn extraction_budget_preserves_the_existing_filter() {
        // 16 alternatives * >8 trigrams exceeds the added per-direction budget.
        let pattern = "[a-p]0123456789[q-z]";
        let hir = ParserBuilder::new().build().parse(pattern).unwrap();
        assert!(boundary_query(&hir, View::Raw, ExtractKind::Prefix).is_all());
        let plan = plan_regex(pattern, View::Raw, false).unwrap();
        assert!(!plan.is_all());
        for first in b'a'..=b'p' {
            for last in b'q'..=b'z' {
                let value = [vec![first], b"0123456789".to_vec(), vec![last]].concat();
                assert!(plan.eval_sorted(&grams::value_grams(View::Raw, &value)));
            }
        }
    }
}
