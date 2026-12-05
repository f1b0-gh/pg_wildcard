// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
mod admission;
mod bounded_json;
mod codec;
mod overlap;
pub use overlap::FirstPagePolicy;
mod wire;

use http::uri::PathAndQuery;
use libwildcard::hot::native::{
    CompleteSearch, LeafHit, LeafPage, LeafRequest, LeafSearch, RoutedSearch, SearchError,
};
use libwildcard::quickwit::{Generation, Split};
use serde_json::Value;
use std::collections::BTreeSet;
use std::ops::ControlFlow;
use thiserror::Error;
use tokio::time::{Instant, timeout_at};
use tonic::{Request, client::Grpc, metadata::MetadataMap, transport::Channel};
use wire::{Hit, Number, SortValue};

const MESSAGE_BYTES: usize = 4 << 20;
const METHOD: &str = "/quickwit.search.SearchService/LeafSearch";

#[derive(Debug, Error)]
pub enum Error {
    #[error("incompatible or unbound Quickwit index metadata")]
    Binding,
    #[error("native request or response exceeds the configured bound")]
    Size,
    #[error("expected exactly one signed occurrence ID sort field")]
    Sort,
    #[error("the exhaustive stream differs from the provisional first page")]
    EarlyWitness,
    #[error("search deadline elapsed")]
    Deadline,
    #[error(transparent)]
    Transport(#[from] tonic::transport::Error),
    #[error(transparent)]
    Rpc(Box<tonic::Status>),
    #[error(transparent)]
    Search(#[from] SearchError),
}

/// Construct from authenticated index metadata obtained when sealing the generation.
#[derive(Clone, Debug)]
pub struct IndexBinding {
    generation: Generation,
    name: String,
    uri: String,
    mapper: String,
}

impl IndexBinding {
    pub fn from_metadata(generation: &Generation, metadata: &Value) -> Result<Self, Error> {
        let config = &metadata["index_config"];
        let map = &config["doc_mapping"];
        let mapper = bounded_json::encode(map, MESSAGE_BYTES / 4)?;
        let fields = map["field_mappings"].as_array().ok_or(Error::Binding)?;
        let name = config["index_id"].as_str().ok_or(Error::Binding)?;
        let uri = config["index_uri"].as_str().ok_or(Error::Binding)?;
        let field = |key| {
            fields
                .iter()
                .find(|f| f["name"].as_str() == Some(key))
                .ok_or(Error::Binding)
        };
        let id = field("occurrence_id")?;
        let keys = field("keys")?;
        let overflow = field("overflow")?;
        if metadata["index_uid"].as_str() != Some(&generation.index_uid)
            || generation.index_uid.split_once(':').map(|(index, _)| index) != Some(name)
            || map["doc_mapping_uid"].as_str() != Some(&generation.mapping_uid)
            || uri.is_empty()
            || uri.len() > 8192
            || name.is_empty()
            || name.len() > 255
            || id["type"] != "i64"
            || id["fast"] != true
            || keys["type"] != "array<text>"
            || keys["tokenizer"] != "raw"
            || keys["indexed"] == false
            || overflow["type"] != "bool"
            || overflow["indexed"] == false
            || map["tokenizers"]
                .as_array()
                .is_some_and(|ts| ts.iter().any(|t| t["name"] == "raw"))
        {
            return Err(Error::Binding);
        }
        Ok(Self {
            generation: generation.clone(),
            name: name.into(),
            uri: uri.into(),
            mapper,
        })
    }

    /// Decode the complete Published inventory. Request offset zero and limit 4097,
    /// then compare its row count against the independently sealed coverage.
    pub fn published_splits(
        &self,
        inventory: &Value,
        expected_documents: u64,
    ) -> Result<Vec<Split>, Error> {
        let entries = inventory["splits"].as_array().ok_or(Error::Binding)?;
        if inventory["offset"].as_u64() != Some(0)
            || entries.len() > 4096
            || inventory["size"].as_u64() != Some(entries.len() as u64)
        {
            return Err(Error::Binding);
        }
        let mut names = BTreeSet::new();
        let mut docs = 0u64;
        let mut splits = Vec::with_capacity(entries.len());
        for entry in entries {
            let id = entry["split_id"].as_str().ok_or(Error::Binding)?;
            let footer = &entry["footer_offsets"];
            let start = footer["start"].as_u64().ok_or(Error::Binding)?;
            let end = footer["end"].as_u64().ok_or(Error::Binding)?;
            if entry["split_state"] != "Published"
                || entry["index_uid"] != self.generation.index_uid
                || entry["doc_mapping_uid"] != self.generation.mapping_uid
                || entry["delete_opstamp"].as_u64() != Some(0)
                || start >= end
                || id.is_empty()
                || id.len() > 255
                || !names.insert(id)
            {
                return Err(Error::Binding);
            }
            let documents = entry["num_docs"].as_u64().ok_or(Error::Binding)?;
            docs = docs.checked_add(documents).ok_or(Error::Binding)?;
            splits.push(Split {
                id: id.into(),
                footer_start: start,
                footer_end: end,
                documents,
                delete_opstamp: 0,
            });
        }
        if docs != expected_documents {
            return Err(Error::Binding);
        }
        Ok(splits)
    }
}

/// A reusable gRPC channel and the publisher-pinned native mapping for one generation.
/// Build the channel in the consuming service with its required TLS and authentication.
pub struct NativeClient {
    grpc: Grpc<Channel>,
    binding: IndexBinding,
    metadata: MetadataMap,
    response_bytes: u64,
    first_page_policy: FirstPagePolicy,
}

impl NativeClient {
    pub fn new(channel: Channel, binding: IndexBinding, metadata: MetadataMap) -> Self {
        Self {
            grpc: Grpc::new(channel)
                .max_decoding_message_size(MESSAGE_BYTES)
                .max_encoding_message_size(MESSAGE_BYTES),
            binding,
            metadata,
            response_bytes: 0,
            first_page_policy: FirstPagePolicy::default(),
        }
    }

    /// Complete decoded gRPC protobuf body bytes received on this client, excluding framing.
    pub fn response_bytes(&self) -> u64 {
        self.response_bytes
    }

    /// Execute the calibrated branch selected by the facade. The original branch scans
    /// the already admitted source without a network request.
    pub async fn search_routed(
        &mut self,
        plan: RoutedSearch<'_>,
        deadline: Instant,
        mut visit: impl FnMut(&[i64]) -> ControlFlow<()>,
    ) -> Result<CompleteSearch, Error> {
        match plan {
            RoutedSearch::Quickwit(search) => self.search(*search, deadline, visit).await,
            RoutedSearch::Originals(scan) => {
                if scan.generation() != &self.binding.generation {
                    return Err(Error::Binding);
                }
                let done = scan
                    .run_cooperatively(
                        &mut |hits| deliver(deadline, &mut visit, hits),
                        tokio::task::yield_now,
                    )
                    .await
                    .map_err(|e| deadline_error(e, deadline))?;
                ensure_time(deadline)?;
                Ok(done)
            }
        }
    }

    /// Drive every candidate page for the pinned generation. The deadline covers the
    /// entire operation. The visitor can interrupt between bounded verification batches.
    pub async fn search(
        &mut self,
        search: LeafSearch<'_>,
        deadline: Instant,
        visit: impl FnMut(&[i64]) -> ControlFlow<()>,
    ) -> Result<CompleteSearch, Error> {
        if search.generation() != &self.binding.generation {
            return Err(Error::Binding);
        }
        ensure_time(deadline)?;
        if self.first_page_policy == FirstPagePolicy::Overlap && search.request().is_some() {
            return self.search_overlapping(search, deadline, visit).await;
        }
        self.exhaust(search, None, deadline, visit).await
    }

    async fn exhaust(
        &mut self,
        mut search: LeafSearch<'_>,
        first: Option<LeafPage>,
        deadline: Instant,
        mut visit: impl FnMut(&[i64]) -> ControlFlow<()>,
    ) -> Result<CompleteSearch, Error> {
        let mut bounded_visit = |hits: &[i64]| deliver(deadline, &mut visit, hits);
        if let Some(page) = first {
            search
                .accept(page, &mut bounded_visit)
                .map_err(|e| deadline_error(e, deadline))?;
        }
        while let Some(request) = search.request() {
            let page = self.fetch_page(request, deadline).await?;
            search
                .accept(page, &mut bounded_visit)
                .map_err(|e| deadline_error(e, deadline))?;
        }
        let done = search
            .finish(&mut bounded_visit)
            .map_err(|e| deadline_error(e, deadline))?;
        ensure_time(deadline)?;
        Ok(done)
    }

    /// Execute a single bounded page. Callers driving their own SQL cursor must also
    /// verify the exact total across pages, exhaust the stream and include uncovered originals.
    pub async fn fetch_page(
        &mut self,
        r: LeafRequest<'_>,
        deadline: Instant,
    ) -> Result<LeafPage, Error> {
        if r.limit == 0 || r.limit > 4096 || r.splits.is_empty() || r.splits.len() > 4096 {
            return Err(Error::Size);
        }
        let mut included = BTreeSet::new();
        let mut documents = 0u64;
        for split in r.splits {
            if split.id.is_empty()
                || split.id.len() > 255
                || !included.insert(split.id.as_str())
                || split.footer_start >= split.footer_end
                || split.delete_opstamp != 0
            {
                return Err(Error::Binding);
            }
            documents = documents
                .checked_add(split.documents)
                .ok_or(Error::Binding)?;
        }
        if r.after.is_some_and(|hit| {
            hit.split_id.len() > 255 || !included.contains(hit.split_id.as_str())
        }) {
            return Err(Error::Binding);
        }
        let limit = r.limit;
        let match_all = r.query["type"] == "match_all";
        let mut last = r.after.map(|h| h.id);
        let page = timeout_at(deadline, self.fetch(r, deadline))
            .await
            .map_err(|_| Error::Deadline)??;
        if (match_all && page.total != documents)
            || page.failed != 0
            || page.successful != included.len() as u64
            || page.attempted < page.successful
            || page.total > documents
            || page.hits.len() > limit
            || page.hits.len() as u64 > page.total
        {
            return Err(SearchError::Page.into());
        }
        for h in &page.hits {
            if !included.contains(h.split_id.as_str()) || last.is_some_and(|id| id >= h.id) {
                return Err(SearchError::Page.into());
            }
            last = Some(h.id);
        }
        Ok(page)
    }

    async fn fetch(&mut self, r: LeafRequest<'_>, deadline: Instant) -> Result<LeafPage, Error> {
        if r.generation != &self.binding.generation {
            return Err(Error::Binding);
        }
        let sort = wire::SortField {
            name: "occurrence_id".into(),
        };
        let search = wire::Search {
            indexes: vec![self.binding.name.clone()],
            max_hits: r.limit as u64,
            ast: bounded_json::encode(r.query, MESSAGE_BYTES)?,
            sort: vec![sort],
            after: r.after.map(encode_hit),
        };
        let splits = r
            .splits
            .iter()
            .map(|s| wire::Split {
                id: s.id.clone(),
                start: s.footer_start,
                end: s.footer_end,
                documents: s.documents,
            })
            .collect();
        let data = wire::Request {
            search: Some(search),
            leaves: vec![wire::Leaf { splits }],
            mappers: vec![self.binding.mapper.clone()],
            uris: vec![self.binding.uri.clone()],
        };
        if prost::Message::encoded_len(&data) > MESSAGE_BYTES {
            return Err(Error::Size);
        }
        let mut request = Request::new(data);
        *request.metadata_mut() = self.metadata.clone();
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or(Error::Deadline)?;
        request.set_timeout(remaining);
        self.grpc.ready().await?;
        let codec = codec::CountedReply(r.limit);
        let (reply, bytes) = self
            .grpc
            .unary(request, PathAndQuery::from_static(METHOD), codec)
            .await
            .map_err(|e| Error::Rpc(Box::new(e)))?
            .into_inner();
        self.response_bytes = self.response_bytes.saturating_add(bytes as u64);
        if reply.hits.len() > r.limit {
            return Err(Error::Size);
        }
        let hits = reply
            .hits
            .into_iter()
            .map(decode_hit)
            .collect::<Result<_, _>>()?;
        Ok(LeafPage {
            total: reply.total,
            hits,
            failed: reply.failures.len() as u64,
            attempted: reply.attempted,
            successful: reply.successful,
        })
    }
}

fn ensure_time(deadline: Instant) -> Result<(), Error> {
    if Instant::now() >= deadline {
        Err(Error::Deadline)
    } else {
        Ok(())
    }
}

fn deliver(
    deadline: Instant,
    visit: &mut impl FnMut(&[i64]) -> ControlFlow<()>,
    hits: &[i64],
) -> ControlFlow<()> {
    if Instant::now() >= deadline || visit(hits).is_break() || Instant::now() >= deadline {
        ControlFlow::Break(())
    } else {
        ControlFlow::Continue(())
    }
}
fn deadline_error(error: SearchError, deadline: Instant) -> Error {
    if Instant::now() >= deadline {
        Error::Deadline
    } else {
        error.into()
    }
}

fn encode_hit(hit: &LeafHit) -> Hit {
    Hit {
        split: hit.split_id.clone(),
        segment: hit.segment,
        document: hit.document,
        sort: Some(SortValue {
            value: Some(Number::Signed(hit.id)),
        }),
        secondary: None,
    }
}

fn decode_hit(hit: Hit) -> Result<LeafHit, Error> {
    let Some(Number::Signed(id)) = hit.sort.and_then(|k| k.value) else {
        return Err(Error::Sort);
    };
    if hit.secondary.is_some() {
        return Err(Error::Sort);
    }
    Ok(LeafHit {
        id,
        split_id: hit.split,
        segment: hit.segment,
        document: hit.document,
    })
}
