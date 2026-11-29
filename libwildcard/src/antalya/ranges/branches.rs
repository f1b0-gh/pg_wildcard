// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeSet;

use super::{RangeType, predicate};
use crate::antalya::{ChError, MAX_LAKE_FILTER_BYTES, lake_filter::append_paths};
use crate::puffin::rowgroup::{Plan, PlanBudget};

/// Disjoint WHERE clauses for UNION ALL over one pinned Iceberg snapshot.
/// Apply the original scope, time window and exact match in every branch. Use
/// the column and type from the authenticated binding used to produce `plan`.
/// Unlisted and unrestricted paths pass through the fallback branch.
pub fn branch_predicates(
    column: &str,
    kind: RangeType,
    plan: &Plan,
) -> Result<Vec<String>, ChError> {
    let unrestricted = || vec![String::from("1")];
    let budget = PlanBudget::default();
    if plan.full_scan || plan.files.len() > budget.files {
        return Ok(unrestricted());
    }
    let mut seen = BTreeSet::new();
    let mut known = Vec::new();
    let mut candidates = Vec::new();
    let mut ranges = Vec::new();
    let mut path_bytes = 0;
    for file in &plan.files {
        if file.path.len() > budget.path_bytes - path_bytes || !seen.insert(&file.path) {
            return Ok(unrestricted());
        }
        path_bytes += file.path.len();
        if let Some(bounds) = &file.ranges {
            known.push(&file.path);
            if !bounds.is_empty() {
                if bounds.len() > budget.ranges - ranges.len() {
                    return Ok(unrestricted());
                }
                candidates.push(&file.path);
                ranges.extend_from_slice(bounds);
            }
        }
    }
    if known.is_empty() {
        return Ok(unrestricted());
    }
    let mut fallback = String::from("_path NOT IN (");
    if append_paths(&mut fallback, known, 1).is_none() {
        return Ok(unrestricted());
    }
    fallback.push(')');
    if candidates.is_empty() {
        return Ok(vec![fallback]);
    }

    // Ranges may also admit rows from another candidate path. The original
    // time and RE2 predicates recheck every such row within the pinned source.
    ranges.sort_unstable();
    ranges.dedup();
    let time = predicate(column, &ranges, kind)?;
    let mut covered = String::from("_path IN (");
    if append_paths(
        &mut covered,
        candidates,
        fallback.len() + time.len() + ") AND ()".len(),
    )
    .is_none()
    {
        return Ok(unrestricted());
    }
    covered.push_str(") AND (");
    covered.push_str(&time);
    covered.push(')');
    debug_assert!(fallback.len() + covered.len() <= MAX_LAKE_FILTER_BYTES);
    Ok(vec![fallback, covered])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::puffin::rowgroup::FileRanges;

    fn file(path: &str, ranges: Option<Vec<(i64, i64)>>) -> FileRanges {
        FileRanges {
            path: path.into(),
            ranges,
        }
    }

    #[test]
    fn unknown_bounds_and_excluded_paths_take_different_routes() {
        let plan = Plan {
            full_scan: false,
            files: vec![
                file("unknown", None),
                file("empty", Some(vec![])),
                file("a'\\b", Some(vec![(4, 5)])),
                file("other", Some(vec![(4, 5)])),
            ],
        };
        let branches = branch_predicates("id", RangeType::Int64, &plan).unwrap();
        assert_eq!(branches[0], "_path NOT IN ('empty', 'a\\'\\\\b', 'other')");
        assert_eq!(
            branches[1],
            "_path IN ('a\\'\\\\b', 'other') AND ((id BETWEEN toInt64('4') AND toInt64('5')))"
        );
    }

    #[test]
    fn escaped_output_budget_and_ambiguous_paths_widen_the_scan() {
        let path = "'".repeat(MAX_LAKE_FILTER_BYTES / 4);
        let selected = file(&path, Some(vec![(4, 5)]));
        for files in [
            vec![selected],
            vec![file("p", None), file("p", Some(vec![]))],
        ] {
            let plan = Plan {
                files,
                full_scan: false,
            };
            assert_eq!(
                branch_predicates("ts", RangeType::TimestampUsUtc, &plan).unwrap(),
                ["1"]
            );
        }
    }
}
