// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
//! Wire-compatible subset of Quickwit v0.9.1 quickwit.search. See NOTICE.
use prost::Message;

#[derive(Clone, PartialEq, Message)]
pub(crate) struct Request {
    #[prost(message, optional, tag = "1")]
    pub search: Option<Search>,
    #[prost(message, repeated, tag = "7")]
    pub leaves: Vec<Leaf>,
    #[prost(string, repeated, tag = "8")]
    pub mappers: Vec<String>,
    #[prost(string, repeated, tag = "9")]
    pub uris: Vec<String>,
}
#[derive(Clone, PartialEq, Message)]
pub(crate) struct Search {
    #[prost(string, repeated, tag = "1")]
    pub indexes: Vec<String>,
    #[prost(uint64, tag = "6")]
    pub max_hits: u64,
    #[prost(string, tag = "13")]
    pub ast: String,
    #[prost(message, repeated, tag = "14")]
    pub sort: Vec<SortField>,
    #[prost(message, optional, tag = "16")]
    pub after: Option<Hit>,
    // CountHits defaults to COUNT_ALL.
}
#[derive(Clone, PartialEq, Message)]
pub(crate) struct SortField {
    #[prost(string, tag = "1")]
    pub name: String,
    // SortOrder defaults to ASC.
}
#[derive(Clone, PartialEq, Message)]
pub(crate) struct Leaf {
    #[prost(message, repeated, tag = "3")]
    pub splits: Vec<Split>,
}
#[derive(Clone, PartialEq, Message)]
pub(crate) struct Split {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(uint64, tag = "2")]
    pub start: u64,
    #[prost(uint64, tag = "3")]
    pub end: u64,
    #[prost(uint64, tag = "6")]
    pub documents: u64,
}
#[derive(Clone, PartialEq, Message)]
pub(crate) struct Reply {
    #[prost(uint64, tag = "1")]
    pub total: u64,
    #[prost(message, repeated, tag = "2")]
    pub hits: Vec<Hit>,
    // Each failed split is a length-delimited SplitSearchError.
    #[prost(bytes = "vec", repeated, tag = "3")]
    pub failures: Vec<Vec<u8>>,
    #[prost(uint64, tag = "4")]
    pub attempted: u64,
    #[prost(uint64, tag = "7")]
    pub successful: u64,
}
#[derive(Clone, PartialEq, Message)]
pub(crate) struct Hit {
    #[prost(string, tag = "2")]
    pub split: String,
    #[prost(uint32, tag = "3")]
    pub segment: u32,
    #[prost(uint32, tag = "4")]
    pub document: u32,
    #[prost(message, optional, tag = "10")]
    pub sort: Option<SortValue>,
    #[prost(message, optional, tag = "11")]
    pub secondary: Option<SortValue>,
}
#[derive(Clone, PartialEq, Message)]
pub(crate) struct SortValue {
    #[prost(oneof = "Number", tags = "1,2,3,4")]
    pub value: Option<Number>,
}
#[derive(Clone, PartialEq, prost::Oneof)]
pub(crate) enum Number {
    #[prost(uint64, tag = "1")]
    Unsigned(u64),
    #[prost(int64, tag = "2")]
    Signed(i64),
    #[prost(double, tag = "3")]
    Float(f64),
    #[prost(bool, tag = "4")]
    Bool(bool),
}
