// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
use libwildcard_core::core::pattern::{PatternTooLong, Piece, parse_wildcard_checked};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Quickwit REST query DSL value.
pub type Query = Value;

/// Maximum source bytes in the audited raw-token and gram-index profile.
pub const MAX_INDEXED_BYTES: usize = 255;

/// REST query for a raw, case-sensitive, single-token `message` field. A caller
/// must scan locally for unsupported syntax, uncovered values and tokenizer overflow.
pub fn raw_candidate(pattern: &str) -> Option<Value> {
    if pattern.is_empty()
        || pattern.len() > 8192
        || !pattern
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'*' | b'-' | b'.' | b'/' | b'_'))
    {
        return None;
    }
    Some(json!({"wildcard":{"message":{"value":pattern,"case_insensitive":false}}}))
}

fn hex(bytes: &[u8], prefix: bool) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut key = String::with_capacity(bytes.len() * 2 + usize::from(prefix));
    if prefix {
        key.push('p');
    }
    for &b in bytes {
        key.push(char::from(DIGITS[usize::from(b >> 4)]));
        key.push(char::from(DIGITS[usize::from(b & 15)]));
    }
    key
}

/// Terms to populate the raw-token array `keys`. Set `overflow=true` when this
/// returns `None`; these occurrences must remain searchable on every query.
pub fn index_keys(original: &[u8]) -> Option<BTreeSet<String>> {
    if original.len() > MAX_INDEXED_BYTES {
        return None;
    }
    let mut keys: BTreeSet<_> = original.windows(3).map(|w| hex(w, false)).collect();
    keys.extend((3..=original.len().min(8)).map(|n| hex(&original[..n], true)));
    Some(keys)
}

/// Every literal byte trigram which a raw match must contain and, when possible,
/// the longest published anchored prefix. These are necessary, never sufficient.
pub fn required_keys(pattern: &[u8]) -> Result<BTreeSet<String>, PatternTooLong> {
    let pieces = parse_wildcard_checked(pattern)?;
    let mut keys = literal_grams(&pieces);
    keys.extend(prefix_key(&pieces));
    Ok(keys)
}

fn prefix_key(pieces: &[Piece]) -> Option<String> {
    match pieces.first() {
        Some(Piece::Lit(bytes)) if bytes.len() >= 3 => {
            Some(hex(&bytes[..bytes.len().min(8)], true))
        }
        _ => None,
    }
}

fn literal_grams(pieces: &[Piece]) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for piece in pieces {
        if let Piece::Lit(bytes) = piece {
            keys.extend(bytes.windows(3).map(|w| hex(w, false)));
        }
    }
    keys
}

/// Conservative retrieval cost bound for the default one-term predicate. This
/// also bounds an intersection using the same histogram and normal postings.
/// Return the source row count directly when frequencies are unavailable.
pub fn candidate_upper_bound(
    pattern: &[u8],
    complete_document_frequencies: &BTreeMap<String, u64>,
    rows: u64,
    recheck_rows: u64,
) -> Result<u64, PatternTooLong> {
    candidate_upper_bound_for(
        pattern,
        complete_document_frequencies,
        rows,
        recheck_rows,
        PredicateTerms::One,
    )
}

/// Bound the candidates of the actual remote query under an exhaustive histogram
/// of published non-overflow document frequencies. Missing keys then have zero
/// frequency. `rows` includes the source gap. Include every overflow and gap
/// row in `recheck_rows`. This predictor applies only to certified postings.
pub fn candidate_upper_bound_for(
    pattern: &[u8],
    complete_document_frequencies: &BTreeMap<String, u64>,
    rows: u64,
    recheck_rows: u64,
    shape: PredicateTerms,
) -> Result<u64, PatternTooLong> {
    let keys = required_keys(pattern)?;
    let terms = remote_keys(&keys, complete_document_frequencies, shape);
    Ok(terms
        .into_iter()
        .map(|k| complete_document_frequencies.get(k).copied().unwrap_or(0))
        .min()
        .map_or(rows, |n| n.saturating_add(recheck_rows).min(rows)))
}

/// Shape of the predicate sent to Quickwit. Both modes require exact rechecks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PredicateTerms {
    /// Prefer the anchored prefix, otherwise the least frequent necessary trigram.
    #[default]
    One,
    /// Conjoin up to 32 necessary terms. Bounds remote Boolean query size.
    Intersection,
}

fn remote_keys<'a>(
    keys: &'a BTreeSet<String>,
    freq: &BTreeMap<String, u64>,
    shape: PredicateTerms,
) -> Vec<&'a str> {
    let ranked = keys.iter().map(|key| {
        (
            !key.starts_with('p'),
            freq.get(key).copied().unwrap_or(0),
            key.as_str(),
        )
    });
    if shape == PredicateTerms::One {
        return ranked.min().map(|(_, _, key)| key).into_iter().collect();
    }
    const MAX_CLAUSES: usize = 32;
    let mut ranked: Vec<_> = ranked.collect();
    if ranked.len() > MAX_CLAUSES {
        ranked.select_nth_unstable(MAX_CLAUSES);
        ranked.truncate(MAX_CLAUSES);
    }
    ranked.sort_unstable();
    ranked.into_iter().map(|(_, _, key)| key).collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OverflowPredicate {
    Include,
    Exclude,
    Disjoint,
}

fn predicate(keys: &[&str], leaf: bool, overflow_mode: OverflowPredicate) -> Value {
    let term = |field: &str, value: &str| {
        if leaf {
            json!({"type":"term","field":field,"value":value})
        } else {
            json!({"term":{field:value}})
        }
    };
    let terms: Vec<_> = keys.iter().map(|k| term("keys", k)).collect();
    let candidate = match terms.as_slice() {
        [] if leaf => json!({"type":"match_all"}),
        [] => json!({"match_all":{}}),
        [v] => v.clone(),
        _ if leaf => json!({"type":"bool","must":terms}),
        _ => json!({"bool":{"must":terms}}),
    };
    if overflow_mode == OverflowPredicate::Disjoint {
        return candidate;
    }
    let overflow = term("overflow", "true");
    if overflow_mode == OverflowPredicate::Exclude {
        if leaf {
            json!({"type":"bool","must":[candidate],"must_not":[overflow]})
        } else {
            json!({"bool":{"must":[candidate],"must_not":[overflow]}})
        }
    } else if keys.is_empty() {
        candidate
    } else if leaf {
        json!({"type":"bool","should":[candidate,overflow]})
    } else {
        json!({"bool":{"should":[candidate,overflow],"minimum_should_match":1}})
    }
}

fn one_key_query(
    pattern: &[u8],
    frequencies: &BTreeMap<String, u64>,
    leaf: bool,
    overflow: OverflowPredicate,
) -> Result<Value, PatternTooLong> {
    let pieces = parse_wildcard_checked(pattern)?;
    // Anchored searches can choose the published prefix before allocating a gram set.
    if let Some(prefix) = prefix_key(&pieces) {
        return Ok(predicate(&[&prefix], leaf, overflow));
    }
    let grams = literal_grams(&pieces);
    Ok(predicate(
        &remote_keys(&grams, frequencies, PredicateTerms::One),
        leaf,
        overflow,
    ))
}

/// REST candidate for ordinary covered postings plus overflow. An unindexed
/// source file must still be searched locally.
pub fn gram_candidate(
    pattern: &[u8],
    frequencies: &BTreeMap<String, u64>,
) -> Result<Value, PatternTooLong> {
    one_key_query(pattern, frequencies, false, OverflowPredicate::Include)
}

/// Covered-postings REST query for an installation that separately verifies
/// **all** overflow originals. It explicitly excludes overflow documents even
/// when an older publisher retained their normal keys.
pub fn covered_gram_candidate(
    pattern: &[u8],
    frequencies: &BTreeMap<String, u64>,
) -> Result<Value, PatternTooLong> {
    one_key_query(pattern, frequencies, false, OverflowPredicate::Exclude)
}

/// Candidate AST for Quickwit 0.9.1's version-specific LeafSearch RPC.
pub fn gram_leaf_candidate(
    pattern: &[u8],
    frequencies: &BTreeMap<String, u64>,
) -> Result<Value, PatternTooLong> {
    one_key_query(pattern, frequencies, true, OverflowPredicate::Include)
}

/// Native counterpart to [`covered_gram_candidate`]. Requires a complete
/// separately rechecked overflow set and audited non-overflow postings.
pub fn covered_gram_leaf_candidate(
    pattern: &[u8],
    frequencies: &BTreeMap<String, u64>,
) -> Result<Value, PatternTooLong> {
    one_key_query(pattern, frequencies, true, OverflowPredicate::Exclude)
}

mod splits;
mod summary;
pub use splits::{OccurrenceRange, SplitCatalog, SplitOptions, SplitPlan, SplitSkipping};
pub use summary::{CatalogError, Generation, PublishedRow, Split, SplitAudit, SplitSummary};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod split_tests;
