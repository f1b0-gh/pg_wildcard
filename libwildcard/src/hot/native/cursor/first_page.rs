// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
use super::LeafSearch;
use std::future::Future;

impl LeafSearch<'_> {
    /// Scan the earliest authorized originals for the first eight exact matches while
    /// the initial RPC is pending. A caller that publishes these provisional IDs must
    /// reconcile them in order against the ordinary exhaustive cursor before completion.
    /// Drop this future when the RPC wins. It yields between bounded groups on the
    /// calling task. Exceeding any scan budget abandons the probe without emitting IDs.
    pub async fn probe_first_eight<F: Future<Output = ()>>(
        &self,
        mut yield_between: impl FnMut() -> F,
    ) -> Option<[i64; 8]> {
        if self.receipt.pages > 0 || self.request().is_none() {
            return None;
        }
        let rows = self.source.row_positions(self.scope);
        if rows.len() < 8 {
            return None;
        }
        let mut hits = [0; 8];
        let mut found = 0;
        let mut scanned_bytes = 0;
        let mut quantum_bytes = 0;
        let mut cache = self.matcher.create_cache();
        let end = rows.start.saturating_add(4096).min(rows.end);
        for (i, (id, value)) in self.source.ordered_chunk(rows.start, end).enumerate() {
            if value.len() > 64 * 1024 || value.len() > 4 * 1024 * 1024 - scanned_bytes {
                return None;
            }
            scanned_bytes += value.len();
            quantum_bytes += value.len();
            if self.matcher.is_match_with(&mut cache, value) {
                hits[found] = id;
                found += 1;
                if found == hits.len() {
                    return Some(hits);
                }
            }
            if (i + 1).is_multiple_of(32) || quantum_bytes >= 64 * 1024 {
                yield_between().await;
                quantum_bytes = 0;
            }
        }
        None
    }
}
