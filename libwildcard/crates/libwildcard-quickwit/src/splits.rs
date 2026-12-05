// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
use crate::OverflowPredicate;
use crate::summary::{MAX_ENTRIES, MAX_GLOBAL_OVERFLOW, MAX_SPLITS};
use crate::{
    CatalogError, Generation, PredicateTerms, Query, Split, SplitSummary, predicate, remote_keys,
    required_keys,
};
use libwildcard_core::core::pattern::PatternTooLong;
use std::collections::BTreeMap;

/// An explicit inclusive predicate over signed occurrence IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OccurrenceRange {
    first: i64,
    last: i64,
}

impl OccurrenceRange {
    pub fn new(first: i64, last: i64) -> Option<Self> {
        (first <= last).then_some(Self { first, last })
    }
    pub fn first(self) -> i64 {
        self.first
    }
    pub fn last(self) -> i64 {
        self.last
    }
    pub fn contains(self, id: i64) -> bool {
        self.first <= id && id <= self.last
    }
    pub fn intersects(self, other: Self) -> bool {
        self.first <= other.last && other.first <= self.last
    }
    /// Positions in a sorted signed-ID projection.
    pub fn positions(self, ids: &[i64]) -> std::ops::Range<usize> {
        ids.partition_point(|id| *id < self.first)..ids.partition_point(|id| *id <= self.last)
    }
}

/// Necessary-key policy for the split inventory, independent of the remote predicate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SplitSkipping {
    None,
    One,
    #[default]
    Intersection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitOptions {
    pub skipping: SplitSkipping,
    pub predicate: PredicateTerms,
    /// Recheck overflow IDs locally only if every live split has an accepted summary.
    pub local_overflow: bool,
}
impl Default for SplitOptions {
    fn default() -> Self {
        Self {
            skipping: SplitSkipping::Intersection,
            predicate: PredicateTerms::One,
            local_overflow: true,
        }
    }
}

/// One request bound to the catalog's pinned generation. The two query values
/// have the same semantics in the public REST and native 0.9.1 leaf protocols.
#[derive(Debug)]
pub struct SplitPlan<'a> {
    /// Empty means no remote call. Each selected split must succeed and every page must be read.
    pub splits: Vec<&'a Split>,
    /// Verify each of these against the pinned originals, including when `splits` is empty.
    pub local_overflow: &'a [i64],
    pub leaf_query: Query,
    pub rest_query: Query,
    /// Exact pre-recheck cardinality when implied by inventory and predicate.
    /// Require every backend page to report this total when present.
    pub expected_remote_hits: Option<u64>,
}

/// Admitted, reusable postings from each necessary term to its candidate splits.
/// The immutable live inventory is authoritative. A missing or mismatched
/// summary always leaves that split eligible, including for a catalog-wide miss.
#[derive(Debug)]
pub struct SplitCatalog {
    generation: Generation,
    splits: Vec<Split>,
    documents: u64,
    postings: BTreeMap<String, Vec<usize>>,
    certified: Vec<bool>,
    overflow_counts: Vec<usize>,
    overflow_has_keys: bool,
    overflow: Vec<i64>,
    certified_count: usize,
}

impl SplitCatalog {
    /// Admit summaries for an independently pinned immutable inventory. A stale
    /// signature payload, missing summary, or duplicate summary cannot exclude a
    /// split. Omit failed authentications. Re-admit when the generation or split
    /// list changes, including during compaction. Passing an empty summary
    /// iterator builds an all-splits fallback. A malformed inventory is an error.
    pub fn admit(
        generation: Generation,
        live: Vec<Split>,
        summaries: impl IntoIterator<Item = SplitSummary>,
    ) -> Result<Self, CatalogError> {
        if !generation.valid() {
            return Err(CatalogError::InvalidIdentity);
        }
        if live.len() > MAX_SPLITS {
            return Err(CatalogError::Limit);
        }
        let mut positions = BTreeMap::new();
        let mut documents = 0u64;
        for (i, s) in live.iter().enumerate() {
            if !s.valid() || positions.insert(s.id.as_str(), i).is_some() {
                return Err(CatalogError::InvalidIdentity);
            }
            documents = documents
                .checked_add(s.documents)
                .ok_or(CatalogError::Limit)?;
        }
        let mut slots: Vec<Option<SplitSummary>> =
            std::iter::repeat_with(|| None).take(live.len()).collect();
        let mut seen = vec![false; live.len()];
        let (mut entries, mut ids) = (0, 0);
        for (num, s) in summaries.into_iter().enumerate() {
            if num >= MAX_SPLITS {
                return Err(CatalogError::Limit);
            }
            let Some(&i) = positions.get(s.split.id.as_str()) else {
                continue;
            };
            if s.generation != generation || s.split != live[i] {
                continue;
            }
            if seen[i] {
                slots[i] = None;
                continue;
            }
            seen[i] = true;
            if s.keys.len() > MAX_ENTRIES - entries || s.overflow.len() > MAX_GLOBAL_OVERFLOW - ids
            {
                continue;
            }
            entries += s.keys.len();
            ids += s.overflow.len();
            slots[i] = Some(s);
        }
        let mut catalog = Self {
            generation,
            documents,
            certified: vec![false; live.len()],
            overflow_counts: vec![0; live.len()],
            overflow_has_keys: false,
            splits: live,
            postings: BTreeMap::new(),
            overflow: Vec::new(),
            certified_count: 0,
        };
        for (i, slot) in slots.into_iter().enumerate() {
            if let Some(s) = slot {
                catalog.certified[i] = true;
                catalog.certified_count += 1;
                catalog.overflow_counts[i] = s.overflow.len();
                catalog.overflow_has_keys |= s.overflow_has_keys;
                catalog.overflow.extend(s.overflow);
                for key in s.keys {
                    catalog.postings.entry(key).or_default().push(i);
                }
            }
        }
        catalog.overflow.sort_unstable();
        if catalog.overflow.windows(2).any(|p| p[0] == p[1]) {
            return Err(CatalogError::Audit);
        }
        Ok(catalog)
    }
    /// Generation to revalidate before successful completion.
    pub fn generation(&self) -> &Generation {
        &self.generation
    }
    /// Authoritative live inventory in its original order.
    pub fn splits(&self) -> &[Split] {
        &self.splits
    }
    /// Combined live document count before applying this query.
    pub fn documents(&self) -> u64 {
        self.documents
    }
    /// Number of live splits accepted under this exact generation.
    pub fn certified_splits(&self) -> usize {
        self.certified_count
    }

    /// Every signed overflow locator, available only under complete immutable split coverage.
    pub fn certified_overflow_ids(&self) -> Option<&[i64]> {
        (self.certified_count == self.splits.len()).then_some(self.overflow.as_slice())
    }

    /// Exact count of covered overflow rows only when all live splits are certified.
    pub fn certified_overflow_count(&self) -> Option<usize> {
        self.certified_overflow_ids().map(<[i64]>::len)
    }

    /// Plan split visits independently of the remote candidate predicate. This
    /// API selects only within its sealed generation. Add the source coverage-gap
    /// scan and verify both streams against the original values before completion.
    pub fn select(
        &self,
        pattern: &[u8],
        frequencies: &BTreeMap<String, u64>,
        options: SplitOptions,
    ) -> Result<SplitPlan<'_>, PatternTooLong> {
        self.select_with(pattern, frequencies, options, |_| true)
    }

    /// Retain unknown or overlapping split bounds. Only supply independently witnessed
    /// bounds from the complete immutable split and generation. Apply the ID predicate
    /// locally to all original values because boundary splits can include extra IDs.
    pub fn select_scoped(
        &self,
        pattern: &[u8],
        frequencies: &BTreeMap<String, u64>,
        options: SplitOptions,
        scope: OccurrenceRange,
        mut witnessed_bounds: impl FnMut(&Split) -> Option<OccurrenceRange>,
    ) -> Result<SplitPlan<'_>, PatternTooLong> {
        let mut plan = self.select_with(pattern, frequencies, options, |s| {
            witnessed_bounds(s).is_none_or(|bounds| scope.intersects(bounds))
        })?;
        plan.local_overflow = &plan.local_overflow[scope.positions(plan.local_overflow)];
        Ok(plan)
    }

    fn select_with(
        &self,
        pattern: &[u8],
        frequencies: &BTreeMap<String, u64>,
        options: SplitOptions,
        mut eligible: impl FnMut(&Split) -> bool,
    ) -> Result<SplitPlan<'_>, PatternTooLong> {
        let keys = required_keys(pattern)?;
        let complete = self.certified_count == self.splits.len();
        // An uncertified split can have missing or corrupt postings. Fetch all
        // documents on the retained splits and recheck originals in that case.
        let remote = if complete {
            remote_keys(&keys, frequencies, options.predicate)
        } else {
            Vec::new()
        };
        let local = options.local_overflow && complete;
        let required = match options.skipping {
            SplitSkipping::None => Vec::new(),
            SplitSkipping::One => remote_keys(&keys, frequencies, PredicateTerms::One),
            SplitSkipping::Intersection => keys.iter().map(String::as_str).collect(),
        };
        let mut matched = if required.is_empty() {
            Vec::new()
        } else {
            vec![0usize; self.splits.len()]
        };
        for key in &required {
            let Some(postings) = self.postings.get(*key) else {
                break;
            };
            for &i in postings {
                matched[i] += 1;
            }
        }
        let mut overflow_in_selected = 0u64;
        let splits: Vec<_> = self
            .splits
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                let keep = required.is_empty()
                    || !self.certified[i]
                    || (!local && self.overflow_counts[i] != 0)
                    || matched[i] == required.len();
                if keep && eligible(s) {
                    overflow_in_selected += self.overflow_counts[i] as u64;
                    Some(s)
                } else {
                    None
                }
            })
            .collect();
        let overflow_mode = if !local {
            OverflowPredicate::Include
        } else if self.overflow.is_empty() || (!remote.is_empty() && !self.overflow_has_keys) {
            OverflowPredicate::Disjoint
        } else {
            OverflowPredicate::Exclude
        };
        let expected_remote_hits = if splits.is_empty() || self.documents == 0 {
            Some(0)
        } else if remote.is_empty() {
            // The unfiltered remote predicate counts all selected documents, except
            // overflow rows that are independently certified for local checking.
            let documents = splits.iter().map(|s| s.documents).sum::<u64>();
            if overflow_mode == OverflowPredicate::Exclude {
                documents.checked_sub(overflow_in_selected)
            } else {
                Some(documents)
            }
        } else {
            None
        };
        Ok(SplitPlan {
            expected_remote_hits,
            splits,
            local_overflow: if local { &self.overflow } else { &[] },
            leaf_query: predicate(&remote, true, overflow_mode),
            rest_query: predicate(&remote, false, overflow_mode),
        })
    }
}
