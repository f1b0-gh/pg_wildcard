// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
//! Bounded, client-independent hot searches over immutable original values.

mod projection;
pub use projection::{
    Coverage, CoverageAudit, ProjectionError, ProjectionLimits, ResidentOriginals,
};
mod cursor;
pub use cursor::{
    CompleteSearch, LeafHit, LeafPage, LeafRequest, LeafSearch, PageSizes, SearchError,
};
mod routing;
pub use routing::{
    CandidateCutoff, InvalidCutoff, RoutedSearch, SearchPolicy, SearchRoute, SourceScan,
};
