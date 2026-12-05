// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
#![cfg(feature = "quickwit")]

use libwildcard::hot::native::{Coverage, ProjectionLimits, ResidentOriginals};
use libwildcard::quickwit::Generation;

fn generation() -> Generation {
    Generation {
        snapshot: "s1".into(),
        source_digest: [7; 32],
        source_field: "message".into(),
        index_uid: "index:1".into(),
        mapping_uid: "mapping".into(),
    }
}

#[test]
fn resident_projection_checks_signed_locators_and_limits() {
    let limits = ProjectionLimits {
        max_rows: 3,
        max_value_bytes: 20,
    };
    let rows = [
        (-8, b"timeout".as_slice(), Coverage::Indexed),
        (4, b"timeout".as_slice(), Coverage::Uncovered),
        (10, b"ok".as_slice(), Coverage::Indexed),
    ];
    let originals = ResidentOriginals::from_verified_rows(generation(), rows, limits).unwrap();
    assert_eq!(originals.get(4), Some(b"timeout".as_slice()));
    assert_eq!(originals.get(9), None);
    assert_eq!(originals.uncovered_ids(), &[4]);
    assert_eq!(originals.indexed_rows(), 2);
    assert!(
        ResidentOriginals::from_verified_rows(generation(), [rows[1], rows[0]], limits).is_err()
    );
    assert!(
        ResidentOriginals::from_verified_rows(generation(), [rows[0], rows[0]], limits).is_err()
    );
    let bytes = ProjectionLimits {
        max_value_bytes: 5,
        ..limits
    };
    assert!(ResidentOriginals::from_verified_rows(generation(), rows, bytes).is_err());
    let too_few = ProjectionLimits {
        max_rows: 2,
        ..limits
    };
    assert!(ResidentOriginals::from_verified_rows(generation(), rows, too_few).is_err());
}

#[test]
fn calibrated_routing_can_widen_to_the_complete_original_scan() {
    use libwildcard::hot::native::{CandidateCutoff, SearchRoute};
    let cutoff = CandidateCutoff::basis_points(2508).unwrap();
    assert_eq!(cutoff.choose(2508, 10_000), SearchRoute::Quickwit);
    assert_eq!(cutoff.choose(2509, 10_000), SearchRoute::Originals);
    assert_eq!(cutoff.choose(u64::MAX, u64::MAX), SearchRoute::Originals);
    assert!(CandidateCutoff::basis_points(10_001).is_err());
}
