// SPDX-License-Identifier: Apache-2.0
//! Certify split ownership by joining two independently ordered remote streams
//! to PostgreSQL originals under the publisher's seal lock.
use super::{
    Config,
    native::Leaf,
    projection,
    transport::{Remote, Result},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use libwildcard::quickwit::{PublishedRow, SplitAudit, SplitCatalog, SplitSummary};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const MAX_CERTIFICATES: usize = 128;
const MAX_ENTRIES: usize = 131_072;
const MAX_BYTES: usize = 2 << 20;

pub(super) struct Publisher {
    leaf: Leaf,
    manifest: Value,
    parts: BTreeMap<String, SplitAudit>,
    ranges: super::ranges::Witnesses,
    entries: usize,
    documents: u64,
    pages: u64,
}
impl Publisher {
    pub fn new(
        cfg: &Config,
        remote: &Remote,
        binding: &Value,
        index: &Value,
        inventory: &Value,
    ) -> Result<Self> {
        let manifest = super::native::seal(cfg, remote, binding, index, inventory)?;
        let leaf = Leaf::open(
            cfg,
            remote,
            &json!({"format":"audited-keys-1","binding":binding,"native":&manifest}),
        )?;
        let parts = leaf
            .splits
            .iter()
            .take(MAX_CERTIFICATES)
            .filter_map(|s| {
                SplitAudit::new(&leaf.generation, s)
                    .ok()
                    .map(|b| (s.id.clone(), b))
            })
            .collect();
        Ok(Self {
            leaf,
            manifest,
            parts,
            ranges: Default::default(),
            entries: 0,
            documents: 0,
            pages: 0,
        })
    }

    pub fn push(
        &mut self,
        cfg: &Config,
        remote: &Remote,
        page: &[(i64, Value)],
        expected: u64,
    ) -> Result<()> {
        if page.is_empty() {
            return Ok(());
        }
        let (ownership, _) = self
            .leaf
            .fetch(remote, &json!({"type":"match_all"}), page.len())?;
        if ownership.total != expected || ownership.hits.len() != page.len() {
            return Err("incomplete native ownership audit");
        }
        self.pages += 1;
        self.documents += page.len() as u64;
        let ids: Vec<_> = page.iter().map(|v| v.0).collect();
        // Oversized originals cannot fit a certified ordinary term index. Treat
        // their splits as unknown if their source was too large to compare here.
        let originals: BTreeMap<_, _> = projection::read(
            c"SELECT occurrence_id,message FROM wildcard_qw.original
                WHERE generation=$1 AND occurrence_id=ANY($2::bigint[])
                  AND octet_length(message)<=65536",
            &[cfg.generation.as_str().into(), ids.into()],
            page.len() as i64,
        )
        .into_iter()
        .collect();
        for ((id, source), hit) in page.iter().zip(ownership.hits) {
            if hit.id != *id {
                return Err("native and stored occurrence streams disagree");
            }
            self.ranges.record(&hit.split_id, *id);
            let Some(part) = self.parts.get_mut(&hit.split_id) else {
                continue;
            };
            let old = part.terms() + part.overflow_count();
            let valid = originals
                .get(id)
                .and_then(|m| published(*id, m, source).map(|p| (m, p)))
                .is_some_and(|(m, p)| part.push(*id, m.as_bytes(), &p).is_ok());
            self.entries -= old;
            let new = part.terms() + part.overflow_count();
            if valid && self.entries + new <= MAX_ENTRIES {
                self.entries += new;
            } else {
                self.parts.remove(&hit.split_id);
            }
        }
        Ok(())
    }

    pub fn finish(mut self, remote: &Remote, binding: &Value) -> Result<Value> {
        self.leaf.confirm(remote, binding)?;
        if binding["documents"].as_u64() != Some(self.documents) {
            return Err("incomplete split audit");
        }
        let mut size = 0;
        let mut summaries = Vec::new();
        for part in self.parts.into_values() {
            let Ok(summary) = part.finish() else { continue };
            let payload = summary.encode();
            size += payload.len();
            if size > MAX_BYTES {
                break;
            }
            let digest: [u8; 32] = Sha256::digest(&payload).into();
            summaries.push(json!({"sha256":digest,"payload":STANDARD.encode(payload)}));
        }
        self.manifest["id_ranges"] = self.ranges.seal(&self.leaf.generation, &self.leaf.splits);
        self.manifest["summaries"] = json!(summaries);
        self.manifest["ownership_pages"] = json!(self.pages);
        Ok(self.manifest)
    }
}
fn published(id: i64, original: &str, source: &Value) -> Option<PublishedRow> {
    if source["message"].as_str() != Some(original) {
        return None;
    }
    let mut keys = BTreeSet::new();
    if let Some(array) = source["keys"].as_array() {
        if array.len() > 512 {
            return None;
        }
        for entry in array {
            let key = entry.as_str()?;
            if key.len() > 32 {
                return None;
            }
            keys.insert(key.to_owned());
        }
    } else if !source["keys"].is_null() {
        return None;
    }
    Some(PublishedRow {
        id,
        overflow: source["overflow"].as_bool()?,
        keys,
    })
}

pub(super) fn admit(leaf: &Leaf, pinned: &Value) -> Result<SplitCatalog> {
    let mut bytes = 0;
    let summaries = pinned["summaries"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_CERTIFICATES)
        .filter_map(|s| {
            let payload = s["payload"].as_str()?;
            bytes += payload.len();
            if bytes > MAX_BYTES * 2 {
                return None;
            }
            let expected: [u8; 32] = serde_json::from_value(s["sha256"].clone()).ok()?;
            let data = STANDARD.decode(payload).ok()?;
            SplitSummary::from_authenticated(&data, |p| {
                <[u8; 32]>::from(Sha256::digest(p)) == expected
            })
            .ok()
        });
    SplitCatalog::admit(leaf.generation.clone(), leaf.splits.clone(), summaries)
        .map_err(|_| "invalid admitted split inventory")
}
