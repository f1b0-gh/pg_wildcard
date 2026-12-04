// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
#![cfg(feature = "quickwit")]

use libwildcard::hot::native::*;
use libwildcard::quickwit::{Generation, Split, SplitCatalog, SplitOptions};
use std::collections::BTreeMap;
use std::ops::ControlFlow;

fn setup() -> (ResidentOriginals, SplitCatalog) {
    let g = Generation {
        snapshot: "s1".into(),
        source_digest: [1; 32],
        source_field: "message".into(),
        index_uid: "i:1".into(),
        mapping_uid: "1".into(),
    };
    let split = Split {
        id: "a".into(),
        footer_start: 1,
        footer_end: 10,
        documents: 3,
        delete_opstamp: 0,
    };
    let catalog = SplitCatalog::admit(g.clone(), vec![split], []).unwrap();
    let rows = [
        (-4, b"vpn-gap".as_slice(), Coverage::Uncovered),
        (2, b"vpn-first".as_slice(), Coverage::Indexed),
        (8, b"vpn-gap".as_slice(), Coverage::Uncovered),
        (15, b"false positive".as_slice(), Coverage::Indexed),
        (19, b"vpn-last".as_slice(), Coverage::Indexed),
        (20, b"vpn-tail".as_slice(), Coverage::Uncovered),
    ];
    let mut source = ResidentOriginals::from_verified_rows(
        g,
        rows,
        ProjectionLimits {
            max_rows: 8,
            max_value_bytes: 120,
        },
    )
    .unwrap();
    let mut audit = source.audit_coverage(&catalog).unwrap();
    for id in [2, 15, 19] {
        audit.published(id).unwrap();
    }
    audit.finish().unwrap();
    (source, catalog)
}

fn page(ids: &[i64]) -> LeafPage {
    LeafPage {
        total: 3,
        attempted: 1,
        successful: 1,
        failed: 0,
        hits: ids
            .iter()
            .map(|&id| LeafHit {
                id,
                split_id: "a".into(),
                segment: 0,
                document: 0,
            })
            .collect(),
    }
}

#[test]
fn grow_after_first_fetch_and_merge_the_gap_in_global_order() {
    let (source, catalog) = setup();
    let mut cursor = LeafSearch::new(
        &source,
        &catalog,
        "vpn-*",
        &BTreeMap::new(),
        SplitOptions::default(),
        PageSizes::new(1, 64).unwrap(),
    )
    .unwrap();
    assert_eq!(cursor.request().unwrap().limit, 1);
    let mut hits = Vec::new();
    let mut visit = |v: &[i64]| {
        hits.extend_from_slice(v);
        ControlFlow::Continue(())
    };
    cursor.accept(page(&[2]), &mut visit).unwrap();
    let next = cursor.request().unwrap();
    assert_eq!((next.after.unwrap().id, next.limit), (2, 2));
    cursor.accept(page(&[15, 19]), &mut visit).unwrap();
    assert!(cursor.request().is_none());
    let receipt = cursor.finish(&mut visit).unwrap();
    assert_eq!(
        (
            receipt.pages,
            receipt.candidates,
            receipt.rechecked,
            receipt.matches
        ),
        (2, 3, 6, 5)
    );
    assert_eq!(hits, [-4, 2, 8, 19, 20]);
}

#[test]
fn early_stop_bad_page_and_late_error_never_complete() {
    let (source, catalog) = setup();
    let make = || {
        LeafSearch::new(
            &source,
            &catalog,
            "vpn-*",
            &BTreeMap::new(),
            SplitOptions::default(),
            PageSizes::new(1, 64).unwrap(),
        )
        .unwrap()
    };
    let mut sink = |_: &[i64]| ControlFlow::Continue(());
    assert!(make().finish(&mut sink).is_err());
    let mut cancelled = make();
    assert!(
        cancelled
            .accept(page(&[2]), &mut |_| ControlFlow::Break(()))
            .is_err()
    );
    assert!(cancelled.finish(&mut sink).is_err());
    for bad in [
        LeafPage {
            failed: 1,
            ..page(&[19])
        },
        LeafPage {
            total: 2,
            ..page(&[19])
        },
        page(&[]),
        page(&[2]),
        page(&[999]),
        page(&[8]),
        LeafPage {
            successful: 0,
            ..page(&[19])
        },
    ] {
        let mut cursor = make();
        cursor.accept(page(&[2]), &mut sink).unwrap();
        assert!(cursor.accept(bad, &mut sink).is_err());
        assert!(cursor.finish(&mut sink).is_err());
    }
}

#[test]
fn wrong_generation_refused_before_sending_a_request() {
    let (source, catalog) = setup();
    let mut changed = catalog.generation().clone();
    changed.snapshot = "s2".into();
    let other = SplitCatalog::admit(changed, catalog.splits().to_vec(), []).unwrap();
    assert!(
        LeafSearch::new(
            &source,
            &other,
            "*",
            &BTreeMap::new(),
            SplitOptions::default(),
            PageSizes::default()
        )
        .is_err()
    );
    assert!(PageSizes::new(0, 128).is_err());
    assert!(PageSizes::new(128, 8).is_err());
    assert!(PageSizes::new(8, 4097).is_err());
}

#[test]
fn calibrated_original_route_completes_every_visible_occurrence() {
    let (source, catalog) = setup();
    let policy = SearchPolicy {
        cutoff: Some(CandidateCutoff::basis_points(2508).unwrap()),
        ..Default::default()
    };
    let RoutedSearch::Originals(scan) =
        RoutedSearch::plan(&source, &catalog, "vpn-*", None, policy).unwrap()
    else {
        panic!("expected source fallback on unknown coverage");
    };
    let mut ids = Vec::new();
    let receipt = scan
        .run(&mut |batch| {
            ids.extend_from_slice(batch);
            ControlFlow::Continue(())
        })
        .unwrap();
    assert_eq!(ids, [-4, 2, 8, 19, 20]);
    assert_eq!(
        (receipt.pages, receipt.matches, receipt.rechecked),
        (0, 5, 6)
    );
}

#[test]
fn duplicate_across_splits_or_short_match_all_never_becomes_a_negative_proof() {
    let (mut source, catalog) = setup();
    let mut cursor = LeafSearch::new(
        &source,
        &catalog,
        "vpn-*",
        &BTreeMap::new(),
        Default::default(),
        Default::default(),
    )
    .unwrap();
    let mut sink = |_: &[i64]| ControlFlow::Continue(());
    let zero = LeafPage {
        total: 0,
        ..page(&[])
    };
    assert!(cursor.accept(zero, &mut sink).is_err());
    assert!(cursor.finish(&mut sink).is_err());
    let mut left = catalog.splits()[0].clone();
    left.documents = 1;
    let mut right = left.clone();
    right.id = "b".into();
    right.documents = 2;
    let other = SplitCatalog::admit(catalog.generation().clone(), vec![left, right], []).unwrap();
    let mut audit = source.audit_coverage(&other).unwrap();
    audit.published(2).unwrap();
    assert!(audit.published(2).is_err());
    assert!(audit.finish().is_err());
    assert!(
        LeafSearch::new(
            &source,
            &other,
            "vpn-*",
            &BTreeMap::new(),
            Default::default(),
            Default::default()
        )
        .is_err()
    );
    assert!(matches!(
        RoutedSearch::plan(&source, &other, "vpn-*", None, Default::default()).unwrap(),
        RoutedSearch::Originals(_)
    ));
    let mut short = source.audit_coverage(&other).unwrap();
    short.published(2).unwrap();
    assert!(short.finish().is_err());
}

#[test]
fn calibrated_cost_uses_the_mandatory_terms_actually_sent_to_quickwit() {
    use libwildcard::quickwit::{PredicateTerms, PublishedRow, SplitSummary, index_keys};
    let (source, initial) = setup();
    let split = initial.splits()[0].clone();
    let rows = [
        (2, b"vpn-first".as_slice()),
        (15, b"false positive".as_slice()),
        (19, b"vpn-last".as_slice()),
    ];
    let mut frequencies = BTreeMap::new();
    let published = rows.iter().map(|&(id, v)| {
        let keys = index_keys(v).unwrap();
        for k in &keys {
            *frequencies.entry(k.clone()).or_default() += 1;
        }
        PublishedRow {
            id,
            overflow: false,
            keys,
        }
    });
    let summary = SplitSummary::audit(initial.generation(), &split, rows, published).unwrap();
    let c = SplitCatalog::admit(initial.generation().clone(), vec![split], [summary]).unwrap();
    let policy = SearchPolicy {
        cutoff: Some(CandidateCutoff::basis_points(7000).unwrap()),
        ..Default::default()
    };
    let p = "vpn-*pos*";
    // Prefix returns two of six visible rows plus three gaps. The interior gram
    // occurs once, so the intersection can require at most four source rechecks.
    assert!(matches!(
        RoutedSearch::plan(&source, &c, p, Some(&frequencies), policy).unwrap(),
        RoutedSearch::Originals(_)
    ));
    let policy = SearchPolicy {
        splits: SplitOptions {
            predicate: PredicateTerms::Intersection,
            ..policy.splits
        },
        ..policy
    };
    assert!(matches!(
        RoutedSearch::plan(&source, &c, p, Some(&frequencies), policy).unwrap(),
        RoutedSearch::Quickwit(_)
    ));
}
