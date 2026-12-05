// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
use libwildcard::hot::native::{
    Coverage, LeafHit, LeafRequest, ProjectionLimits, ResidentOriginals, RoutedSearch,
};
use libwildcard::quickwit::{Generation, Split, SplitCatalog};
use serde_json::json;
use std::cell::Cell;
use std::future::Future;
use std::ops::ControlFlow;
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use tokio::time::Instant;
use tonic::transport::Endpoint;
use wildcard_quickwit_client::{Error, IndexBinding, NativeClient};

fn generation() -> Generation {
    Generation {
        snapshot: "s1".into(),
        source_digest: [1; 32],
        source_field: "raw".into(),
        index_uid: "logs:01".into(),
        mapping_uid: "m".into(),
    }
}

fn client() -> NativeClient {
    let metadata = json!({"index_uid":"logs:01","index_config":{"index_id":"logs","index_uri":"s3://logs/1",
        "doc_mapping":{"doc_mapping_uid":"m","field_mappings":[{"name":"occurrence_id","type":"i64","fast":true},
        {"name":"overflow","type":"bool"},{"name":"keys","type":"array<text>","tokenizer":"raw"}]}}});
    NativeClient::new(
        Endpoint::from_static("http://127.0.0.1:1").connect_lazy(),
        IndexBinding::from_metadata(&generation(), &metadata).unwrap(),
        Default::default(),
    )
}

fn source(g: Generation, rows: usize) -> (ResidentOriginals, SplitCatalog) {
    let projection = ResidentOriginals::from_verified_rows(
        g.clone(),
        (0..rows).map(|id| (id as i64, b"vpn", Coverage::Uncovered)),
        ProjectionLimits {
            max_rows: rows,
            max_value_bytes: rows * 3,
        },
    )
    .unwrap();
    (projection, SplitCatalog::admit(g, vec![], []).unwrap())
}

#[tokio::test]
async fn source_branch_checks_the_clients_generation_before_delivering_rows() {
    let mut other = generation();
    other.source_digest = [9; 32];
    let (src, cat) = source(other, 1);
    let route = RoutedSearch::plan(&src, &cat, "*", None, Default::default()).unwrap();
    assert!(matches!(
        client()
            .search_routed(route, Instant::now() + Duration::from_secs(5), |_| panic!(
                "out of scope"
            ))
            .await,
        Err(Error::Binding)
    ));
}

#[tokio::test]
async fn final_callback_cannot_outlive_the_deadline_on_an_empty_inventory() {
    let (mut src, cat) = source(generation(), 1);
    let mut client = client();
    let deadline = Instant::now() + Duration::from_secs(5);
    client
        .audit_originals(&mut src, &cat, deadline)
        .await
        .unwrap();
    let route = RoutedSearch::plan(&src, &cat, "*", None, Default::default()).unwrap();
    assert!(matches!(route, RoutedSearch::Quickwit(_)));
    let deadline = Instant::now() + Duration::from_millis(50);
    let result = client
        .search_routed(route, deadline, |hits| {
            assert_eq!(hits, [0]);
            std::thread::sleep(
                deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(2),
            );
            ControlFlow::Continue(())
        })
        .await;
    assert!(matches!(result, Err(Error::Deadline)));
}

#[tokio::test]
async fn dropping_a_partially_polled_source_scan_stops_delivery() {
    let (src, cat) = source(generation(), 1000);
    let route = RoutedSearch::plan(&src, &cat, "*", None, Default::default()).unwrap();
    assert!(matches!(route, RoutedSearch::Originals(_)));
    let mut client = client();
    let seen = Cell::new(0);
    let mut search =
        Box::pin(
            client.search_routed(route, Instant::now() + Duration::from_secs(5), |hits| {
                seen.set(seen.get() + hits.len());
                ControlFlow::Continue(())
            }),
        );
    assert!(matches!(
        search
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop())),
        Poll::Pending
    ));
    drop(search);
    assert!((1..=128).contains(&seen.get()));
}

#[tokio::test]
async fn reject_foreign_and_oversized_continuations_before_connecting() {
    let g = generation();
    let s = Split {
        id: "one".into(),
        documents: 100,
        footer_start: 1,
        footer_end: 2,
        delete_opstamp: 0,
    };
    for split_id in ["two".into(), "a".repeat(256)] {
        let after = LeafHit {
            id: 42,
            split_id,
            segment: 0,
            document: 0,
        };
        let req = LeafRequest {
            generation: &g,
            splits: &[&s],
            query: &json!({"type":"match_all"}),
            after: Some(&after),
            limit: 8,
        };
        assert!(matches!(
            client()
                .fetch_page(req, Instant::now() + Duration::from_secs(5))
                .await,
            Err(Error::Binding)
        ));
    }
}
