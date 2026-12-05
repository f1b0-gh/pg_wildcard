// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
//! Plan a raw wildcard for a configured hot backend and verify its original values.

use crate::core::{Matcher, View, verify::MatchError};
use thiserror::Error;

/// Select an index layout available in this build. Quickwit gram frequencies
/// belong to the same audited publication as the index keys.
pub enum Backend<'a> {
    #[cfg(feature = "antalya")]
    Antalya(&'a crate::antalya::ViewColumns),
    #[cfg(feature = "quickwit")]
    QuickwitRaw,
    #[cfg(feature = "quickwit")]
    QuickwitGrams(&'a std::collections::BTreeMap<String, u64>),
    /// Use a version-pinned Quickwit 0.9.1 LeafSearch client with a sealed split inventory.
    #[cfg(feature = "quickwit")]
    QuickwitLeafGrams(&'a std::collections::BTreeMap<String, u64>),
}

/// A predicate for the backend's API, or a request for a full exact scan.
#[derive(Debug)]
pub enum Candidate {
    #[cfg(feature = "antalya")]
    AntalyaSql(String),
    #[cfg(feature = "quickwit")]
    QuickwitQuery(crate::quickwit::Query),
    #[cfg(feature = "quickwit")]
    QuickwitLeafQuery(crate::quickwit::Query),
    FullScan,
}

#[derive(Debug, Error)]
pub enum PlanError {
    #[error(transparent)]
    Matcher(#[from] MatchError),
    #[cfg(feature = "antalya")]
    #[error(transparent)]
    Antalya(#[from] crate::antalya::ChError),
    #[cfg(feature = "quickwit")]
    #[error(transparent)]
    Pattern(#[from] crate::core::pattern::PatternTooLong),
}

/// Exact verifier and a candidate predicate for the same pattern and raw view.
/// The caller owns transport, snapshot coverage, fallback, cancellation and paging.
#[derive(Debug)]
pub struct SearchPlan {
    pub candidate: Candidate,
    pub matcher: Matcher,
}

/// Plan a whole-value wildcard. A successful search exhausts the candidate
/// stream and checks uncovered or unindexable originals before reporting completion.
pub fn plan_raw_wildcard(backend: Backend<'_>, pattern: &str) -> Result<SearchPlan, PlanError> {
    let matcher = Matcher::wildcard(pattern, View::Raw)?;
    let candidate = match backend {
        #[cfg(feature = "antalya")]
        Backend::Antalya(columns) => Candidate::AntalyaSql(crate::antalya::column_predicate(
            columns,
            crate::core::Kind::Wildcard,
            pattern,
            View::Raw,
        )?),
        #[cfg(feature = "quickwit")]
        Backend::QuickwitRaw => crate::quickwit::raw_candidate(pattern)
            .map_or(Candidate::FullScan, Candidate::QuickwitQuery),
        #[cfg(feature = "quickwit")]
        Backend::QuickwitGrams(frequencies) => Candidate::QuickwitQuery(
            crate::quickwit::gram_candidate(pattern.as_bytes(), frequencies)?,
        ),
        #[cfg(feature = "quickwit")]
        Backend::QuickwitLeafGrams(frequencies) => Candidate::QuickwitLeafQuery(
            crate::quickwit::gram_leaf_candidate(pattern.as_bytes(), frequencies)?,
        ),
    };
    Ok(SearchPlan { candidate, matcher })
}

/// Snapshot-bound native Quickwit execution over verified originals.
#[cfg(feature = "quickwit")]
pub mod native;
