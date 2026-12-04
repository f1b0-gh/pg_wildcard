// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
use super::*;
use libwildcard_core::{Matcher, View};
use std::cell::Cell;

fn generation() -> Generation {
    Generation {
        snapshot: "42".into(),
        source_digest: [11; 32],
        source_field: "message".into(),
        index_uid: "log:abc".into(),
        mapping_uid: "efg".into(),
    }
}
fn split(id: &str, n: u64) -> Split {
    Split {
        id: id.into(),
        footer_start: 123,
        footer_end: 456,
        documents: n,
        delete_opstamp: 0,
    }
}
fn document(id: i64, s: &[u8], force: bool) -> PublishedRow {
    PublishedRow {
        id,
        overflow: force || s.len() > 255,
        keys: index_keys(s).unwrap_or_default(),
    }
}
fn seal(g: &Generation, s: &Split, rows: &[(i64, Vec<u8>, bool)]) -> SplitSummary {
    SplitSummary::audit(
        g,
        s,
        rows.iter().map(|(id, v, _)| (*id, v.as_slice())),
        rows.iter().map(|(id, v, force)| document(*id, v, *force)),
    )
    .unwrap()
}
fn eval(ast: &Value, canonical: &PublishedRow, leaf: bool) -> bool {
    let kind = ast.get("type").and_then(Value::as_str);
    if kind == Some("match_all") || ast.get("match_all").is_some() {
        return true;
    }
    if kind == Some("term") || ast.get("term").is_some() {
        let (field, value) = if leaf {
            (
                ast["field"].as_str().unwrap(),
                ast["value"].as_str().unwrap(),
            )
        } else {
            let (field, val) = ast["term"].as_object().unwrap().iter().next().unwrap();
            (field.as_str(), val.as_str().unwrap())
        };
        return match field {
            "keys" => canonical.keys.contains(value),
            "overflow" => canonical.overflow == (value == "true"),
            _ => panic!("unsupported field"),
        };
    }
    let b = if leaf {
        assert_eq!(kind, Some("bool"));
        ast
    } else {
        &ast["bool"]
    };
    assert!(b.is_object());
    let all = |kind: &str| {
        b[kind]
            .as_array()
            .into_iter()
            .flatten()
            .all(|q| eval(q, canonical, leaf))
    };
    let any = |kind: &str| {
        b[kind]
            .as_array()
            .into_iter()
            .flatten()
            .any(|q| eval(q, canonical, leaf))
    };
    all("must") && !any("must_not") && (b.get("should").is_none() || any("should"))
}

#[test]
fn exact_matches_survive_all_split_and_predicate_policies() {
    let g = generation();
    let mut groups = vec![Vec::new(); 5];
    let mut values: Vec<_> = [
        b"".as_slice(),
        b"vpn-one",
        b"a\0net",
        b"net-*",
        b"xyzabc",
        b"xxtimeout",
        b"bad\xffbytes",
        "ß☃".as_bytes(),
        b"escaped?",
        b"tail\\",
        b"abzzcde",
    ]
    .into_iter()
    .map(ToOwned::to_owned)
    .collect();
    for i in 0u8..100 {
        values.push(vec![b'x', i, b'a', b'b', b'c', i, b'z']);
    }
    values.extend([
        vec![b'a'; 255],
        vec![b'a'; 256],
        b"vpn-legacy-overflow".to_vec(),
    ]);
    for (i, v) in values.into_iter().enumerate() {
        groups[i % 5].push((i as i64 - 4, v, i % 13 == 0));
    }
    let splits: Vec<_> = groups
        .iter()
        .enumerate()
        .map(|(i, g)| split(&format!("s{i}"), g.len() as u64))
        .collect();
    let summaries: Vec<_> = groups
        .iter()
        .zip(&splits)
        .map(|(rows, s)| seal(&g, s, rows))
        .collect();
    let f = BTreeMap::new();
    for n in [0, 2, 5] {
        let inventory =
            SplitCatalog::admit(g.clone(), splits.clone(), summaries.iter().take(n).cloned())
                .unwrap();
        assert_eq!(inventory.certified_splits(), n);
        for p in [
            "",
            "*",
            "?",
            "*nope*",
            "vpn-*",
            "*timeout*",
            "*abc*",
            "abc??",
            "*ab*cde*",
            r"net-\*",
            r"escaped\?",
            r"tail\",
            "*☃",
            "*\0*",
            "x?a*",
            "*aaaa*",
            "*ß*",
        ] {
            let matcher = Matcher::wildcard(p, View::Raw).unwrap();
            let needed = required_keys(p.as_bytes()).unwrap();
            for skip in [
                SplitSkipping::None,
                SplitSkipping::One,
                SplitSkipping::Intersection,
            ] {
                for shape in [PredicateTerms::One, PredicateTerms::Intersection] {
                    for local in [false, true] {
                        let plan = inventory
                            .select(
                                p.as_bytes(),
                                &f,
                                SplitOptions {
                                    skipping: skip,
                                    predicate: shape,
                                    local_overflow: local,
                                },
                            )
                            .unwrap();
                        let selected: BTreeSet<_> = plan.splits.iter().map(|s| &s.id).collect();
                        let mut remote_count = 0u64;
                        for (s, rows) in splits.iter().zip(&groups) {
                            for (id, v, force) in rows {
                                let row = document(*id, v, *force);
                                let cover =
                                    selected.contains(&s.id) && eval(&plan.rest_query, &row, false);
                                assert_eq!(
                                    eval(&plan.rest_query, &row, false),
                                    eval(&plan.leaf_query, &row, true)
                                );
                                remote_count += u64::from(cover);
                                let extra = plan.local_overflow.binary_search(id).is_ok();
                                assert!(!(cover && extra), "duplicate covered overflow");
                                if matcher.is_match(v) {
                                    assert!(cover || extra, "lost {p:?} at {id}");
                                    if !row.overflow {
                                        assert!(needed.is_subset(&row.keys));
                                    }
                                }
                            }
                        }
                        if let Some(expected) = plan.expected_remote_hits {
                            assert_eq!(remote_count, expected);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn drift_or_missing_summaries_keep_current_splits_and_disable_local_overflow() {
    let g = generation();
    let a = split("a", 1);
    let b = split("b", 1);
    let summary = seal(&g, &a, &[(1, b"vpn-a".to_vec(), true)]);
    let other = seal(&g, &b, &[(2, b"bbb".to_vec(), false)]);
    let absent = BTreeMap::new();
    let make = |live: Vec<Split>, summaries: Vec<SplitSummary>| {
        SplitCatalog::admit(g.clone(), live, summaries).unwrap()
    };
    let c = make(
        vec![a.clone(), b.clone()],
        vec![summary.clone(), other.clone()],
    );
    let plan = c
        .select(b"nothing", &absent, SplitOptions::default())
        .unwrap();
    assert!(plan.splits.is_empty());
    assert_eq!(plan.expected_remote_hits, Some(0));
    assert_eq!(plan.local_overflow, [1]);
    let c = make(vec![a.clone(), b.clone()], vec![other.clone()]);
    let plan = c
        .select(b"nothing", &absent, SplitOptions::default())
        .unwrap();
    assert_eq!(plan.splits, [&a]);
    assert!(plan.local_overflow.is_empty());
    let mut old = g.clone();
    old.snapshot = "41".into();
    let stale = seal(&old, &b, &[(2, b"bbb".to_vec(), false)]);
    let c = make(vec![a.clone(), b.clone()], vec![summary.clone(), stale]);
    assert_eq!(
        c.select(b"nothing", &absent, SplitOptions::default())
            .unwrap()
            .splits,
        [&a, &b]
    );
    for changed in [
        Split {
            footer_end: 457,
            ..b.clone()
        },
        Split {
            documents: 2,
            ..b.clone()
        },
    ] {
        let c = make(vec![changed.clone()], vec![other.clone()]);
        assert_eq!(c.certified_splits(), 0);
        assert_eq!(
            c.select(b"nothing", &absent, SplitOptions::default())
                .unwrap()
                .splits,
            [&changed]
        );
    }
    let changed = Split {
        delete_opstamp: 4,
        ..b
    };
    assert_eq!(
        SplitCatalog::admit(g.clone(), vec![changed], [other]).unwrap_err(),
        CatalogError::InvalidIdentity
    );
    let c = make(vec![a.clone()], vec![summary.clone(), summary]);
    assert_eq!(c.certified_splits(), 0);
    assert_eq!(
        SplitCatalog::admit(g, vec![a.clone(), a], Vec::new()).unwrap_err(),
        CatalogError::InvalidIdentity
    );
}

#[test]
fn reject_incomplete_inconsistent_and_excess_streams() {
    let g = generation();
    let s = split("a", 2);
    let rows = [(11, b"abcdef".as_slice()), (12, b"xyx".as_slice())];
    let p = vec![
        document(11, rows[0].1, false),
        document(12, rows[1].1, false),
    ];
    assert!(SplitSummary::audit(&g, &s, rows, &p).is_ok());
    let mut wrong = p.clone();
    wrong[0].keys.remove("616263");
    assert_eq!(
        SplitSummary::audit(&g, &s, rows, &wrong).unwrap_err(),
        CatalogError::Audit
    );
    let mut wrong = p.clone();
    wrong[1].id = 11;
    assert!(SplitSummary::audit(&g, &s, rows, &wrong).is_err());
    assert!(SplitSummary::audit(&g, &s, rows, &p[..1]).is_err());
    assert!(SplitSummary::audit(&g, &s, rows.into_iter().chain(rows), &p).is_err());
    assert!(SplitSummary::audit(&g, &s, rows, p.iter().chain(&p)).is_err());
    let long = [b'z'; 256];
    let d = PublishedRow {
        id: 11,
        keys: BTreeSet::new(),
        overflow: false,
    };
    assert!(SplitSummary::audit(&g, &split("a", 1), [(11, &long[..])], [d]).is_err());
    let dup = [(1, b"a".as_slice()), (1, b"b".as_slice())];
    assert!(
        SplitSummary::audit(
            &g,
            &s,
            dup,
            [document(1, b"a", false), document(1, b"b", false)]
        )
        .is_err()
    );
}

#[test]
fn signed_payload_roundtrip_rejects_truncation_tampering_counts_and_trailing_data() {
    let g = generation();
    let s = split("a", 2);
    let summary = seal(
        &g,
        &s,
        &[(1, b"v\0pn".to_vec(), false), (2, vec![b'x'; 256], true)],
    );
    let signed = summary.encode();
    assert_eq!(
        SplitSummary::from_authenticated(&signed, |v| v == signed).unwrap(),
        summary
    );
    for end in 0..signed.len() {
        assert!(SplitSummary::from_authenticated(&signed[..end], |_| true).is_err());
    }
    let mut extra = signed.clone();
    extra.push(0);
    assert!(SplitSummary::from_authenticated(&extra, |_| true).is_err());
    for idx in 0..signed.len() {
        let mut changed = signed.clone();
        changed[idx] ^= 42;
        assert_eq!(
            SplitSummary::from_authenticated(&changed, |v| v == signed).unwrap_err(),
            CatalogError::Authentication
        );
    }
    let mut invalid_count = signed.clone();
    let n = 8
        + [
            &g.snapshot,
            &g.source_field,
            &g.index_uid,
            &g.mapping_uid,
            &s.id,
        ]
        .iter()
        .map(|name| 2 + name.len())
        .sum::<usize>()
        + 32
        + 2 * 8;
    invalid_count[n..n + 8].copy_from_slice(&u64::MAX.to_be_bytes());
    assert_eq!(
        SplitSummary::from_authenticated(&invalid_count, |_| true).unwrap_err(),
        CatalogError::Limit
    );
    let called = Cell::new(false);
    assert_eq!(
        SplitSummary::from_authenticated(&vec![0; 4 * 1024 * 1024 + 1], |_| {
            called.set(true);
            true
        })
        .unwrap_err(),
        CatalogError::Limit
    );
    assert!(!called.get());
    let last = signed.len() - 12;
    let mut bad = signed;
    bad[last..last + 4].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(
        SplitSummary::from_authenticated(&bad, |_| true).unwrap_err(),
        CatalogError::Limit
    );
}

#[test]
fn queries_are_bounded_and_cost_estimates_cannot_overflow() {
    let p = (0..180).map(|n| format!("k{n:03}")).collect::<String>();
    let g = generation();
    let s = split("s", 0);
    let summary = seal(&g, &s, &[]);
    let c = SplitCatalog::admit(g, vec![s], [summary]).unwrap();
    let plan = c
        .select(
            p.as_bytes(),
            &BTreeMap::new(),
            SplitOptions {
                predicate: PredicateTerms::Intersection,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(plan.expected_remote_hits, Some(0));
    let group = plan
        .leaf_query
        .pointer("/must")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(group.len(), 32);
    assert!(
        required_keys(&[b'a'; libwildcard_core::core::pattern::MAX_PATTERN_BYTES + 1]).is_err()
    );
    assert!(
        c.select(
            &[b'a'; libwildcard_core::core::pattern::MAX_PATTERN_BYTES + 1],
            &BTreeMap::new(),
            SplitOptions::default()
        )
        .is_err()
    );
    let f = BTreeMap::from([("616263".into(), u64::MAX)]);
    assert_eq!(candidate_upper_bound(b"*abc*", &f, 12, 10).unwrap(), 12);
    assert_eq!(
        candidate_upper_bound(b"*abc*", &BTreeMap::new(), 12, 2).unwrap(),
        2
    );
    assert_eq!(candidate_upper_bound(b"??", &f, 12, 2).unwrap(), 12);
    let counts = BTreeMap::from([
        ("p616263".into(), 250),
        ("616263".into(), 300),
        ("726172".into(), 1),
        ("617265".into(), 2),
    ]);
    assert_eq!(
        candidate_upper_bound(b"abc*rare*", &counts, 1000, 20).unwrap(),
        270
    );
    assert_eq!(
        candidate_upper_bound_for(
            b"abc*rare*",
            &counts,
            1000,
            20,
            PredicateTerms::Intersection
        )
        .unwrap(),
        21
    );

    let overflow = document(3, b"abc", true);
    assert!(!eval(
        &covered_gram_candidate(b"abc", &f).unwrap(),
        &overflow,
        false
    ));
    assert!(!eval(
        &covered_gram_candidate(b"*", &f).unwrap(),
        &overflow,
        false
    ));
}

#[test]
fn uncertified_missing_postings_still_return_the_matching_original() {
    let g = generation();
    let ok = split("known", 1);
    let missing = split("missing", 1);
    let row = PublishedRow {
        id: 20,
        overflow: false,
        keys: BTreeSet::new(),
    };
    let raw = b"vpn-secret";
    assert!(Matcher::wildcard("vpn-*", View::Raw).unwrap().is_match(raw));
    assert!(SplitSummary::audit(&g, &missing, [(20, raw.as_slice())], [&row]).is_err());
    let summary = seal(&g, &ok, &[(10, b"other".to_vec(), false)]);
    let c = SplitCatalog::admit(g, vec![ok, missing.clone()], [summary]).unwrap();
    let plan = c
        .select(b"vpn-*", &BTreeMap::new(), SplitOptions::default())
        .unwrap();
    assert_eq!(plan.splits, [&missing]);
    assert_eq!(plan.expected_remote_hits, Some(1));
    assert!(plan.local_overflow.is_empty());
    assert_eq!(plan.leaf_query, json!({"type":"match_all"}));
    assert_eq!(plan.rest_query, json!({"match_all":{}}));
    assert!(eval(&plan.leaf_query, &row, true));
    assert!(eval(&plan.rest_query, &row, false));
    assert_eq!(c.certified_overflow_count(), None);
}

#[test]
fn local_overflow_uses_a_bare_term_only_when_the_streams_are_disjoint() {
    let g = generation();
    assert_eq!(
        SplitCatalog::admit(g.clone(), vec![], [])
            .unwrap()
            .certified_overflow_count(),
        Some(0)
    );
    let s = split("s", 2);
    let rows = [(1, b"vpn-home".as_slice()), (2, b"vpn-over".as_slice())];
    let f = BTreeMap::new();
    for retain in [false, true] {
        let mut overflow = document(2, rows[1].1, true);
        if !retain {
            overflow.keys.clear();
        }
        let summary = SplitSummary::audit(
            &g,
            &s,
            rows,
            [document(1, rows[0].1, false), overflow.clone()],
        )
        .unwrap();
        let blob = summary.encode();
        let summary = SplitSummary::from_authenticated(&blob, |b| b == blob).unwrap();
        let c = SplitCatalog::admit(g.clone(), vec![s.clone()], [summary]).unwrap();
        assert_eq!(c.certified_overflow_count(), Some(1));
        for p in [b"vpn-*".as_slice(), b"*"] {
            let plan = c.select(p, &f, SplitOptions::default()).unwrap();
            assert_eq!(plan.local_overflow, [2]);
            assert_eq!(
                plan.expected_remote_hits,
                if p == b"*" { Some(1) } else { None }
            );
            assert_eq!(
                plan.leaf_query.get("must_not").is_some(),
                retain || p == b"*"
            );
            assert!(!eval(&plan.leaf_query, &overflow, true));
            assert!(!eval(
                &covered_gram_leaf_candidate(p, &f).unwrap(),
                &overflow,
                true
            ));
            assert!(!eval(
                &covered_gram_candidate(p, &f).unwrap(),
                &overflow,
                false
            ));
        }
    }
}

#[test]
fn interleaved_split_audits_require_every_correct_row_and_remain_failed_after_an_error() {
    let g = generation();
    let sa = split("a", 2);
    let sb = split("b", 1);
    let mut a = SplitAudit::new(&g, &sa).unwrap();
    let mut b = SplitAudit::new(&g, &sb).unwrap();
    a.push(1, b"abc", &document(1, b"abc", false)).unwrap();
    b.push(5, b"de", &document(5, b"de", false)).unwrap();
    a.push(10, b"abc", &document(10, b"abc", true)).unwrap();
    assert_eq!((a.terms(), a.overflow_count()), (2, 1));
    assert_eq!(
        b.finish().unwrap(),
        seal(&g, &sb, &[(5, b"de".to_vec(), false)])
    );
    assert_eq!(
        a.finish().unwrap(),
        seal(
            &g,
            &sa,
            &[(1, b"abc".to_vec(), false), (10, b"abc".to_vec(), true)]
        )
    );
    let mut failed = SplitAudit::new(&g, &sb).unwrap();
    assert_eq!(
        failed.push(5, b"abc", &document(4, b"abc", false)),
        Err(CatalogError::Audit)
    );
    assert_eq!(
        failed.push(5, b"abc", &document(5, b"abc", false)),
        Err(CatalogError::Audit)
    );
    assert_eq!(failed.finish().unwrap_err(), CatalogError::Audit);
    let mut excess = SplitAudit::new(&g, &sb).unwrap();
    excess.push(2, b"abc", &document(2, b"abc", false)).unwrap();
    assert!(excess.push(5, b"abc", &document(5, b"abc", false)).is_err());
    assert!(excess.finish().is_err());
    assert!(SplitAudit::new(&g, &sa).unwrap().finish().is_err());
}
