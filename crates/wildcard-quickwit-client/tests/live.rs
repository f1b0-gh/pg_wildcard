// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
//! Run via live.py, which publishes and re-reads a disposable Quickwit index.
#[path = "support/first_page_live.rs"]
mod first_page_live;

use libwildcard::core::{Matcher, View};
use libwildcard::hot::native::{
    Coverage, LeafSearch, PageSizes, ProjectionLimits, ResidentOriginals,
};
use libwildcard::quickwit::{
    Generation, PublishedRow, Split, SplitCatalog, SplitOptions, SplitSkipping, SplitSummary,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::time::Duration;
use tonic::transport::Endpoint;
use wildcard_quickwit_client::{IndexBinding, NativeClient};

#[tokio::test]
#[ignore = "requires pinned Quickwit service; run tests/live.py"]
async fn verified_pages_against_live_searcher() -> Result<(), Box<dyn std::error::Error>> {
    let source = std::fs::read(std::env::var("WC_NATIVE_FIXTURE")?)?;
    let data: Value = serde_json::from_slice(&source)?;
    let meta = &data["meta"];
    let rows: Vec<(i64, String, bool)> = serde_json::from_value(data["originals"].clone())?;
    let generation = Generation {
        snapshot: "live-fixture-1".into(),
        source_digest: Sha256::digest(&source).into(),
        source_field: "message".into(),
        index_uid: meta["index_uid"].as_str().unwrap().into(),
        mapping_uid: meta["index_config"]["doc_mapping"]["doc_mapping_uid"]
            .as_str()
            .unwrap()
            .into(),
    };
    let binding = IndexBinding::from_metadata(&generation, meta)?;
    let sealed = binding.published_splits(
        &data["inventory"],
        rows.iter().filter(|(_, _, covered)| *covered).count() as u64,
    )?;
    assert_eq!(sealed.len(), 3);
    let mut truncated = data["inventory"].clone();
    truncated["splits"].as_array_mut().unwrap().pop();
    assert!(
        binding
            .published_splits(&truncated, rows.len() as u64)
            .is_err()
    );
    let mut splits = Vec::new();
    let mut summaries = Vec::new();
    let mut frequencies = BTreeMap::new();
    let originals: BTreeMap<_, _> = rows.iter().map(|(id, v, _)| (*id, v.as_bytes())).collect();
    for s in data["splits"].as_array().unwrap() {
        let split = Split {
            id: s["id"].as_str().unwrap().into(),
            footer_start: s["start"].as_u64().unwrap(),
            footer_end: s["end"].as_u64().unwrap(),
            documents: s["documents"].as_u64().unwrap(),
            delete_opstamp: 0,
        };
        let stored: Vec<(i64, bool, BTreeSet<String>)> =
            serde_json::from_value(s["published"].clone())?;
        let verified: Vec<_> = stored
            .into_iter()
            .map(|(id, overflow, keys)| {
                for key in &keys {
                    *frequencies.entry(key.clone()).or_default() += 1;
                }
                PublishedRow { id, overflow, keys }
            })
            .collect();
        let expected: Vec<i64> = serde_json::from_value(s["original_ids"].clone())?;
        summaries.push(SplitSummary::audit(
            &generation,
            &split,
            expected.iter().map(|id| (*id, originals[id])),
            &verified,
        )?);
        splits.push(split);
    }
    let catalog = SplitCatalog::admit(generation.clone(), splits, summaries)?;
    let mut resident = ResidentOriginals::from_verified_rows(
        generation,
        rows.iter().map(|(id, v, covered)| {
            (
                *id,
                v.as_bytes(),
                if *covered {
                    Coverage::Indexed
                } else {
                    Coverage::Uncovered
                },
            )
        }),
        ProjectionLimits {
            max_rows: 16_384,
            max_value_bytes: 8 << 20,
        },
    )?;
    let endpoint = Endpoint::from_shared(std::env::var("WC_NATIVE_GRPC")?)?
        .connect_timeout(Duration::from_secs(8));
    let mut client = NativeClient::new(endpoint.connect().await?, binding, Default::default());
    client
        .audit_originals(
            &mut resident,
            &catalog,
            tokio::time::Instant::now() + Duration::from_secs(30),
        )
        .await?;
    let mut results = Vec::new();
    for pattern in ["vpn-*", "*timeout*", "*absent-47yx*", "*"] {
        let exact = Matcher::wildcard(pattern, View::Raw)?;
        let want: Vec<_> = rows
            .iter()
            .filter(|(_, v, _)| exact.is_match(v.as_bytes()))
            .map(|(id, _, _)| *id)
            .collect();
        for skipping in [SplitSkipping::None, SplitSkipping::Intersection] {
            let options = SplitOptions {
                skipping,
                ..Default::default()
            };
            let cursor = LeafSearch::new(
                &resident,
                &catalog,
                pattern,
                &frequencies,
                options,
                PageSizes::new(2, 128)?,
            )?;
            let eligible = cursor.request().map_or(0, |r| r.splits.len());
            let mut ids = Vec::new();
            let start = std::time::Instant::now();
            let mut first = None;
            let bytes_before = client.response_bytes();
            let receipt = client
                .search(
                    cursor,
                    tokio::time::Instant::now() + Duration::from_secs(20),
                    |batch| {
                        ids.extend_from_slice(batch);
                        if first.is_none() && ids.len() >= 8 {
                            first = Some(start.elapsed().as_micros());
                        }
                        ControlFlow::Continue(())
                    },
                )
                .await?;
            assert_eq!(client.response_bytes() > bytes_before, eligible > 0);
            assert_eq!(ids, want);
            if pattern == "vpn-*" {
                assert!(receipt.pages >= 2 && ids.contains(&702) && ids.contains(&215));
            }
            if pattern == "*absent-47yx*" && skipping == SplitSkipping::Intersection {
                assert_eq!(receipt.pages, 0);
            }
            results.push(json!({"pattern":pattern,"skipping":format!("{skipping:?}"),"eligible":eligible,
                "pages":receipt.pages,"matches":ids.len(),"candidates":receipt.candidates,"rechecked":receipt.rechecked,
                "first_us":first,"all_us":start.elapsed().as_micros()}));
        }
    }
    let cursor = LeafSearch::new(
        &resident,
        &catalog,
        "*",
        &frequencies,
        Default::default(),
        PageSizes::new(2, 128)?,
    )?;
    assert!(
        client
            .search(
                cursor,
                tokio::time::Instant::now() + Duration::from_secs(20),
                |_| ControlFlow::Break(())
            )
            .await
            .is_err()
    );
    if let Some(output) = std::env::var_os("WC_NATIVE_OVERLAP_RECEIPT") {
        first_page_live::qualify(
            std::path::Path::new(&output),
            &mut client,
            &resident,
            &catalog,
            &frequencies,
            &rows,
            &[
                ("vpn-*", None),
                ("*timeout*", None),
                ("*absent-47yx*", None),
                ("*", None),
                ("*", libwildcard::quickwit::OccurrenceRange::new(209, 515)),
            ],
        )
        .await?;
    }
    if let Some(output) = std::env::var_os("WC_NATIVE_RECEIPT") {
        std::fs::write(
            output,
            serde_json::to_vec_pretty(
                &json!({"rows":rows.len(),"splits":catalog.splits().len(),"all_streams_exact":true,"interrupted":true,"results":results}),
            )?,
        )?;
    }
    Ok(())
}
