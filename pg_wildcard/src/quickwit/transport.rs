// SPDX-License-Identifier: Apache-2.0
//! Bounded REST pages from an audited Quickwit generation.

use reqwest::{Client, Method, Url, redirect::Policy};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;
use std::time::Duration;
use tokio::runtime::{Builder, Runtime};

pub(super) type Result<T> = std::result::Result<T, &'static str>;

struct Session {
    runtime: Runtime,
    client: Client,
    #[cfg(feature = "quickwit-native")]
    channel: RefCell<Option<(Url, tonic::transport::Channel)>>,
}

thread_local! {
    // At most one idle endpoint per backend. Bearer credentials belong to the
    // individual HTTP request, and the pool changes when SET ROLE changes user.
    static SESSION: RefCell<Option<(Url,pgrx::pg_sys::Oid,Rc<Session>)>>= const {RefCell::new(None)};
}

impl Session {
    fn for_url(url: &Url) -> Result<Rc<Self>> {
        // SAFETY: all FDW callbacks run on the PostgreSQL backend thread.
        let role = unsafe { pgrx::pg_sys::GetUserId() };
        SESSION.with_borrow_mut(|cached| {
            if let Some((origin, user, pool)) = cached
                && origin == url
                && *user == role
            {
                return Ok(Rc::clone(pool));
            }
            let runtime = Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| "runtime unavailable")?;
            let client = {
                let _guard = runtime.enter();
                Client::builder()
                    .no_proxy()
                    .redirect(Policy::none())
                    .pool_idle_timeout(Duration::from_secs(30))
                    .pool_max_idle_per_host(2)
                    .timeout(Duration::from_secs(15))
                    .build()
                    .map_err(|_| "HTTP client unavailable")?
            };
            let pool = Rc::new(Self {
                runtime,
                client,
                #[cfg(feature = "quickwit-native")]
                channel: RefCell::new(None),
            });
            *cached = Some((url.clone(), role, Rc::clone(&pool)));
            Ok(pool)
        })
    }
}

pub(super) struct Remote {
    session: Rc<Session>,
    url: Url,
    index: String,
    token: Option<String>,
    pub auditable_keys: Cell<bool>,
    pub wire_bytes: Cell<u64>,
    pub requests: Cell<u64>,
}

impl Remote {
    pub fn new(url: &str, index: &str, token: Option<String>) -> Result<Self> {
        let url = Url::parse(url).map_err(|_| "invalid server URL")?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
            || index.is_empty()
            || index.len() > 200
            || !index
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err("invalid server URL or index");
        }
        let session = Session::for_url(&url)?;
        Ok(Self {
            session,
            url,
            index: index.into(),
            token,
            auditable_keys: Cell::new(false),
            wire_bytes: Cell::new(0),
            requests: Cell::new(0),
        })
    }

    fn request(&self, path: &str, body: Option<&Value>) -> Result<Value> {
        self.wait(self.request_async(path, body))
    }
    async fn request_async(&self, path: &str, body: Option<&Value>) -> Result<Value> {
        let url = self.url.join(path).map_err(|_| "invalid request URL")?;
        let mut req = self.session.client.request(
            if body.is_some() {
                Method::POST
            } else {
                Method::GET
            },
            url,
        );
        if let Some(token) = &self.token {
            req = req.bearer_auth(token);
        }
        if let Some(json) = body {
            req = req.json(json);
        }
        self.requests.set(self.requests.get() + 1);
        {
            let mut response = req.send().await.map_err(|_| "HTTP request failed")?;
            if !response.status().is_success() {
                return Err("Quickwit rejected the request");
            }
            let mut data = Vec::new();
            while let Some(bytes) = response.chunk().await.map_err(|_| "HTTP body incomplete")? {
                if bytes.len() > (4 << 20) - data.len() {
                    return Err("HTTP response exceeds 4 MiB");
                }
                data.extend_from_slice(&bytes);
            }
            self.wire_bytes
                .set(self.wire_bytes.get().saturating_add(data.len() as u64));
            serde_json::from_slice(&data).map_err(|_| "invalid JSON response")
        }
    }

    pub(super) fn wait<F: Future>(&self, future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        // Keep the HTTP future on the backend thread. A PostgreSQL interrupt
        // unwinds this stack and drops the socket future and its unread bytes.
        loop {
            pgrx::check_for_interrupts!();
            if let Ok(result) = self.session.runtime.block_on(async {
                tokio::time::timeout(Duration::from_millis(10), &mut future).await
            }) {
                return result;
            }
        }
    }

    #[cfg(feature = "quickwit-native")]
    pub fn endpoint(&self) -> &str {
        self.url.as_str()
    }

    #[cfg(feature = "quickwit-native")]
    pub fn check_leaf_version(&self) -> Result<()> {
        if self.request("api/v1/version", None)?["build"]["cargo_pkg_version"] != "0.9.1" {
            return Err("unsupported Quickwit LeafSearch protocol version");
        }
        Ok(())
    }

    #[cfg(feature = "quickwit-native")]
    pub fn channel(&self, url: &str, has_credentials: bool) -> Result<tonic::transport::Channel> {
        use tonic::transport::{ClientTlsConfig, Endpoint};
        let url = Url::parse(url).map_err(|_| "invalid LeafSearch URL")?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
            || (has_credentials && url.scheme() != "https")
        {
            return Err("invalid LeafSearch URL or insecure credential transport");
        }
        let mut cache = self.session.channel.borrow_mut();
        if let Some((origin, ch)) = &*cache
            && *origin == url
        {
            return Ok(ch.clone());
        }
        let mut ep = Endpoint::from_shared(url.to_string())
            .map_err(|_| "invalid LeafSearch endpoint")?
            .connect_timeout(Duration::from_secs(5));
        if url.scheme() == "https" {
            ep = ep
                .tls_config(ClientTlsConfig::new().with_native_roots())
                .map_err(|_| "invalid LeafSearch TLS configuration")?;
        }
        let _guard = self.session.runtime.enter();
        let channel = ep.connect_lazy();
        *cache = Some((url, channel.clone()));
        Ok(channel)
    }

    pub fn binding(&self) -> Result<Value> {
        Ok(self.details()?.0)
    }

    pub fn details(&self) -> Result<(Value, Value, Value)> {
        let path = format!("api/v1/indexes/{}", self.index);
        let split_path = format!("{path}/splits?split_states=Published&limit=4097");
        // Both replies must describe the same immutable identities before admission.
        let (index, inventory) = self.wait(async {
            tokio::try_join!(
                self.request_async(&path, None),
                self.request_async(&split_path, None)
            )
        })?;
        let uid = index["index_uid"]
            .as_str()
            .ok_or("missing index identity")?;
        let mapping = &index["index_config"]["doc_mapping"];
        let mapping_uid = mapping["doc_mapping_uid"]
            .as_str()
            .ok_or("missing mapping identity")?;
        let fields = mapping["field_mappings"]
            .as_array()
            .ok_or("missing field mappings")?;
        if !fields.iter().any(|f| {
            f["name"] == "message"
                && f["type"] == "text"
                && f["tokenizer"] == "raw"
                && f["indexed"] != false
                && f["stored"] != false
        }) || !fields.iter().any(|f| {
            f["name"] == "occurrence_id"
                && f["type"] == "i64"
                && f["fast"] == true
                && f["stored"] != false
        }) || mapping["tokenizers"]
            .as_array()
            .is_some_and(|ts| ts.iter().any(|v| v["name"] == "raw"))
        {
            return Err("expected stored raw message and stored i64 fast occurrence_id");
        }
        self.auditable_keys.set(
            fields.iter().any(|f| {
                f["name"] == "keys"
                    && f["type"] == "array<text>"
                    && f["tokenizer"] == "raw"
                    && f["indexed"] != false
                    && f["stored"] != false
            }) && fields.iter().any(|f| {
                f["name"] == "overflow"
                    && f["type"] == "bool"
                    && f["indexed"] != false
                    && f["stored"] != false
            }),
        );
        // Quickwit's size counts this response page, so request one more
        // split than we accept to distinguish a complete inventory from a prefix.
        let splits = inventory["splits"]
            .as_array()
            .ok_or("missing split inventory")?;
        if splits.is_empty()
            || inventory["offset"].as_u64() != Some(0)
            || inventory["size"].as_u64() != Some(splits.len() as u64)
            || splits.len() > 4096
        {
            return Err("empty or incomplete split inventory");
        }
        let mut ids = BTreeSet::new();
        let mut documents = 0u64;
        for split in splits {
            let id = split["split_id"].as_str().ok_or("missing split ID")?;
            if split["index_uid"] != uid
                || split["doc_mapping_uid"] != mapping_uid
                || split["split_state"] != "Published"
                || split["delete_opstamp"].as_u64() != Some(0)
                || !ids.insert(id)
            {
                return Err("invalid published split binding");
            }
            documents = documents
                .checked_add(split["num_docs"].as_u64().ok_or("invalid split size")?)
                .ok_or("invalid document count")?;
        }
        Ok((
            json!({"endpoint":self.url.as_str(),"index_uid":uid,"mapping":mapping_uid,"splits":ids,"documents":documents}),
            index,
            inventory,
        ))
    }

    fn search(&self, body: &Value) -> Result<Value> {
        self.request(
            &format!("api/v1/_elastic/{}/_search", self.index),
            Some(body),
        )
    }

    /// The remaining hit total proves each seek advanced by exactly the number
    /// of distinct IDs already delivered. Every shard must confirm exhaustion.
    pub fn compact_ids(
        &self,
        query: &Value,
        size: usize,
        progress: &mut Progress,
    ) -> Result<Vec<i64>> {
        let filter = match progress.last {
            Some(lo) => json!({"bool":{"filter":[query,{"range":{"occurrence_id":{"gt":lo}}}]}}),
            None => query.clone(),
        };
        let reply=self.search(&json!({"query":filter,"size":0,"track_total_hits":true,
            "aggs":{"ids":{"terms":{"field":"occurrence_id","size":size,"order":{"_key":"asc"}}}}}))?;
        let remain = exact_count(&reply)?;
        let total = progress
            .received
            .checked_add(remain)
            .ok_or("invalid remaining ID count")?;
        if total > progress.documents
            || progress.total.is_some_and(|n| n != total)
            || reply["hits"]["hits"]
                .as_array()
                .is_none_or(|h| !h.is_empty())
        {
            return Err("inconsistent compact continuation");
        }
        let agg = &reply["aggregations"]["ids"];
        if agg
            .get("doc_count_error_upper_bound")
            .is_some_and(|e| e.as_i64() != Some(0))
        {
            return Err("unproven compact bucket counts");
        }
        let buckets = agg["buckets"].as_array().ok_or("missing ID buckets")?;
        let other = agg["sum_other_doc_count"]
            .as_u64()
            .ok_or("missing remainder count")?;
        if buckets.len() > size
            || other.checked_add(buckets.len() as u64) != Some(remain)
            || (remain > 0 && buckets.is_empty())
        {
            return Err("incomplete compact IDs");
        }
        // Some Quickwit/Tantivy aggregations encode numbers through doubles.
        // Fall back to stored signed integers before accepting such a page.
        let mut ids = Vec::with_capacity(buckets.len());
        let mut previous = progress.last;
        for bucket in buckets {
            let Some(id) = bucket["key"]
                .as_i64()
                .filter(|n| n.unsigned_abs() < (1u64 << 53))
            else {
                progress.total = Some(total);
                progress.use_hits = true;
                return self.hit_ids(query, size, progress);
            };
            if bucket["doc_count"].as_u64() != Some(1) || previous.is_some_and(|last| last >= id) {
                return Err("ambiguous or unordered ID bucket");
            }
            previous = Some(id);
            ids.push(id);
        }
        progress.last = previous;
        progress.total = Some(total);
        progress.received += ids.len() as u64;
        Ok(ids)
    }

    pub fn hit_ids(&self, query: &Value, size: usize, progress: &mut Progress) -> Result<Vec<i64>> {
        Ok(self
            .page(query, size, progress, false)?
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    }

    pub fn page(
        &self,
        query: &Value,
        size: usize,
        progress: &mut Progress,
        originals: bool,
    ) -> Result<Vec<(i64, Value)>> {
        let mut batch = size;
        loop {
            match self.page_sized(query, batch, progress, originals) {
                Err("HTTP response exceeds 4 MiB") if batch > 1 => batch /= 2,
                result => return result,
            }
        }
    }

    fn page_sized(
        &self,
        query: &Value,
        size: usize,
        progress: &mut Progress,
        originals: bool,
    ) -> Result<Vec<(i64, Value)>> {
        let mut body = json!({"query":query,"size":size,"track_total_hits":true,"sort":[{"occurrence_id":"asc"}],
            "_source":if originals {json!(["occurrence_id","message","keys","overflow"])} else {json!(["occurrence_id"])}});
        if let Some(last) = progress.last {
            body["search_after"] = json!([last]);
        }
        let mut reply = self.search(&body)?;
        let total = exact_count(&reply)?;
        let hits = reply["hits"]["hits"].as_array_mut().ok_or("missing hits")?;
        if progress.total.is_some_and(|t| t != total)
            || total > progress.documents
            || hits.len() > size
            || (hits.is_empty() && progress.received != total)
            || hits.len() as u64 > total.saturating_sub(progress.received)
        {
            return Err("incomplete or inconsistent candidate page");
        }
        let mut rows = Vec::with_capacity(hits.len());
        for hit in hits.iter_mut() {
            let oid = hit["_source"]["occurrence_id"]
                .as_i64()
                .ok_or("missing occurrence ID")?;
            if hit["sort"][0].as_i64() != Some(oid) || progress.last.is_some_and(|id| oid <= id) {
                return Err("ambiguous or unordered candidate");
            }
            let source = if originals {
                hit["_source"].take()
            } else {
                Value::Null
            };
            rows.push((oid, source));
            progress.last = Some(oid);
        }
        progress.total = Some(total);
        progress.received += hits.len() as u64;
        Ok(rows)
    }
}

fn exact_count(reply: &Value) -> Result<u64> {
    let shards = &reply["_shards"];
    if reply["timed_out"].as_bool() != Some(false)
        || reply["terminated_early"] == true
        || shards["failed"].as_u64() != Some(0)
        || shards["total"].as_u64().is_none()
        || shards["successful"].as_u64() != shards["total"].as_u64()
        || reply["hits"]["total"]["relation"] != "eq"
    {
        return Err("partial Quickwit search");
    }
    reply["hits"]["total"]["value"]
        .as_u64()
        .ok_or("missing exact candidate count")
}

#[derive(Default)]
pub(super) struct Progress {
    pub documents: u64,
    pub total: Option<u64>,
    pub received: u64,
    pub last: Option<i64>,
    pub use_hits: bool,
}
impl Progress {
    pub fn complete(&self) -> bool {
        self.total == Some(self.received)
    }
}
