// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
use libwildcard::hot::native::{
    Coverage, LeafSearch, PageSizes, ProjectionLimits, ResidentOriginals,
};
use libwildcard::quickwit::{Generation, OccurrenceRange, Split, SplitCatalog};
use std::collections::BTreeMap;

fn publication(rows: &[(i64, Vec<u8>, Coverage)]) -> (ResidentOriginals, SplitCatalog) {
    let gen_id = Generation {
        snapshot: "first-page".into(),
        source_digest: [8; 32],
        source_field: "raw".into(),
        index_uid: "test:1".into(),
        mapping_uid: "m".into(),
    };
    let covered = rows.iter().filter(|r| r.2 == Coverage::Indexed);
    let split = Split {
        id: "s".into(),
        footer_start: 4,
        footer_end: 9,
        documents: covered.clone().count() as u64,
        delete_opstamp: 0,
    };
    let catalog = SplitCatalog::admit(gen_id.clone(), vec![split], []).unwrap();
    let mut source = ResidentOriginals::from_verified_rows(
        gen_id,
        rows.iter().map(|(id, v, c)| (*id, v, *c)),
        ProjectionLimits {
            max_rows: rows.len(),
            max_value_bytes: rows.iter().map(|r| r.1.len()).sum(),
        },
    )
    .unwrap();
    let mut audit = source.audit_coverage(&catalog).unwrap();
    for row in covered {
        audit.published_in("s", row.0).unwrap();
    }
    audit.finish().unwrap();
    (source, catalog)
}

#[tokio::test]
async fn respects_signed_source_bounds_gaps_binary_overflow_and_fewer_than_eight() {
    let mut rows: Vec<_> = (0..32)
        .map(|pos| {
            let mut bytes = vec![0xff, 0, b'x'];
            let id = i64::MIN + pos;
            if pos == 11 {
                bytes.extend(vec![b'x'; 512]);
            }
            (
                id,
                bytes,
                if pos % 3 == 0 {
                    Coverage::Uncovered
                } else {
                    Coverage::Indexed
                },
            )
        })
        .collect();
    rows.push((i64::MAX, b"x".to_vec(), Coverage::Indexed));
    let (source, catalog) = publication(&rows);
    let cursor = |scope| {
        LeafSearch::new_scoped(
            &source,
            &catalog,
            "*x*",
            &BTreeMap::new(),
            Default::default(),
            PageSizes::default(),
            scope,
        )
        .unwrap()
    };
    let start = i64::MIN + 8;
    let c = cursor(OccurrenceRange::new(start, i64::MAX).unwrap());
    assert_eq!(
        c.probe_first_eight(tokio::task::yield_now).await,
        Some(std::array::from_fn(|i| start + i as i64))
    );
    let short = cursor(OccurrenceRange::new(i64::MAX, i64::MAX).unwrap());
    assert_eq!(short.probe_first_eight(tokio::task::yield_now).await, None);
}

#[tokio::test]
async fn row_and_byte_caps_abandon_speculation_without_claiming_a_short_page() {
    let rows: Vec<_> = (0..4104)
        .map(|i| {
            (
                i,
                if i < 4096 {
                    b"-".to_vec()
                } else {
                    b"x".to_vec()
                },
                Coverage::Indexed,
            )
        })
        .collect();
    let (source, catalog) = publication(&rows);
    let cursor = LeafSearch::new(
        &source,
        &catalog,
        "x",
        &BTreeMap::new(),
        Default::default(),
        PageSizes::default(),
    )
    .unwrap();
    assert_eq!(cursor.probe_first_eight(tokio::task::yield_now).await, None);
    for lengths in [vec![70_000; 8], vec![65_536; 72]] {
        let k = lengths.len();
        let rows: Vec<_> = lengths
            .into_iter()
            .enumerate()
            .map(|(i, n)| {
                (
                    i as i64,
                    vec![if i < k - 8 { b'-' } else { b'x' }; n],
                    Coverage::Indexed,
                )
            })
            .collect();
        let (source, catalog) = publication(&rows);
        let cursor = LeafSearch::new(
            &source,
            &catalog,
            "*x*",
            &BTreeMap::new(),
            Default::default(),
            PageSizes::default(),
        )
        .unwrap();
        assert_eq!(cursor.probe_first_eight(tokio::task::yield_now).await, None);
    }
}
