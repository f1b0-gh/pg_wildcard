// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
use super::{Error, NativeClient, ensure_time};
use libwildcard::hot::native::{LeafRequest, ResidentOriginals, SearchError};
use libwildcard::quickwit::SplitCatalog;
use serde_json::json;
use tokio::time::Instant;

impl NativeClient {
    /// At publication, compare every stored signed ID from all splits in global order
    /// with the independently enumerated originals. Reuse this seal across queries
    /// against the exact same immutable inventory.
    pub async fn audit_originals(
        &mut self,
        source: &mut ResidentOriginals,
        catalog: &SplitCatalog,
        deadline: Instant,
    ) -> Result<(), Error> {
        if catalog.generation() != &self.binding.generation {
            return Err(Error::Binding);
        }
        let mut audit = source.audit_coverage(catalog).map_err(|_| Error::Binding)?;
        let splits: Vec<_> = catalog.splits().iter().collect();
        let query = json!({"type":"match_all"});
        let mut after = None;
        let mut received = 0u64;
        while received < catalog.documents() {
            let page = self
                .fetch_page(
                    LeafRequest {
                        generation: catalog.generation(),
                        splits: &splits,
                        query: &query,
                        after: after.as_ref(),
                        limit: (catalog.documents() - received).min(4096) as usize,
                    },
                    deadline,
                )
                .await?;
            if page.total != catalog.documents() || page.hits.is_empty() {
                return Err(SearchError::Page.into());
            }
            received = received
                .checked_add(page.hits.len() as u64)
                .ok_or(SearchError::Page)?;
            if received > page.total {
                return Err(SearchError::Page.into());
            }
            for hit in &page.hits {
                audit
                    .published_in(&hit.split_id, hit.id)
                    .map_err(|_| Error::Binding)?;
            }
            after = page.hits.into_iter().last();
        }
        ensure_time(deadline)?;
        audit.finish().map_err(|_| Error::Binding)
    }
}
