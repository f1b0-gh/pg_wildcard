// SPDX-License-Identifier: Apache-2.0
//! Matched explicit-scope live regression. The driver supplies authenticated originals and publication readback.
#[path = "support/first_page_live.rs"]
mod first_page_live;

use libwildcard::core::{Matcher, View};
use libwildcard::hot::native::{
    Coverage, LeafSearch, PageSizes, ProjectionLimits, ResidentOriginals,
};
use libwildcard::quickwit::{
    Generation, OccurrenceRange, PublishedRow, SplitCatalog, SplitOptions, SplitSkipping,
    SplitSummary,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::time::{Duration, Instant};
use tonic::transport::Endpoint;
use wildcard_quickwit_client::{IndexBinding, NativeClient};

#[tokio::test]
#[ignore = "requires a disposable Quickwit service and the scoped NASA fixture"]
async fn scoped_against_all_splits() -> Result<(), Box<dyn std::error::Error>> {
    let source = std::fs::read(std::env::var("WC_SCOPE_FIXTURE")?)?;
    let data: Value = serde_json::from_slice(&source)?;
    let meta = &data["meta"];
    let rows: Vec<(i64, String, bool)> = serde_json::from_value(data["originals"].clone())?;
    let generation = Generation {
        snapshot: "scope-live".into(),
        source_digest: Sha256::digest(&source).into(),
        source_field: "message".into(),
        index_uid: meta["index_uid"].as_str().unwrap().into(),
        mapping_uid: meta["index_config"]["doc_mapping"]["doc_mapping_uid"]
            .as_str()
            .unwrap()
            .into(),
    };
    let binding = IndexBinding::from_metadata(&generation, meta)?;
    let splits = binding.published_splits(
        &data["inventory"],
        rows.iter().filter(|r| r.2).count() as u64,
    )?;
    let mut summaries = vec![];
    let mut readback_ids = Vec::new();
    let mut freq = BTreeMap::new();
    for split in &splits {
        let partition = data["parts"][&split.id].as_i64().unwrap();
        let original = rows
            .iter()
            .filter(|(id, _, covered)| *covered && (*id - 1) / 1024 == partition)
            .map(|(i, s, _)| (*i, s.as_bytes()));
        let readback: Vec<(i64, bool, BTreeSet<String>)> =
            serde_json::from_value(data["terms"][partition.to_string()].clone())?;
        let published: Vec<_> = readback
            .into_iter()
            .map(|(id, overflow, keys)| {
                readback_ids.push(id);
                for k in &keys {
                    *freq.entry(k.clone()).or_default() += 1;
                }
                PublishedRow { id, overflow, keys }
            })
            .collect();
        summaries.push(SplitSummary::audit(
            &generation,
            split,
            original,
            &published,
        )?);
    }
    let catalog = SplitCatalog::admit(generation.clone(), splits, summaries)?;
    let resident = || {
        ResidentOriginals::from_verified_rows(
            generation.clone(),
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
                max_rows: 16384,
                max_value_bytes: 8 << 20,
            },
        )
    };
    let (mut witnessed, mut unknown) = (resident()?, resident()?);
    let endpoint = Endpoint::from_shared(std::env::var("WC_SCOPE_GRPC")?)?;
    let mut client = NativeClient::new(endpoint.connect().await?, binding, Default::default());
    let future = || tokio::time::Instant::now() + Duration::from_secs(60);
    client
        .audit_originals(&mut witnessed, &catalog, future())
        .await?;
    if let Some(output) = std::env::var_os("WC_SCOPE_FIRST_PAGE_RECEIPT") {
        return first_page_live::qualify(
            std::path::Path::new(&output),
            &mut client,
            &witnessed,
            &catalog,
            &freq,
            &rows,
            &[
                ("net-*", None),
                ("*landing*", None),
                ("*hubble*", None),
                ("*absent-47yx*", None),
                ("*", OccurrenceRange::new(1020, 1040)),
            ],
        )
        .await;
    }
    // Independently audit the stored-document readback in signed order. This arm
    // deliberately discards observed split labels to exercise the conservative plan.
    readback_ids.sort_unstable();
    let mut audit = unknown.audit_coverage(&catalog)?;
    for id in readback_ids {
        audit.published(id)?;
    }
    audit.finish()?;
    let mut samples = vec![];
    for (lo, hi) in [(1, 1536), (4090, 5130)] {
        let scope = OccurrenceRange::new(lo, hi).unwrap();
        for pattern in ["net-*", "*landing*"] {
            let matcher = Matcher::wildcard(pattern, View::Raw)?;
            let expected: Vec<_> = rows
                .iter()
                .filter(|(id, v, _)| scope.contains(*id) && matcher.is_match(v.as_bytes()))
                .map(|r| r.0)
                .collect();
            for warmup_or_round in 0..=8 {
                for arm in 0..2 {
                    let narrowed = (warmup_or_round + arm) % 2 == 0;
                    let bytes = client.response_bytes();
                    let t = Instant::now();
                    let cursor = LeafSearch::new_scoped(
                        if narrowed { &witnessed } else { &unknown },
                        &catalog,
                        pattern,
                        &freq,
                        SplitOptions {
                            skipping: SplitSkipping::None,
                            ..Default::default()
                        },
                        PageSizes::default(),
                        scope,
                    )?;
                    let eligible = cursor.request().map_or(0, |r| r.splits.len());
                    let mut out = vec![];
                    let mut first = None;
                    let receipt = client
                        .search(cursor, future(), |v| {
                            out.extend_from_slice(v);
                            if first.is_none() && out.len() >= 8 {
                                first = Some(t.elapsed().as_micros());
                            }
                            ControlFlow::Continue(())
                        })
                        .await?;
                    let all = t.elapsed().as_micros();
                    assert_eq!(out, expected);
                    assert_eq!(
                        eligible,
                        if narrowed {
                            ((hi - 1) / 1024 - (lo - 1) / 1024 + 1) as usize
                        } else {
                            catalog.splits().len()
                        }
                    );
                    if warmup_or_round > 0 {
                        samples.push(json!({"range":[lo,hi],"pattern":pattern,"witnessed_bounds":narrowed,"round":warmup_or_round,"first_us":first,"all_us":all,"response_bytes":client.response_bytes()-bytes,"pages":receipt.pages,"candidates":receipt.candidates,"rechecked":receipt.rechecked,"matches":out.len(),"splits":eligible}));
                    }
                }
            }
        }
    }
    std::fs::write(
        std::env::var("WC_SCOPE_RECEIPT")?,
        serde_json::to_vec_pretty(
            &json!({"scope":"matched complete libwildcard native search over identical resident originals, gRPC 0.9.1; alternating in each block","rows":rows.len(),"covered":catalog.documents(),"splits":catalog.splits().len(),"all_exact":true,"samples":samples}),
        )?,
    )?;
    Ok(())
}
