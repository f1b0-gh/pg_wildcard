// SPDX-License-Identifier: Apache-2.0
//! Bind actual occurrence-ID extrema to the same immutable ownership stream as the seal.
use libwildcard::quickwit::{Generation, OccurrenceRange, Split};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(super) struct Witnesses(BTreeMap<String, (i64, i64, u64)>);

impl Witnesses {
    /// LeafSearch and the independent stored-hit cursor have already established
    /// the same strictly increasing ID. No partition-name or ordinal assumption.
    pub fn record(&mut self, split: &str, id: i64) {
        if let Some((first, last, seen)) = self.0.get_mut(split) {
            *first = (*first).min(id);
            *last = (*last).max(id);
            *seen += 1;
        } else {
            self.0.insert(split.to_owned(), (id, id, 1));
        }
    }

    pub fn seal(&self, generation: &Generation, splits: &[Split]) -> Value {
        Value::Array(
            splits
                .iter()
                .filter_map(|s| {
                    let &(first, last, seen) = self.0.get(&s.id)?;
                    if seen != s.documents {
                        return None;
                    }
                    let digest = checksum(generation, s, first, last);
                    Some(json!({"split":s.id,"first":first,"last":last,"sha256":digest}))
                })
                .collect(),
        )
    }
}

fn checksum(g: &Generation, s: &Split, first: i64, last: i64) -> [u8; 32] {
    // Length-framed by JSON array serialization. All numbers are signed or
    // unsigned integers, and all identities are taken from the sealed binding.
    let payload = json!([
        "pg_wildcard/id-range/v1",
        g.snapshot,
        g.source_field,
        g.source_digest,
        g.index_uid,
        g.mapping_uid,
        s.id,
        s.footer_start,
        s.footer_end,
        s.documents,
        s.delete_opstamp,
        first,
        last
    ]);
    Sha256::digest(payload.to_string().as_bytes()).into()
}

pub(super) fn admit(
    generation: &Generation,
    splits: &[Split],
    evidence: &Value,
) -> BTreeMap<String, OccurrenceRange> {
    let mut result = BTreeMap::new();
    let Some(rows) = evidence
        .as_array()
        .filter(|rows| rows.len() <= splits.len())
    else {
        return result;
    };
    let mut seen = BTreeSet::new();
    for row in rows {
        let Some(id) = row["split"].as_str() else {
            continue;
        };
        if !seen.insert(id) {
            result.remove(id);
            continue;
        }
        let Ok(pos) = splits.binary_search_by(|s| s.id.as_str().cmp(id)) else {
            continue;
        };
        let (Some(first), Some(last)) = (row["first"].as_i64(), row["last"].as_i64()) else {
            continue;
        };
        let Ok(expected) = serde_json::from_value::<[u8; 32]>(row["sha256"].clone()) else {
            continue;
        };
        if let Some(range) = OccurrenceRange::new(first, last)
            && checksum(generation, &splits[pos], first, last) == expected
        {
            result.insert(id.to_owned(), range);
        }
    }
    result
}
