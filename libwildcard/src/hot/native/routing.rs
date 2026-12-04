// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
use thiserror::Error;

/// A deployment-calibrated crossover for searches over a single installed hot backend.
#[derive(Clone, Copy, Debug)]
pub struct CandidateCutoff(u16);

#[derive(Clone, Copy, Debug, Error)]
#[error("candidate cutoff must be between 0 and 10000 basis points")]
pub struct InvalidCutoff;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchRoute {
    Quickwit,
    /// Use the exact source path, optionally with its own certified Puffin or Ursus pruning.
    Originals,
}

impl CandidateCutoff {
    pub fn basis_points(value: u16) -> Result<Self, InvalidCutoff> {
        (value <= 10_000)
            .then_some(Self(value))
            .ok_or(InvalidCutoff)
    }

    /// Use a candidate upper bound from the current publication, including every uncovered
    /// and overflow occurrence. The threshold is a latency choice. Both routes require
    /// exact verification. Unknown statistics can use the full row count as the bound.
    pub fn choose(self, upper_bound: u64, visible: u64) -> SearchRoute {
        if u128::from(upper_bound) * 10_000 <= u128::from(visible) * u128::from(self.0) {
            SearchRoute::Quickwit
        } else {
            SearchRoute::Originals
        }
    }
}

use super::{
    CompleteSearch, LeafSearch, PageSizes, ResidentOriginals, SearchError, cursor::VerifiedBatch,
};
use crate::core::{Matcher, View};
use crate::quickwit::{OccurrenceRange, SplitCatalog, SplitOptions, candidate_upper_bound_for};
use std::collections::BTreeMap;
use std::ops::ControlFlow;

/// No crossover is enabled until one is calibrated for the deployment.
#[derive(Clone, Copy, Debug, Default)]
pub struct SearchPolicy {
    pub cutoff: Option<CandidateCutoff>,
    pub splits: SplitOptions,
    pub pages: PageSizes,
}

pub enum RoutedSearch<'a> {
    Quickwit(Box<LeafSearch<'a>>),
    Originals(Box<SourceScan<'a>>),
}

/// Source route for a verified projection. A lake consumer may instead run its own
/// snapshot-bound authoritative search for the same pattern and scope.
pub struct SourceScan<'a> {
    source: &'a ResidentOriginals,
    matcher: Matcher,
    rows: std::ops::Range<usize>,
}
struct ScanProgress {
    cache: crate::core::verify::MatchCache,
    receipt: CompleteSearch,
    batch: VerifiedBatch,
    position: usize,
}

impl SourceScan<'_> {
    pub fn generation(&self) -> &crate::quickwit::Generation {
        self.source.generation()
    }

    fn progress(&self) -> ScanProgress {
        ScanProgress {
            cache: self.matcher.create_cache(),
            receipt: CompleteSearch::start(),
            batch: VerifiedBatch::default(),
            position: self.rows.start,
        }
    }

    fn advance(
        &self,
        state: &mut ScanProgress,
        visit: &mut impl FnMut(&[i64]) -> ControlFlow<()>,
    ) -> Result<bool, SearchError> {
        let end = state.position.saturating_add(128).min(self.rows.end);
        for (id, value) in self.source.ordered_chunk(state.position, end) {
            state.batch.record(
                id,
                self.matcher.is_match_with(&mut state.cache, value),
                &mut state.receipt,
                visit,
            )?;
        }
        state.position = end;
        if end == self.rows.end {
            state.batch.flush(visit)?;
        }
        Ok(end == self.rows.end)
    }

    pub fn run(
        self,
        visit: &mut impl FnMut(&[i64]) -> ControlFlow<()>,
    ) -> Result<CompleteSearch, SearchError> {
        let mut state = self.progress();
        while !self.advance(&mut state, visit)? {}
        Ok(state.receipt)
    }

    /// Yield to the caller's runtime between bounded groups of originals.
    pub async fn run_cooperatively<F: std::future::Future<Output = ()>>(
        self,
        visit: &mut impl FnMut(&[i64]) -> ControlFlow<()>,
        mut yield_between: impl FnMut() -> F,
    ) -> Result<CompleteSearch, SearchError> {
        let mut state = self.progress();
        while !self.advance(&mut state, visit)? {
            yield_between().await;
        }
        Ok(state.receipt)
    }
}

impl<'a> RoutedSearch<'a> {
    /// Supply complete published frequencies to activate a measured cost cutoff. A stale
    /// catalog always falls back to this projection's verified source. No data crosses scopes.
    pub fn plan(
        source: &'a ResidentOriginals,
        catalog: &'a SplitCatalog,
        pattern: &str,
        frequencies: Option<&BTreeMap<String, u64>>,
        policy: SearchPolicy,
    ) -> Result<Self, SearchError> {
        Self::for_scope(source, catalog, pattern, frequencies, policy, None)
    }

    /// Apply the requested ID predicate to either the indexed route or its source fallback.
    pub fn plan_scoped(
        source: &'a ResidentOriginals,
        catalog: &'a SplitCatalog,
        pattern: &str,
        frequencies: Option<&BTreeMap<String, u64>>,
        policy: SearchPolicy,
        scope: OccurrenceRange,
    ) -> Result<Self, SearchError> {
        Self::for_scope(source, catalog, pattern, frequencies, policy, Some(scope))
    }
    fn for_scope(
        source: &'a ResidentOriginals,
        catalog: &'a SplitCatalog,
        pattern: &str,
        frequencies: Option<&BTreeMap<String, u64>>,
        policy: SearchPolicy,
        scope: Option<OccurrenceRange>,
    ) -> Result<Self, SearchError> {
        let pinned = source.bound_to(catalog);
        let mut route = if pinned {
            SearchRoute::Quickwit
        } else {
            SearchRoute::Originals
        };
        if let (true, Some(cutoff)) = (pinned, policy.cutoff) {
            let rows = source.len() as u64;
            let upper = match (frequencies, catalog.certified_overflow_count()) {
                (Some(freq), Some(overflow)) => candidate_upper_bound_for(
                    pattern.as_bytes(),
                    freq,
                    rows,
                    (overflow as u64).saturating_add(source.uncovered_ids().len() as u64),
                    policy.splits.predicate,
                )?,
                _ => rows,
            };
            route = cutoff.choose(upper, rows);
        }
        Ok(match route {
            SearchRoute::Quickwit => Self::Quickwit(Box::new(LeafSearch::for_scope(
                source,
                catalog,
                pattern,
                frequencies.unwrap_or(&BTreeMap::new()),
                policy.splits,
                policy.pages,
                scope,
            )?)),
            SearchRoute::Originals => Self::Originals(Box::new(SourceScan {
                source,
                matcher: Matcher::wildcard(pattern, View::Raw)?,
                rows: source.row_positions(scope),
            })),
        })
    }
}
