// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
use libwildcard::core::{Matcher, View};
use libwildcard::hot::native::{LeafSearch, PageSizes, ResidentOriginals};
use libwildcard::quickwit::{OccurrenceRange, SplitCatalog, SplitOptions};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::ops::ControlFlow;
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;
use wildcard_quickwit_client::{Error, FirstPagePolicy, NativeClient};

pub(super) async fn qualify(
    output: &Path,
    client: &mut NativeClient,
    source: &ResidentOriginals,
    catalog: &SplitCatalog,
    frequencies: &BTreeMap<String, u64>,
    rows: &[(i64, String, bool)],
    workloads: &[(&str, Option<OccurrenceRange>)],
) -> Result<(), Box<dyn std::error::Error>> {
    let sizes = PageSizes::new(128, 4096)?;
    let mut samples = Vec::new();
    for block in 0..13 {
        for index in 0..workloads.len() {
            let (pattern, scope) = workloads[(block + index) % workloads.len()];
            let exact = Matcher::wildcard(pattern, View::Raw)?;
            let want: Vec<_> = rows
                .iter()
                .filter(|(id, v, _)| {
                    scope.is_none_or(|r| r.contains(*id)) && exact.is_match(v.as_bytes())
                })
                .map(|r| r.0)
                .collect();
            let mut checksum = Sha256::new();
            for id in &want {
                checksum.update(id.to_be_bytes());
            }
            let mut hex = String::with_capacity(64);
            for byte in checksum.finalize() {
                write!(hex, "{byte:02x}")?;
            }
            for arm in 0..2 {
                let policy = if (arm + block + index).is_multiple_of(2) {
                    FirstPagePolicy::RemoteOnly
                } else {
                    FirstPagePolicy::Overlap
                };
                client.set_first_page_policy(policy);
                let mut ids = Vec::new();
                let mut first = None;
                let before = client.response_bytes();
                let start = Instant::now();
                let mut visit = |hits: &[i64]| {
                    ids.extend_from_slice(hits);
                    if first.is_none() && ids.len() >= 8 {
                        first = Some(start.elapsed().as_micros());
                    }
                    ControlFlow::Continue(())
                };
                let cursor = match scope {
                    None => LeafSearch::new(
                        source,
                        catalog,
                        pattern,
                        frequencies,
                        SplitOptions::default(),
                        sizes,
                    )?,
                    Some(r) => LeafSearch::new_scoped(
                        source,
                        catalog,
                        pattern,
                        frequencies,
                        SplitOptions::default(),
                        sizes,
                        r,
                    )?,
                };
                let done = client
                    .search(cursor, start + Duration::from_secs(30), &mut visit)
                    .await?;
                let all = start.elapsed().as_micros();
                assert_eq!(ids, want);
                assert_eq!(done.matches as usize, want.len());
                samples.push(json!({"block":block,"warmup":block==0,"pattern":pattern,"scope":scope.map(|r|[r.first(),r.last()]),
                    "policy":format!("{policy:?}"),"sha256_signed_be_ids":hex,"first_eight_ids":want.get(..8),"first_eight_us":first,"complete_us":all,"matches":done.matches,"pages":done.pages,
                    "rechecked":done.rechecked,"candidates":done.candidates,"response_bytes":client.response_bytes()-before}));
            }
        }
    }
    client.set_first_page_policy(FirstPagePolicy::Overlap);
    let make = || LeafSearch::new(source, catalog, "*", frequencies, Default::default(), sizes);
    let before = client.response_bytes();
    let mut early = Vec::new();
    let stop = client
        .search(make()?, Instant::now() + Duration::from_secs(30), |hits| {
            early.extend_from_slice(hits);
            ControlFlow::Break(())
        })
        .await;
    assert!(matches!(
        stop,
        Err(Error::Search(
            libwildcard::hot::native::SearchError::Cancelled
        ))
    ));
    assert_eq!(early, rows[..8].iter().map(|r| r.0).collect::<Vec<_>>());
    let cancel_response_bytes = client.response_bytes() - before;
    let deadline = Instant::now() + Duration::from_millis(100);
    let stopped = client
        .search(make()?, deadline, |_| {
            std::thread::sleep(
                deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(1),
            );
            ControlFlow::Continue(())
        })
        .await;
    assert!(matches!(stopped, Err(Error::Deadline)));
    std::fs::write(
        output,
        serde_json::to_vec_pretty(
            &json!({"rows":rows.len(),"physical_splits":catalog.splits().len(),
        "candidate_pages":[128,4096],"source":"authenticated resident originals","gaps":source.uncovered_ids().len(),
        "cancel_no_receipt":true,"cancel_response_bytes":cancel_response_bytes,"cancel_first_ids":early,
        "deadline_no_receipt":true,"all_complete_exact_in_order":true,"samples":samples}),
        )?,
    )?;
    Ok(())
}
