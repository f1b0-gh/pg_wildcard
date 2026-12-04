// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
use crate::quickwit::{Generation, OccurrenceRange, Split, SplitCatalog};
use std::collections::BTreeMap;
use thiserror::Error;

/// Whether the authenticated generation covers this original occurrence.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Coverage {
    Indexed,
    Uncovered,
}

/// Limits on the number of row descriptors and total original payload bytes.
#[derive(Clone, Copy, Debug)]
pub struct ProjectionLimits {
    pub max_rows: usize,
    pub max_value_bytes: usize,
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum ProjectionError {
    #[error("published occurrence IDs differ from the pinned covered originals")]
    Coverage,
    #[error("original occurrence IDs must be unique and strictly increasing")]
    Order,
    #[error("resident original projection exceeds its admission budget")]
    Budget,
}

#[derive(Debug)]
struct Row {
    id: i64,
    end: usize,
    coverage: Coverage,
}

/// Raw original values, verified by the publisher and admitted once per snapshot.
/// Source identities, visibility, field selection and coverage must already have been
/// authenticated. Each authorization scope needs its own generation and inventory.
#[derive(Debug)]
pub struct ResidentOriginals {
    pub(super) generation: Generation,
    rows: Vec<Row>,
    bytes: Vec<u8>,
    uncovered: Vec<i64>,
    inventory: Option<Vec<Split>>,
    bounds: BTreeMap<String, OccurrenceRange>,
}

impl ResidentOriginals {
    /// Build in a private buffer. On any failure the entire admission is discarded.
    /// The caller sets both budgets for this projection before presenting source rows.
    pub fn from_verified_rows<B: AsRef<[u8]>>(
        generation: Generation,
        originals: impl IntoIterator<Item = (i64, B, Coverage)>,
        limits: ProjectionLimits,
    ) -> Result<Self, ProjectionError> {
        let mut projection = Self {
            generation,
            rows: Vec::new(),
            bytes: Vec::new(),
            uncovered: Vec::new(),
            inventory: None,
            bounds: BTreeMap::new(),
        };
        for (id, value, coverage) in originals {
            if projection.rows.last().is_some_and(|row| row.id >= id) {
                return Err(ProjectionError::Order);
            }
            let value = value.as_ref();
            if projection.rows.len() >= limits.max_rows
                || value.len() > limits.max_value_bytes - projection.bytes.len()
            {
                return Err(ProjectionError::Budget);
            }
            projection
                .rows
                .try_reserve(1)
                .map_err(|_| ProjectionError::Budget)?;
            projection
                .bytes
                .try_reserve(value.len())
                .map_err(|_| ProjectionError::Budget)?;
            if coverage == Coverage::Uncovered {
                projection
                    .uncovered
                    .try_reserve(1)
                    .map_err(|_| ProjectionError::Budget)?;
                projection.uncovered.push(id);
            }
            projection.bytes.extend_from_slice(value);
            projection.rows.push(Row {
                id,
                end: projection.bytes.len(),
                coverage,
            });
        }
        Ok(projection)
    }

    /// Compare the actual, unfiltered published ID stream (in signed ID order across all
    /// splits) to the independently enumerated covered originals. Only a complete audit
    /// enables indexed searches. Starting a new audit clears the prior certificate.
    pub fn audit_coverage<'a>(
        &'a mut self,
        catalog: &'a SplitCatalog,
    ) -> Result<CoverageAudit<'a>, ProjectionError> {
        self.inventory = None;
        self.bounds.clear();
        if self.generation() != catalog.generation()
            || self.indexed_rows() as u64 != catalog.documents()
        {
            return Err(ProjectionError::Coverage);
        }
        Ok(CoverageAudit {
            source: self,
            catalog,
            position: 0,
            witnesses: catalog
                .splits()
                .iter()
                .map(|s| {
                    (
                        s.id.as_str(),
                        Witness {
                            documents: s.documents,
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            failed: false,
        })
    }

    pub(super) fn bound_to(&self, catalog: &SplitCatalog) -> bool {
        self.generation() == catalog.generation()
            && self.inventory.as_deref() == Some(catalog.splits())
    }

    pub(super) fn split_bounds(&self, id: &str) -> Option<OccurrenceRange> {
        self.bounds.get(id).copied()
    }
    pub(super) fn row_positions(&self, scope: Option<OccurrenceRange>) -> std::ops::Range<usize> {
        scope.map_or(0..self.len(), |r| {
            self.rows.partition_point(|x| x.id < r.first())
                ..self.rows.partition_point(|x| x.id <= r.last())
        })
    }

    pub fn generation(&self) -> &Generation {
        &self.generation
    }
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
    pub fn indexed_rows(&self) -> usize {
        self.len() - self.uncovered.len()
    }
    pub fn uncovered_ids(&self) -> &[i64] {
        &self.uncovered
    }

    pub fn get(&self, id: i64) -> Option<&[u8]> {
        self.original(id).map(|(value, _)| value)
    }

    pub(super) fn ordered_chunk(
        &self,
        first: usize,
        end: usize,
    ) -> impl Iterator<Item = (i64, &[u8])> {
        let mut start = first.checked_sub(1).map_or(0, |i| self.rows[i].end);
        self.rows[first..end].iter().map(move |row| {
            let value = &self.bytes[start..row.end];
            start = row.end;
            (row.id, value)
        })
    }

    pub(super) fn original(&self, id: i64) -> Option<(&[u8], Coverage)> {
        let slot = self.rows.binary_search_by_key(&id, |r| r.id).ok()?;
        let row = self.rows.get(slot)?;
        let start = slot
            .checked_sub(1)
            .and_then(|i| self.rows.get(i))
            .map_or(0, |r| r.end);
        Some((self.bytes.get(start..row.end)?, row.coverage))
    }
}

#[derive(Default)]
struct Witness {
    documents: u64,
    seen: u64,
    first: Option<i64>,
    last: i64,
}

/// Streaming merge at publication. Dropping this value leaves the index unbound.
pub struct CoverageAudit<'a> {
    source: &'a mut ResidentOriginals,
    catalog: &'a SplitCatalog,
    position: usize,
    witnesses: BTreeMap<&'a str, Witness>,
    failed: bool,
}
impl CoverageAudit<'_> {
    fn next_id(&mut self) -> Option<i64> {
        while let Some(row) = self.source.rows.get(self.position) {
            self.position += 1;
            if row.coverage == Coverage::Indexed {
                return Some(row.id);
            }
        }
        None
    }
    pub fn published(&mut self, id: i64) -> Result<(), ProjectionError> {
        if self.failed || self.next_id() != Some(id) {
            self.failed = true;
            return Err(ProjectionError::Coverage);
        }
        Ok(())
    }
    /// Record the independently observed native split address alongside the actual ID.
    /// Only splits witnessed in their entirety will supply bounds to a scoped search.
    pub fn published_in(&mut self, split_id: &str, id: i64) -> Result<(), ProjectionError> {
        self.published(id)?;
        let Some(w) = self
            .witnesses
            .get_mut(split_id)
            .filter(|w| w.seen < w.documents)
        else {
            self.failed = true;
            return Err(ProjectionError::Coverage);
        };
        w.first.get_or_insert(id);
        w.last = id;
        w.seen += 1;
        Ok(())
    }
    pub fn finish(mut self) -> Result<(), ProjectionError> {
        if self.failed || self.next_id().is_some() {
            return Err(ProjectionError::Coverage);
        }
        self.source.bounds = self
            .witnesses
            .into_iter()
            .filter_map(|(id, w)| {
                if w.seen != w.documents {
                    return None;
                }
                Some((id.to_owned(), OccurrenceRange::new(w.first?, w.last)?))
            })
            .collect();
        self.source.inventory = Some(self.catalog.splits().to_vec());
        Ok(())
    }
}
