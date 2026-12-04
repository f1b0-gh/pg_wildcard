// SPDX-License-Identifier: Apache-2.0
//! Bind the optional necessary-term index to the same originals used for exact checks.

use libwildcard::quickwit::{MAX_INDEXED_BYTES, covered_gram_candidate, index_keys, required_keys};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const MAX_FREQUENCIES: usize = 8192;

pub(super) struct Audit {
    frequencies: Option<BTreeMap<String, u64>>,
}

impl Audit {
    pub fn new(stored_keys: bool) -> Self {
        Self {
            frequencies: stored_keys.then(BTreeMap::new),
        }
    }

    pub fn original<'s>(&mut self, source: &'s Value) -> Option<&'s str> {
        let message = source["message"].as_str()?;
        if message.is_empty() || message.len() > MAX_INDEXED_BYTES {
            return None;
        }
        if let Some(stats) = &mut self.frequencies {
            if source["overflow"] != false {
                return None;
            }
            let stored = source["keys"].as_array();
            let expected = index_keys(message.as_bytes())?;
            // Quickwit may omit an empty array in a stored hit. A short original
            // has no required keys and is safe on the local no-term route.
            if expected.is_empty() && stored.is_none() {
                return Some(message);
            }
            let stored = stored?;
            if stored.len() != expected.len() {
                return None;
            }
            let actual: BTreeSet<_> = stored.iter().filter_map(Value::as_str).collect();
            if expected.iter().any(|k| !actual.contains(k.as_str())) {
                return None;
            }
            for key in expected {
                if let Some(count) = stats.get_mut(&key) {
                    *count += 1;
                } else if stats.len() < MAX_FREQUENCIES {
                    stats.insert(key, 1);
                }
            }
        }
        Some(message)
    }

    pub fn manifest(&self, binding: Value) -> Value {
        match &self.frequencies {
            Some(stats) => json!({"binding":binding,"frequencies":stats,"format":"audited-keys-1"}),
            None => binding,
        }
    }
}

pub(super) fn binding(manifest: &Value) -> &Value {
    if manifest["format"] == "audited-keys-1" {
        &manifest["binding"]
    } else {
        manifest
    }
}

/// Only the keys used by this pattern are needed from the bounded frequency
/// sample. Missing frequencies choose an ordering and never certify absence.
pub(super) fn query(manifest: &Value, pattern: &str, leaf: bool) -> Option<Value> {
    let stats = manifest["frequencies"].as_object()?;
    let keys = required_keys(pattern.as_bytes()).ok()?;
    if keys.is_empty() {
        return None;
    }
    let selected = keys
        .into_iter()
        .filter_map(|k| stats.get(&k)?.as_u64().map(|n| (k, n)))
        .collect();
    if leaf {
        libwildcard::quickwit::covered_gram_leaf_candidate(pattern.as_bytes(), &selected).ok()
    } else {
        covered_gram_candidate(pattern.as_bytes(), &selected).ok()
    }
}
