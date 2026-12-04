// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
mod first_page;

use super::{Coverage, ResidentOriginals};
use crate::core::{
    Matcher, View,
    pattern::PatternTooLong,
    verify::{MatchCache, MatchError},
};
use crate::quickwit::{
    Generation, OccurrenceRange, Query, Split, SplitCatalog, SplitOptions, SplitPlan,
};
use std::collections::{BTreeMap, HashSet};
use std::ops::ControlFlow;
use thiserror::Error;

/// Begin with a bounded ID page, then fetch up to the exact remaining count.
#[derive(Clone, Copy, Debug)]
pub struct PageSizes {
    first: usize,
    maximum: usize,
}
impl Default for PageSizes {
    fn default() -> Self {
        Self {
            first: 128,
            maximum: 4096,
        }
    }
}
impl PageSizes {
    pub fn new(first: usize, maximum: usize) -> Result<Self, SearchError> {
        if first == 0 || first > maximum || maximum > 4096 {
            return Err(SearchError::PageSize);
        }
        Ok(Self { first, maximum })
    }
}

/// A signed occurrence ID and its native 0.9.1 search-after address.
#[derive(Clone, Debug)]
pub struct LeafHit {
    pub id: i64,
    pub split_id: String,
    pub segment: u32,
    pub document: u32,
}

/// Transport adapters must request an exact count and decode the signed i64 fast field.
#[derive(Debug)]
pub struct LeafPage {
    pub total: u64,
    pub attempted: u64,
    pub successful: u64,
    pub failed: u64,
    pub hits: Vec<LeafHit>,
}

#[derive(Debug)]
pub struct LeafRequest<'a> {
    pub generation: &'a Generation,
    pub splits: &'a [&'a Split],
    pub query: &'a Query,
    pub after: Option<&'a LeafHit>,
    pub limit: usize,
}

/// Returned only after all candidate pages and all local coverage gaps have been verified.
#[non_exhaustive]
#[derive(Debug)]
pub struct CompleteSearch {
    pub pages: u64,
    pub candidates: u64,
    pub rechecked: u64,
    pub matches: u64,
}

impl CompleteSearch {
    pub(super) fn start() -> Self {
        Self {
            pages: 0,
            candidates: 0,
            rechecked: 0,
            matches: 0,
        }
    }
}

#[derive(Debug, Error)]
pub enum SearchError {
    #[error("originals and index coverage must belong to the same pinned generation")]
    Binding,
    #[error("page sizes must satisfy 1 <= first <= maximum <= 4096")]
    PageSize,
    #[error("candidate page is partial, unordered or inconsistent with the sealed inventory")]
    Page,
    #[error("original occurrence or its published coverage is inconsistent")]
    Original,
    #[error("search was interrupted")]
    Cancelled,
    #[error("candidate stream was not exhausted successfully")]
    Unfinished,
    #[error(transparent)]
    Matcher(#[from] MatchError),
    #[error(transparent)]
    Pattern(#[from] PatternTooLong),
}

/// A single search over a verified immutable generation. Each output batch is provisional
/// until `finish` succeeds. Dropping the cursor after any transport error abandons it.
pub struct LeafSearch<'a> {
    source: &'a ResidentOriginals,
    scope: Option<OccurrenceRange>,
    gaps: &'a [i64],
    remote_excludes: &'a [i64],
    plan: SplitPlan<'a>,
    split_ids: HashSet<&'a str>,
    selected_documents: u64,
    sizes: PageSizes,
    total: Option<u64>,
    after: Option<LeafHit>,
    failed: bool,
    receipt: CompleteSearch,
    gap: usize,
    overflow: usize,
    matcher: Matcher,
    cache: MatchCache,
}

impl<'a> LeafSearch<'a> {
    pub fn new(
        source: &'a ResidentOriginals,
        catalog: &'a SplitCatalog,
        pattern: &str,
        frequencies: &BTreeMap<String, u64>,
        options: SplitOptions,
        sizes: PageSizes,
    ) -> Result<Self, SearchError> {
        Self::for_scope(source, catalog, pattern, frequencies, options, sizes, None)
    }

    /// Apply an explicit inclusive occurrence-ID predicate to remote and local hits.
    pub fn new_scoped(
        source: &'a ResidentOriginals,
        catalog: &'a SplitCatalog,
        pattern: &str,
        frequencies: &BTreeMap<String, u64>,
        options: SplitOptions,
        sizes: PageSizes,
        scope: OccurrenceRange,
    ) -> Result<Self, SearchError> {
        Self::for_scope(
            source,
            catalog,
            pattern,
            frequencies,
            options,
            sizes,
            Some(scope),
        )
    }

    pub(super) fn for_scope(
        source: &'a ResidentOriginals,
        catalog: &'a SplitCatalog,
        pattern: &str,
        frequencies: &BTreeMap<String, u64>,
        options: SplitOptions,
        sizes: PageSizes,
        scope: Option<OccurrenceRange>,
    ) -> Result<Self, SearchError> {
        if !source.bound_to(catalog) {
            return Err(SearchError::Binding);
        }
        let matcher = Matcher::wildcard(pattern, View::Raw)?;
        let cache = matcher.create_cache();
        let gaps = source.uncovered_ids();
        let (plan, gaps) = if let Some(scope) = scope {
            (
                catalog.select_scoped(pattern.as_bytes(), frequencies, options, scope, |s| {
                    source.split_bounds(&s.id)
                })?,
                &gaps[scope.positions(gaps)],
            )
        } else {
            (
                catalog.select(pattern.as_bytes(), frequencies, options)?,
                gaps,
            )
        };
        let split_ids = plan.splits.iter().map(|s| s.id.as_str()).collect();
        let selected_documents = plan.splits.iter().map(|s| s.documents).sum();
        let total = plan.splits.is_empty().then_some(0);
        Ok(Self {
            source,
            scope,
            gaps,
            remote_excludes: if scope.is_some() && options.local_overflow {
                catalog.certified_overflow_ids().unwrap_or_default()
            } else {
                &[]
            },
            plan,
            split_ids,
            selected_documents,
            sizes,
            total,
            after: None,
            failed: false,
            receipt: CompleteSearch::start(),
            gap: 0,
            overflow: 0,
            matcher,
            cache,
        })
    }

    pub fn generation(&self) -> &Generation {
        self.source.generation()
    }

    pub fn request(&self) -> Option<LeafRequest<'_>> {
        if self.failed || self.total == Some(self.receipt.candidates) {
            return None;
        }
        let limit = self.total.map_or(self.sizes.first, |n| {
            (n - self.receipt.candidates).min(self.sizes.maximum as u64) as usize
        });
        Some(LeafRequest {
            generation: self.source.generation(),
            splits: &self.plan.splits,
            query: &self.plan.leaf_query,
            after: self.after.as_ref(),
            limit,
        })
    }

    /// Reject a whole malformed page before forwarding any of its hits. A rejected page
    /// or interrupted visitor permanently prevents this cursor from issuing a receipt.
    pub fn accept(
        &mut self,
        page: LeafPage,
        visit: &mut impl FnMut(&[i64]) -> ControlFlow<()>,
    ) -> Result<(), SearchError> {
        let result = self.accept_inner(page, visit);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn accept_inner(
        &mut self,
        mut page: LeafPage,
        visit: &mut impl FnMut(&[i64]) -> ControlFlow<()>,
    ) -> Result<(), SearchError> {
        let limit = self.request().ok_or(SearchError::Unfinished)?.limit;
        let splits = self.plan.splits.len() as u64;
        let received = self
            .receipt
            .candidates
            .checked_add(page.hits.len() as u64)
            .ok_or(SearchError::Page)?;
        if self
            .plan
            .expected_remote_hits
            .is_some_and(|n| n != page.total)
            || page.failed != 0
            || page.successful != splits
            || page.attempted < splits
            || self.total.is_some_and(|n| n != page.total)
            || page.total > self.selected_documents
            || page.hits.len() > limit
            || received > page.total
            || (page.hits.is_empty() && received != page.total)
        {
            return Err(SearchError::Page);
        }
        let mut last = self.after.as_ref().map(|h| h.id);
        for hit in &page.hits {
            if !self.split_ids.contains(hit.split_id.as_str())
                || (self.scope.is_some()
                    && self
                        .source
                        .split_bounds(&hit.split_id)
                        .is_some_and(|r| !r.contains(hit.id)))
                || last.is_some_and(|id| hit.id <= id)
            {
                return Err(SearchError::Page);
            }
            // Boundary-split candidates outside the requested scope must still agree
            // with the remote query's exclusion of all independently known overflow.
            if self.scope.is_some_and(|r| !r.contains(hit.id))
                && self.remote_excludes.binary_search(&hit.id).is_ok()
            {
                return Err(SearchError::Original);
            }
            if self.source.original(hit.id).map(|(_, c)| c) != Some(Coverage::Indexed) {
                return Err(SearchError::Original);
            }
            last = Some(hit.id);
        }
        let mut batch = VerifiedBatch::default();
        for hit in &page.hits {
            self.drain_local(Some(hit.id), &mut batch, visit)?;
            if self.scope.is_none_or(|scope| scope.contains(hit.id)) {
                self.verify(hit.id, Coverage::Indexed, &mut batch, visit)?;
            }
        }
        batch.flush(visit)?;
        self.total = Some(page.total);
        self.receipt.candidates = received;
        self.receipt.pages += 1;
        self.after = page.hits.pop();
        Ok(())
    }

    /// Exhaust remaining local candidates, including the zero-eligible-split case.
    pub fn finish(
        mut self,
        visit: &mut impl FnMut(&[i64]) -> ControlFlow<()>,
    ) -> Result<CompleteSearch, SearchError> {
        if self.failed || self.total != Some(self.receipt.candidates) {
            return Err(SearchError::Unfinished);
        }
        let mut batch = VerifiedBatch::default();
        self.drain_local(None, &mut batch, visit)?;
        batch.flush(visit)?;
        Ok(self.receipt)
    }

    fn drain_local(
        &mut self,
        before: Option<i64>,
        batch: &mut VerifiedBatch,
        visit: &mut impl FnMut(&[i64]) -> ControlFlow<()>,
    ) -> Result<(), SearchError> {
        loop {
            let gap = self.gaps.get(self.gap).copied();
            let overflow = self.plan.local_overflow.get(self.overflow).copied();
            let Some(id) = gap.into_iter().chain(overflow).min() else {
                return Ok(());
            };
            if before.is_some_and(|r| id >= r) {
                // In local-overflow mode the remote predicate must exclude every overflow row.
                return if before == Some(id) {
                    Err(SearchError::Original)
                } else {
                    Ok(())
                };
            }
            let coverage = if gap == Some(id) {
                self.gap += 1;
                Coverage::Uncovered
            } else {
                self.overflow += 1;
                Coverage::Indexed
            };
            self.verify(id, coverage, batch, visit)?;
        }
    }

    fn verify(
        &mut self,
        id: i64,
        expected: Coverage,
        batch: &mut VerifiedBatch,
        visit: &mut impl FnMut(&[i64]) -> ControlFlow<()>,
    ) -> Result<(), SearchError> {
        let (original, coverage) = self.source.original(id).ok_or(SearchError::Original)?;
        if expected != coverage {
            return Err(SearchError::Original);
        }
        let matched = self.matcher.is_match_with(&mut self.cache, original);
        batch.record(id, matched, &mut self.receipt, visit)?;
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct VerifiedBatch {
    hits: Vec<i64>,
    processed: usize,
}
impl VerifiedBatch {
    pub(super) fn record(
        &mut self,
        id: i64,
        matched: bool,
        receipt: &mut CompleteSearch,
        visit: &mut impl FnMut(&[i64]) -> ControlFlow<()>,
    ) -> Result<(), SearchError> {
        receipt.rechecked += 1;
        if matched {
            self.hits.push(id);
            receipt.matches += 1;
        }
        self.processed += 1;
        if (matched && receipt.matches == 8) || self.processed == 128 {
            self.flush(visit)?;
        }
        Ok(())
    }

    pub(super) fn flush(
        &mut self,
        visit: &mut impl FnMut(&[i64]) -> ControlFlow<()>,
    ) -> Result<(), SearchError> {
        if visit(&self.hits).is_break() {
            return Err(SearchError::Cancelled);
        }
        self.hits.clear();
        self.processed = 0;
        Ok(())
    }
}
