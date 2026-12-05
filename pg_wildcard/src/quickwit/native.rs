// SPDX-License-Identifier: Apache-2.0
//! Opt-in, version-pinned Quickwit 0.9.1 LeafSearch over the publisher's splits.

use super::{
    Config, projection,
    transport::{Progress, Remote, Result},
};
use libwildcard::{
    hot::native::{LeafHit, LeafPage, LeafRequest},
    quickwit::{Generation, Split},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tonic::metadata::{MetadataMap, MetadataValue};
use wildcard_quickwit_client::{IndexBinding, NativeClient};

/// Hash all originals, including local coverage holes, under the seal's table
/// lock. Length-prefix each value to bind its exact byte representation.
fn source_digest(name: &str) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"pg_wildcard/original/v1\0");
    digest.update((name.len() as u64).to_be_bytes());
    digest.update(name.as_bytes());
    let mut after = None::<i64>;
    loop {
        let rows = projection::read(
            c"SELECT occurrence_id,message FROM wildcard_qw.original WHERE generation=$1
            AND occurrence_id>=COALESCE($2::bigint,'-9223372036854775808'::bigint)
            AND ($2 IS NULL OR occurrence_id>$2) ORDER BY occurrence_id LIMIT 128",
            &[name.into(), after.into()],
            128,
        );
        let done = rows.len() < 128;
        for (id, msg) in rows {
            digest.update(id.to_be_bytes());
            digest.update((msg.len() as u64).to_be_bytes());
            digest.update(msg.as_bytes());
            after = Some(id);
        }
        if done {
            break;
        }
    }
    digest.finalize().into()
}

fn generation(cfg: &Config, binding: &Value, digest: [u8; 32]) -> Result<Generation> {
    Ok(Generation {
        snapshot: cfg.generation.clone(),
        source_digest: digest,
        source_field: "message".into(),
        index_uid: binding["index_uid"]
            .as_str()
            .ok_or("missing native index UID")?
            .into(),
        mapping_uid: binding["mapping"]
            .as_str()
            .ok_or("missing native mapping UID")?
            .into(),
    })
}

pub(super) fn seal(
    cfg: &Config,
    remote: &Remote,
    binding: &Value,
    index: &Value,
    inventory: &Value,
) -> Result<Value> {
    remote.check_leaf_version()?;
    let grpc = cfg.grpc_url.as_deref().ok_or("missing grpc_url")?;
    remote.channel(grpc, cfg.grpc_token.is_some())?;
    let config = &index["index_config"];
    let uri = reqwest::Url::parse(
        config["index_uri"]
            .as_str()
            .ok_or("missing native storage URI")?,
    )
    .map_err(|_| "invalid native storage URI")?;
    if !uri.username().is_empty()
        || uri.password().is_some()
        || uri.query().is_some()
        || uri.fragment().is_some()
    {
        return Err("native storage URI contains credentials or query parameters");
    }
    let metadata = json!({"index_uid":index["index_uid"],"index_config":{
        "index_id":config["index_id"],"index_uri":config["index_uri"],"doc_mapping":config["doc_mapping"]}});
    let digest = source_digest(&cfg.generation);
    let pinned = IndexBinding::from_metadata(&generation(cfg, binding, digest)?, &metadata)
        .map_err(|_| "invalid native mapper")?;
    let docs = binding["documents"]
        .as_u64()
        .ok_or("missing native document count")?;
    let splits = pinned
        .published_splits(inventory, docs)
        .map_err(|_| "invalid native split inventory")?;
    let entries: Vec<_> = splits
        .iter()
        .map(|split| {
            json!({
                "split_id":split.id,
                "index_uid":binding["index_uid"],
                "doc_mapping_uid":binding["mapping"],
                "num_docs":split.documents,
                "split_state":"Published",
                "delete_opstamp":split.delete_opstamp,
                "footer_offsets":{"start":split.footer_start,"end":split.footer_end}
            })
        })
        .collect();
    Ok(json!({
        "grpc_url":grpc,
        "source_digest":digest,
        "metadata":metadata,
        "inventory":{"offset":0,"size":entries.len(),"splits":entries}
    }))
}

pub(super) struct Leaf {
    client: NativeClient,
    pub(super) generation: Generation,
    pub(super) splits: Vec<Split>,
    selected: Option<Vec<Split>>,
    expected: Option<(Value, u64)>,
    pub(super) certified: usize,
    after: Option<LeafHit>,
    storage_uri: String,
}

impl Leaf {
    pub fn open(cfg: &Config, remote: &Remote, manifest: &Value) -> Result<Self> {
        let binding = super::audit::binding(manifest);
        let pinned = &manifest["native"];
        let grpc = cfg.grpc_url.as_deref().ok_or("missing grpc_url")?;
        if pinned["grpc_url"] != grpc
            || binding["endpoint"] != remote.endpoint()
            || pinned["metadata"]["index_config"]["index_id"] != cfg.index
        {
            return Err("unbound LeafSearch endpoint or generation; republish coverage");
        }
        remote.check_leaf_version()?;
        let digest = serde_json::from_value(pinned["source_digest"].clone())
            .map_err(|_| "missing sealed source digest")?;
        let generation = generation(cfg, binding, digest)?;
        let metadata = IndexBinding::from_metadata(&generation, &pinned["metadata"])
            .map_err(|_| "invalid sealed native mapper")?;
        let mut splits = metadata
            .published_splits(
                &pinned["inventory"],
                binding["documents"]
                    .as_u64()
                    .ok_or("missing native count")?,
            )
            .map_err(|_| "invalid sealed native splits")?;
        splits.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        let channel = remote.channel(grpc, cfg.grpc_token.is_some())?;
        let mut headers = MetadataMap::new();
        if let Some(bearer) = &cfg.grpc_token {
            let mut auth = MetadataValue::try_from(format!("Bearer {bearer}"))
                .map_err(|_| "invalid LeafSearch credential")?;
            auth.set_sensitive(true);
            headers.insert("authorization", auth);
        }
        Ok(Self {
            client: NativeClient::new(channel, metadata, headers),
            generation,
            splits,
            selected: None,
            expected: None,
            certified: 0,
            after: None,
            storage_uri: pinned["metadata"]["index_config"]["index_uri"]
                .as_str()
                .ok_or("missing native index URI")?
                .to_owned(),
        })
    }

    pub fn confirm(&self, remote: &Remote, expected: &Value) -> Result<()> {
        let (live, index, inventory) = remote.details()?;
        if live != *expected || index["index_config"]["index_uri"] != self.storage_uri {
            return Err("remote generation changed while scanning");
        }
        let binding = IndexBinding::from_metadata(&self.generation, &index)
            .map_err(|_| "native mapper changed while scanning")?;
        let mut current = binding
            .published_splits(
                &inventory,
                expected["documents"]
                    .as_u64()
                    .ok_or("missing native document count")?,
            )
            .map_err(|_| "native inventory changed while scanning")?;
        current.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        if current != self.splits {
            return Err("native split footers changed while scanning");
        }
        Ok(())
    }

    pub fn select(
        &mut self,
        manifest: &super::manifest::Manifest,
        pattern: &str,
        scope: super::Scope,
    ) -> Result<()> {
        if manifest.catalog.get().is_none() {
            let admitted = super::publication::admit(self, &manifest.data["native"])?;
            let _ = manifest.catalog.set(admitted);
        }
        let catalog = manifest
            .catalog
            .get()
            .ok_or("missing admitted split catalog")?;
        let plan = if scope == super::Scope::FULL {
            catalog.select(pattern.as_bytes(), &Default::default(), Default::default())
        } else {
            let bounds = manifest.ranges.get_or_init(|| {
                super::ranges::admit(
                    &self.generation,
                    &self.splits,
                    &manifest.data["native"]["id_ranges"],
                )
            });
            let scope = libwildcard::quickwit::OccurrenceRange::new(scope.lo, scope.hi)
                .ok_or("invalid native ID range")?;
            catalog.select_scoped(
                pattern.as_bytes(),
                &Default::default(),
                Default::default(),
                scope,
                |s| bounds.get(&s.id).copied(),
            )
        }
        .map_err(|_| "invalid split pattern")?;
        // The global row-level audit can justify a narrower predicate on
        // uncertified splits. A count proof applies only to its own predicate.
        self.expected = plan
            .expected_remote_hits
            .map(|total| (plan.leaf_query, total));
        self.certified = catalog.certified_splits();
        self.selected = Some(plan.splits.into_iter().cloned().collect());
        Ok(())
    }

    pub fn selected(&self) -> usize {
        self.selected.as_ref().map_or(self.splits.len(), Vec::len)
    }

    pub fn fetch(
        &mut self,
        remote: &Remote,
        query: &Value,
        limit: usize,
    ) -> Result<(LeafPage, u64)> {
        let splits: Vec<_> = self
            .selected
            .as_ref()
            .unwrap_or(&self.splits)
            .iter()
            .collect();
        let request = LeafRequest {
            generation: &self.generation,
            splits: &splits,
            query,
            after: self.after.as_ref(),
            limit,
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        let previous = self.client.response_bytes();
        let page = remote
            .wait(self.client.fetch_page(request, deadline))
            .map_err(|_| "incomplete, invalid or unavailable LeafSearch page")?;
        if let Some(last) = page.hits.last() {
            self.after = Some(last.clone());
        }
        Ok((page, self.client.response_bytes().saturating_sub(previous)))
    }

    pub fn page(
        &mut self,
        remote: &Remote,
        query: &Value,
        limit: usize,
        progress: &mut Progress,
    ) -> Result<(Vec<i64>, u64)> {
        if self.selected() == 0 {
            progress.total = Some(0);
            return Ok((Vec::new(), 0));
        }
        let (page, bytes) = self.fetch(remote, query, limit)?;
        let received = progress
            .received
            .checked_add(page.hits.len() as u64)
            .ok_or("invalid LeafSearch candidate count")?;
        if self
            .expected
            .as_ref()
            .is_some_and(|(proved, n)| proved == query && *n != page.total)
            || progress.total.is_some_and(|n| n != page.total)
            || received > page.total
            || (page.hits.is_empty() && received != page.total)
        {
            return Err("inconsistent native continuation");
        }
        let ids = page.hits.iter().map(|h| h.id).collect();
        progress.last = self.after.as_ref().map(|h| h.id);
        progress.total = Some(page.total);
        progress.received = received;
        Ok((ids, bytes))
    }
}
