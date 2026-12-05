// SPDX-License-Identifier: Apache-2.0
#![cfg(feature = "quickwit")]
use libwildcard::hot::native::{
    Coverage, LeafHit, LeafPage, LeafSearch, PageSizes, ProjectionLimits, ResidentOriginals,
    RoutedSearch, SearchPolicy,
};
use libwildcard::quickwit::{
    Generation, OccurrenceRange, PublishedRow, Split, SplitCatalog, SplitSummary, index_keys,
};
use std::collections::BTreeMap;
use std::ops::ControlFlow;

fn fixture() -> (ResidentOriginals, SplitCatalog) {
    let generation = Generation {
        snapshot: "s".into(),
        source_digest: [1; 32],
        source_field: "raw".into(),
        index_uid: "test:a".into(),
        mapping_uid: "m".into(),
    };
    let original = [
        (i64::MIN, "vmin", true),
        (-8, "left", true),
        (-4, "gap", false),
        (0, "overflow", true),
        (2, "boundary", true),
        (17, "gap", false),
        (i64::MAX, "vmax", true),
    ];
    let mut splits = vec![];
    let mut summaries = vec![];
    for (name, positions) in [("a", &[0, 1][..]), ("b", &[3, 4][..]), ("c", &[6][..])] {
        let split = Split {
            id: name.into(),
            footer_start: 1,
            footer_end: 2,
            documents: positions.len() as u64,
            delete_opstamp: 0,
        };
        let rows: Vec<_> = positions
            .iter()
            .map(|&i| (original[i].0, original[i].1.as_bytes()))
            .collect();
        let docs: Vec<_> = rows
            .iter()
            .map(|(id, v)| PublishedRow {
                id: *id,
                overflow: *id == 0,
                keys: index_keys(v).unwrap(),
            })
            .collect();
        summaries.push(SplitSummary::audit(&generation, &split, rows, &docs).unwrap());
        splits.push(split);
    }
    let catalog = SplitCatalog::admit(generation.clone(), splits, summaries).unwrap();
    let src = ResidentOriginals::from_verified_rows(
        generation,
        original.map(|(i, v, c)| {
            (
                i,
                v,
                if c {
                    Coverage::Indexed
                } else {
                    Coverage::Uncovered
                },
            )
        }),
        ProjectionLimits {
            max_rows: 8,
            max_value_bytes: 256,
        },
    )
    .unwrap();
    (src, catalog)
}

fn bind(source: &mut ResidentOriginals, catalog: &SplitCatalog, partial: bool) {
    let mut a = source.audit_coverage(catalog).unwrap();
    for (split, id) in [
        ("a", i64::MIN),
        ("a", -8),
        ("b", 0),
        ("b", 2),
        ("c", i64::MAX),
    ] {
        if partial && (id == i64::MIN || id == i64::MAX) {
            a.published(id).unwrap();
        } else {
            a.published_in(split, id).unwrap();
        }
    }
    a.finish().unwrap();
}
fn response(splits: usize, total: u64, ids: &[(i64, &str)]) -> LeafPage {
    LeafPage {
        total,
        failed: 0,
        successful: splits as u64,
        attempted: splits as u64,
        hits: ids
            .iter()
            .map(|(id, s)| LeafHit {
                id: *id,
                split_id: (*s).into(),
                segment: 0,
                document: 0,
            })
            .collect(),
    }
}

#[test]
fn signed_scope_prunes_only_witnessed_disjoint_splits_and_filters_every_source() {
    let (mut src, cat) = fixture();
    for partial in [true, false] {
        bind(&mut src, &cat, partial);
        let scope = OccurrenceRange::new(-4, 1).unwrap();
        let mut cur = LeafSearch::new_scoped(
            &src,
            &cat,
            "*",
            &BTreeMap::new(),
            Default::default(),
            PageSizes::default(),
            scope,
        )
        .unwrap();
        let ids = cur
            .request()
            .unwrap()
            .splits
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>();
        let mut out = vec![];
        let mut sink = |v: &[i64]| {
            out.extend_from_slice(v);
            ControlFlow::Continue(())
        };
        if partial {
            assert_eq!(ids, ["a", "b", "c"]);
            cur.accept(
                response(
                    3,
                    4,
                    &[(i64::MIN, "a"), (-8, "a"), (2, "b"), (i64::MAX, "c")],
                ),
                &mut sink,
            )
            .unwrap();
        } else {
            assert_eq!(ids, ["b"]);
            cur.accept(response(1, 1, &[(2, "b")]), &mut sink).unwrap();
        }
        let receipt = cur.finish(&mut sink).unwrap();
        assert_eq!(out, [-4, 0]);
        assert_eq!(receipt.matches, 2);
        assert_eq!(receipt.rechecked, 2);
    }
    for id in [i64::MIN, i64::MAX] {
        let scope = OccurrenceRange::new(id, id).unwrap();
        let mut cur = LeafSearch::new_scoped(
            &src,
            &cat,
            "*",
            &BTreeMap::new(),
            Default::default(),
            PageSizes::default(),
            scope,
        )
        .unwrap();
        let mut out = vec![];
        let mut sink = |v: &[i64]| {
            out.extend_from_slice(v);
            ControlFlow::Continue(())
        };
        if id == i64::MIN {
            cur.accept(response(1, 2, &[(id, "a"), (-8, "a")]), &mut sink)
                .unwrap();
        } else {
            cur.accept(response(1, 1, &[(id, "c")]), &mut sink).unwrap();
        }
        cur.finish(&mut sink).unwrap();
        assert_eq!(out, [id]);
    }
    assert!(OccurrenceRange::new(1, -1).is_none());
}

#[test]
fn stale_and_abandoned_certificates_fall_back_with_the_same_scope() {
    let (mut src, cat) = fixture();
    bind(&mut src, &cat, false);
    let mut stale = cat.generation().clone();
    stale.snapshot = "other".into();
    let stale = SplitCatalog::admit(stale, cat.splits().to_vec(), []).unwrap();
    assert!(matches!(
        RoutedSearch::plan_scoped(
            &src,
            &stale,
            "*",
            None,
            SearchPolicy::default(),
            OccurrenceRange::new(-4, 2).unwrap()
        )
        .unwrap(),
        RoutedSearch::Originals(_)
    ));
    {
        let mut a = src.audit_coverage(&cat).unwrap();
        assert!(a.published_in("forged", i64::MIN).is_err());
        assert!(a.finish().is_err());
    }
    for catalog in [&cat, &stale] {
        let RoutedSearch::Originals(scan) = RoutedSearch::plan_scoped(
            &src,
            catalog,
            "*",
            None,
            SearchPolicy::default(),
            OccurrenceRange::new(-4, 2).unwrap(),
        )
        .unwrap() else {
            panic!("expected source fallback")
        };
        let mut ids = vec![];
        let receipt = scan
            .run(&mut |v| {
                ids.extend_from_slice(v);
                ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(ids, [-4, 0, 2]);
        assert_eq!(receipt.rechecked, 3);
    }
}

#[test]
fn scoped_stream_rejects_bad_totals_and_impossible_ownership_and_honors_cancel() {
    let (mut src, cat) = fixture();
    bind(&mut src, &cat, false);
    let create = || {
        LeafSearch::new_scoped(
            &src,
            &cat,
            "*",
            &BTreeMap::new(),
            Default::default(),
            PageSizes::default(),
            OccurrenceRange::new(-4, 1).unwrap(),
        )
        .unwrap()
    };
    for bad in [
        response(1, 0, &[]),
        response(1, 1, &[(i64::MIN, "b")]),
        response(1, 1, &[(2, "a")]),
    ] {
        let mut c = create();
        assert!(c.accept(bad, &mut |_| ControlFlow::Continue(())).is_err());
        assert!(c.finish(&mut |_| ControlFlow::Continue(())).is_err());
    }
    // Split b contains an out-of-scope overflow at zero. Its remote exclusion
    // remains mandatory even if its ID was moved outside the visible local slice.
    let mut only_two = LeafSearch::new_scoped(
        &src,
        &cat,
        "*",
        &BTreeMap::new(),
        Default::default(),
        PageSizes::default(),
        OccurrenceRange::new(2, 2).unwrap(),
    )
    .unwrap();
    assert!(
        only_two
            .accept(response(1, 1, &[(0, "b")]), &mut |_| ControlFlow::Continue(
                ()
            ))
            .is_err()
    );
    let mut c = create();
    assert!(
        c.accept(response(1, 1, &[(2, "b")]), &mut |_| ControlFlow::Break(()))
            .is_err()
    );
    assert!(c.finish(&mut |_| ControlFlow::Continue(())).is_err());
}
