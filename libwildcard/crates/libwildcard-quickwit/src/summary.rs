// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
use crate::index_keys;
use std::borrow::Borrow;
use std::collections::BTreeSet;
use std::fmt;

const MAGIC: &[u8; 8] = b"LWQSUM01";
const MAX_NAME: usize = 1024;
pub(crate) const MAX_SPLITS: usize = 65_536;
pub(crate) const MAX_ENTRIES: usize = 2_000_000;
pub(crate) const MAX_GLOBAL_OVERFLOW: usize = 1_000_000;
const MAX_SPLIT_TERMS: usize = 150_000;
const MAX_SPLIT_OVERFLOW: usize = 65_536;
const MAX_SUMMARY_BYTES: usize = 4 << 20;
const MAX_AUDIT_ROWS: u64 = 10_000_000;

/// Trusted sealed generation of the raw-field v1 prefix/gram encoding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Generation {
    pub snapshot: String,
    /// Digest of the authoritative source inventory, including snapshot visibility.
    pub source_digest: [u8; 32],
    pub source_field: String,
    pub index_uid: String,
    pub mapping_uid: String,
}

/// Immutable Quickwit split identity as read from the pinned live inventory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Split {
    pub id: String,
    pub footer_start: u64,
    pub footer_end: u64,
    pub documents: u64,
    pub delete_opstamp: u64,
}

/// Stored or independently attested publisher document, in occurrence-ID order.
#[derive(Clone, Debug)]
pub struct PublishedRow {
    pub id: i64,
    pub overflow: bool,
    pub keys: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogError {
    InvalidIdentity,
    InvalidEncoding,
    Authentication,
    Limit,
    Audit,
}
impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidIdentity => "invalid or duplicate Quickwit split identity",
            Self::InvalidEncoding => "invalid split summary encoding",
            Self::Authentication => "split summary authentication failed",
            Self::Limit => "split catalog resource limit exceeded",
            Self::Audit => "published split does not match the ordered source rows",
        })
    }
}
impl std::error::Error for CatalogError {}

impl Generation {
    pub(crate) fn valid(&self) -> bool {
        [
            &self.snapshot,
            &self.source_field,
            &self.index_uid,
            &self.mapping_uid,
        ]
        .iter()
        .all(|s| !s.is_empty() && s.len() <= MAX_NAME)
    }
}
impl Split {
    pub(crate) fn valid(&self) -> bool {
        !self.id.is_empty()
            && self.id.len() <= MAX_NAME
            && self.footer_start < self.footer_end
            && self.delete_opstamp == 0
    }
}

/// Certified reusable union of necessary terms and overflow IDs of one split.
/// Only a local audit or authenticated, bounded decoding can construct this type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitSummary {
    pub(crate) generation: Generation,
    pub(crate) split: Split,
    pub(crate) keys: BTreeSet<String>,
    pub(crate) overflow: Vec<i64>,
    pub(crate) overflow_has_keys: bool,
}

/// Incremental audit of a split's independent, ordered source and publication streams.
/// One instance per live split supports globally interleaved pages without retaining
/// source values or documents. Any rejected row invalidates the entire builder.
#[derive(Debug)]
pub struct SplitAudit {
    summary: SplitSummary,
    remaining: u64,
    last_id: Option<i64>,
    failed: Option<CatalogError>,
}

impl SplitAudit {
    pub fn new(generation: &Generation, split: &Split) -> Result<Self, CatalogError> {
        if !generation.valid() || !split.valid() {
            return Err(CatalogError::InvalidIdentity);
        }
        if split.documents > MAX_AUDIT_ROWS {
            return Err(CatalogError::Limit);
        }
        Ok(Self {
            summary: SplitSummary {
                generation: generation.clone(),
                split: split.clone(),
                keys: BTreeSet::new(),
                overflow: Vec::new(),
                overflow_has_keys: false,
            },
            remaining: split.documents,
            last_id: None,
            failed: None,
        })
    }

    /// Retained distinct keys, for a publisher's cross-split memory budget.
    pub fn terms(&self) -> usize {
        self.summary.keys.len()
    }

    /// Retained overflow locators, for a publisher's cross-split memory budget.
    pub fn overflow_count(&self) -> usize {
        self.summary.overflow.len()
    }

    /// Audit one authoritative original and its independently supplied published document.
    pub fn push(
        &mut self,
        id: i64,
        original: &[u8],
        row: &PublishedRow,
    ) -> Result<(), CatalogError> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let result = self.check_row(id, original, row);
        if let Err(error) = result {
            self.failed = Some(error);
        }
        result
    }

    fn check_row(
        &mut self,
        id: i64,
        original: &[u8],
        row: &PublishedRow,
    ) -> Result<(), CatalogError> {
        if self.remaining == 0 || id != row.id || self.last_id.is_some_and(|last| last >= id) {
            return Err(CatalogError::Audit);
        }
        if row.overflow {
            if self.summary.overflow.len() == MAX_SPLIT_OVERFLOW {
                return Err(CatalogError::Limit);
            }
            self.summary.overflow_has_keys |= !row.keys.is_empty();
            self.summary.overflow.push(id);
        } else {
            let expected = index_keys(original).ok_or(CatalogError::Audit)?;
            if !expected.is_subset(&row.keys) {
                return Err(CatalogError::Audit);
            }
            self.summary.keys.extend(expected);
            if self.summary.keys.len() > MAX_SPLIT_TERMS {
                return Err(CatalogError::Limit);
            }
        }
        self.remaining -= 1;
        self.last_id = Some(id);
        Ok(())
    }

    pub fn finish(self) -> Result<SplitSummary, CatalogError> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        if self.remaining != 0 {
            return Err(CatalogError::Audit);
        }
        Ok(self.summary)
    }
}

impl SplitSummary {
    /// Compare independently ordered original rows with the submitted/stored
    /// documents. Count, IDs and every required indexed key must agree. Either
    /// input stream may be produced lazily. IDs must strictly increase.
    pub fn audit<'a, R: Borrow<PublishedRow>>(
        generation: &Generation,
        split: &Split,
        originals: impl IntoIterator<Item = (i64, &'a [u8])>,
        published: impl IntoIterator<Item = R>,
    ) -> Result<Self, CatalogError> {
        let mut audit = SplitAudit::new(generation, split)?;
        let mut originals = originals.into_iter();
        let mut published = published.into_iter();
        for _ in 0..split.documents {
            let (id, original) = originals.next().ok_or(CatalogError::Audit)?;
            let doc = published.next().ok_or(CatalogError::Audit)?;
            audit.push(id, original, doc.borrow())?;
        }
        if originals.next().is_some() || published.next().is_some() {
            return Err(CatalogError::Audit);
        }
        audit.finish()
    }

    /// Canonical bounded binary payload. Authenticate the entire returned byte
    /// string using the host publication system before storing it.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        for s in [
            &self.generation.snapshot,
            &self.generation.source_field,
            &self.generation.index_uid,
            &self.generation.mapping_uid,
            &self.split.id,
        ] {
            out.extend_from_slice(&(s.len() as u16).to_be_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        out.extend_from_slice(&self.generation.source_digest);
        for n in [
            self.split.footer_start,
            self.split.footer_end,
            self.split.documents,
            self.split.delete_opstamp,
        ] {
            out.extend_from_slice(&n.to_be_bytes());
        }
        out.push(u8::from(self.overflow_has_keys));
        out.extend_from_slice(&(self.keys.len() as u32).to_be_bytes());
        for k in &self.keys {
            out.push(k.len() as u8);
            out.extend_from_slice(k.as_bytes());
        }
        out.extend_from_slice(&(self.overflow.len() as u32).to_be_bytes());
        for id in &self.overflow {
            out.extend_from_slice(&id.to_be_bytes());
        }
        out
    }

    /// Verify a detached authenticator over the **entire** payload before parsing.
    /// The callback must use a trusted key or a digest obtained through a trusted
    /// publication channel. Trust only a publisher that audited these semantics,
    /// bound to the tenant, source and index. On error, omit this summary on admission.
    pub fn from_authenticated(
        data: &[u8],
        verify: impl FnOnce(&[u8]) -> bool,
    ) -> Result<Self, CatalogError> {
        if data.len() > MAX_SUMMARY_BYTES {
            return Err(CatalogError::Limit);
        }
        if !verify(data) {
            return Err(CatalogError::Authentication);
        }
        let mut r = Reader(data);
        if r.take(8)? != MAGIC {
            return Err(CatalogError::InvalidEncoding);
        }
        let snapshot = r.name()?;
        let source_field = r.name()?;
        let index_uid = r.name()?;
        let mapping_uid = r.name()?;
        let id = r.name()?;
        let generation = Generation {
            snapshot,
            source_field,
            index_uid,
            mapping_uid,
            source_digest: r.array()?,
        };
        let split = Split {
            id,
            footer_start: r.u64()?,
            footer_end: r.u64()?,
            documents: r.u64()?,
            delete_opstamp: r.u64()?,
        };
        if !generation.valid() || !split.valid() {
            return Err(CatalogError::InvalidIdentity);
        }
        if split.documents > MAX_AUDIT_ROWS {
            return Err(CatalogError::Limit);
        }
        let overflow_has_keys = match r.array::<1>()?[0] {
            0 => false,
            1 => true,
            _ => return Err(CatalogError::InvalidEncoding),
        };
        let count = r.count(MAX_SPLIT_TERMS, 7)?;
        let mut keys = BTreeSet::new();
        for _ in 0..count {
            let len = usize::from(r.array::<1>()?[0]);
            let raw = r.take(len)?;
            let bytes = if let Some(t) = raw.strip_prefix(b"p") {
                if !(6..=16).contains(&t.len()) || t.len() % 2 != 0 {
                    return Err(CatalogError::InvalidEncoding);
                }
                t
            } else {
                if raw.len() != 6 {
                    return Err(CatalogError::InvalidEncoding);
                }
                raw
            };
            if !bytes
                .iter()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            {
                return Err(CatalogError::InvalidEncoding);
            }
            let key = std::str::from_utf8(raw).map_err(|_| CatalogError::InvalidEncoding)?;
            if keys.last().is_some_and(|k: &String| k.as_str() >= key) {
                return Err(CatalogError::InvalidEncoding);
            }
            keys.insert(key.to_owned());
        }
        let count = r.count(MAX_SPLIT_OVERFLOW, 8)?;
        if count as u64 > split.documents
            || (count == 0 && overflow_has_keys)
            || (count as u64 == split.documents && !keys.is_empty())
        {
            return Err(CatalogError::InvalidEncoding);
        }
        let mut overflow = Vec::with_capacity(count);
        for _ in 0..count {
            let id = i64::from_be_bytes(r.array()?);
            if overflow.last().is_some_and(|old| *old >= id) {
                return Err(CatalogError::InvalidEncoding);
            }
            overflow.push(id);
        }
        if !r.0.is_empty() {
            return Err(CatalogError::InvalidEncoding);
        }
        Ok(Self {
            generation,
            split,
            keys,
            overflow,
            overflow_has_keys,
        })
    }
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], CatalogError> {
        let (head, tail) = self
            .0
            .split_at_checked(n)
            .ok_or(CatalogError::InvalidEncoding)?;
        self.0 = tail;
        Ok(head)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N], CatalogError> {
        self.take(N)?
            .try_into()
            .map_err(|_| CatalogError::InvalidEncoding)
    }
    fn u64(&mut self) -> Result<u64, CatalogError> {
        Ok(u64::from_be_bytes(self.array()?))
    }
    fn name(&mut self) -> Result<String, CatalogError> {
        let n = usize::from(u16::from_be_bytes(self.array()?));
        if n > MAX_NAME {
            return Err(CatalogError::Limit);
        }
        std::str::from_utf8(self.take(n)?)
            .map(str::to_owned)
            .map_err(|_| CatalogError::InvalidEncoding)
    }
    fn count(&mut self, max: usize, stride: usize) -> Result<usize, CatalogError> {
        let n = u32::from_be_bytes(self.array()?) as usize;
        if n > max {
            return Err(CatalogError::Limit);
        }
        if n > self.0.len() / stride {
            return Err(CatalogError::InvalidEncoding);
        }
        Ok(n)
    }
}
