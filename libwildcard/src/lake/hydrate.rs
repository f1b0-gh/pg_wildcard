// SPDX-License-Identifier: Apache-2.0
//! Verified occurrences from a trusted, pinned inventory of immutable Parquet originals.
mod layout;
mod scan;

use super::{DataFile, LakeError, input::Input, rowgroup::index_group_sources};
use crate::core::{Kind, View};
use crate::puffin::rowgroup::{Binding, GroupIndex, MAX_FILES, MAX_PATH_BYTES};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::Range;

pub use scan::{Match, Scan, scan, scan_parallel};

pub const MAX_OBJECT_BYTES: u64 = 256 << 20;
pub const MAX_CATALOG_BYTES: usize = 8 << 20;
pub type Hash = [u8; 32];

pub fn format_hash(hash: &Hash) -> String {
    use std::fmt::Write as _;
    let mut result = String::with_capacity(64);
    for byte in hash {
        let _ = write!(result, "{byte:02x}");
    }
    result
}
pub fn parse_hash(text: &str) -> Option<Hash> {
    let s = text.as_bytes();
    if s.len() != 64 {
        return None;
    }
    let mut hash = [0; 32];
    fn digit(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }
    for (out, hex) in hash.iter_mut().zip(s.as_chunks::<2>().0) {
        *out = digit(hex[0])? * 16 + digit(hex[1])?;
    }
    Some(hash)
}
mod hex_hash {
    use super::{Hash, format_hash, parse_hash};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};
    pub fn serialize<S: Serializer>(value: &Hash, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format_hash(value))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Hash, D::Error> {
        let s = <&str>::deserialize(d)?;
        parse_hash(s).ok_or_else(|| D::Error::custom("expected SHA-256 hex"))
    }
}
pub fn sha256(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}

/// The provider resolves snapshot paths and must implement an exact bounded read.
/// Object bytes are independently verified against the trusted snapshot or publication.
pub trait RangeSource {
    fn read_exact(
        &mut self,
        file: &Original,
        range: Range<u64>,
        destination: &mut [u8],
    ) -> io::Result<()>;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Original {
    pub path: String,
    pub length: u64,
    #[serde(with = "hex_hash")]
    pub sha256: Hash,
    /// All Iceberg deletions applicable to this pinned file, resolved to sorted physical positions.
    pub deleted_positions: Vec<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub snapshot_id: i64,
    pub sequence_number: i64,
    pub binding: Binding,
    pub occurrence_column: String,
    /// May be omitted when the occurrence column is the bound Int64 guard.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrence_field_id: Option<i32>,
    pub files: Vec<Original>,
}

impl Snapshot {
    fn id_field(&self) -> Option<i32> {
        if self.occurrence_column == self.binding.guard
            && self.binding.guard_type == crate::puffin::rowgroup::GuardType::Int64
        {
            self.occurrence_field_id
                .or(Some(self.binding.guard_field_id))
                .filter(|n| *n == self.binding.guard_field_id)
        } else {
            self.occurrence_field_id.filter(|n| {
                *n > 0
                    && *n != self.binding.guard_field_id
                    && *n != self.binding.column_field_id
                    && self.occurrence_column != self.binding.guard
            })
        }
    }

    pub fn validate(&self) -> Result<(), LakeError> {
        self.binding
            .validate()
            .map_err(|_| LakeError::Invalid("snapshot table/schema binding"))?;
        if self.snapshot_id < 0
            || self.sequence_number < 0
            || self.files.len() > MAX_FILES
            || self.occurrence_column.is_empty()
            || self.occurrence_column.len() > 128
            || self.occurrence_column == self.binding.column
            || self.id_field().is_none()
            || !self
                .occurrence_column
                .bytes()
                .enumerate()
                .all(|(i, c)| c == b'_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
        {
            return Err(LakeError::Invalid("snapshot or projected columns"));
        }
        let mut paths = BTreeSet::new();
        let mut bytes = 0usize;
        let mut deletes = 0usize;
        for f in &self.files {
            if f.path.is_empty()
                || f.length < 12
                || f.length > MAX_OBJECT_BYTES
                || !paths.insert(&f.path)
                || f.deleted_positions.windows(2).any(|p| p[0] >= p[1])
            {
                return Err(LakeError::Invalid("snapshot file, size or deletes"));
            }
            bytes = bytes
                .checked_add(f.path.len())
                .filter(|n| *n <= MAX_PATH_BYTES)
                .ok_or(LakeError::Limit("snapshot paths"))?;
            deletes = deletes
                .checked_add(f.deleted_positions.len())
                .filter(|n| *n <= 1_000_000)
                .ok_or(LakeError::Limit("snapshot deletes"))?;
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Lake(#[from] LakeError),
    #[error(transparent)]
    Groups(#[from] super::rowgroup::Error),
    #[error(transparent)]
    Index(#[from] crate::puffin::rowgroup::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Match(#[from] crate::core::verify::MatchError),
}

/// Bytes per second and request latency measured on the consumer's storage path.
#[derive(Clone, Copy, Debug)]
pub struct ReadCost {
    pub bytes_per_second: u64,
    pub request_latency_us: u64,
    pub max_gap: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub requests: u32,
    pub bytes: u64,
    pub matches: usize,
    pub result_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            requests: 8192,
            bytes: 1 << 30,
            matches: 100_000,
            result_bytes: 32 << 20,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Stats {
    pub requests: u32,
    pub bytes: u64,
    pub files_read: usize,
    pub whole_files: usize,
    pub range_files: usize,
    pub groups_decoded: usize,
    pub rows_checked: u64,
}

fn fetch(
    source: &mut impl RangeSource,
    file: &Original,
    range: Range<u64>,
    stats: &mut Stats,
    limits: Limits,
) -> Result<Bytes, LakeError> {
    let len = range
        .end
        .checked_sub(range.start)
        .filter(|n| range.end <= file.length && *n <= MAX_OBJECT_BYTES)
        .ok_or(LakeError::Invalid("original range"))?;
    stats.bytes = stats
        .bytes
        .checked_add(len)
        .filter(|n| *n <= limits.bytes)
        .ok_or(LakeError::Limit("source byte budget"))?;
    stats.requests = stats
        .requests
        .checked_add(1)
        .filter(|n| *n <= limits.requests)
        .ok_or(LakeError::Limit("source request budget"))?;
    let n = usize::try_from(len).map_err(|_| LakeError::Limit("range length"))?;
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(n)
        .map_err(|_| LakeError::Limit("range allocation"))?;
    buffer.resize(n, 0);
    source.read_exact(file, range, &mut buffer)?;
    Ok(buffer.into())
}

fn whole(
    source: &mut impl RangeSource,
    f: &Original,
    stats: &mut Stats,
    limit: Limits,
) -> Result<Bytes, LakeError> {
    let bytes = fetch(source, f, 0..f.length, stats, limit)?;
    if sha256(&bytes) != f.sha256 {
        return Err(LakeError::Invalid("original digest mismatch"));
    }
    Ok(bytes)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    version: u8,
    snapshot: i64,
    sequence: i64,
    occurrence_column: String,
    occurrence_field_id: i32,
    #[serde(with = "hex_hash")]
    puffin_sha256: Hash,
    files: BTreeMap<String, layout::Layout>,
}

/// A publication generated from the same authoritative bytes used to compute every gram.
pub struct Publication {
    pub catalog: Vec<u8>,
    pub puffin: Vec<u8>,
}

pub fn publish(
    snapshot: &Snapshot,
    covered: &[String],
    views: &[View],
    max_value_bytes: usize,
    source: &mut impl RangeSource,
    limits: Limits,
) -> Result<Publication, Error> {
    publish_with_coverage(
        snapshot,
        covered,
        views,
        max_value_bytes,
        source,
        limits,
        None,
    )
}

/// Publish the next snapshot, reusing verified immutable files whose schema, view profile,
/// value limit, content digest and byte length still agree. Deletes are applied at query time.
pub fn publish_with_coverage(
    snapshot: &Snapshot,
    covered: &[String],
    views: &[View],
    max_value_bytes: usize,
    source: &mut impl RangeSource,
    limits: Limits,
    previous: Option<&Coverage>,
) -> Result<Publication, Error> {
    snapshot.validate()?;
    if covered.len() > snapshot.files.len() {
        return Err(LakeError::Invalid("publication coverage").into());
    }
    let previous = previous.filter(|c| {
        c.index.binding() == &snapshot.binding
            && View::ALL
                .into_iter()
                .all(|v| views.contains(&v) == c.index.grams().views.contains(&v))
            && c.index.max_value_bytes() == max_value_bytes
            && c.catalog.occurrence_column == snapshot.occurrence_column
            && Some(c.catalog.occurrence_field_id) == snapshot.id_field()
    });
    let mut names = BTreeSet::new();
    let mut inputs = Vec::with_capacity(covered.len());
    let mut layouts = BTreeMap::new();
    let by_name: BTreeMap<_, _> = snapshot
        .files
        .iter()
        .map(|f| (f.path.as_str(), f))
        .collect();
    for path in covered {
        let file = by_name
            .get(path.as_str())
            .ok_or(LakeError::Invalid("unknown publication file"))?;
        if !names.insert(path) {
            return Err(LakeError::Invalid("duplicate publication file").into());
        }
        if let Some(layout) = previous
            .and_then(|c| c.catalog.files.get(path))
            .filter(|l| l.digest == file.sha256 && l.length == file.length)
        {
            layouts.insert(path.clone(), layout.clone());
            continue;
        }
        inputs.push(DataFile {
            local: String::new(),
            lake_path: path.clone(),
        });
    }
    let mut catalog = Catalog {
        version: 1,
        snapshot: snapshot.snapshot_id,
        sequence: snapshot.sequence_number,
        occurrence_column: snapshot.occurrence_column.clone(),
        occurrence_field_id: snapshot
            .id_field()
            .ok_or(LakeError::Invalid("occurrence field id"))?,
        puffin_sha256: [0; 32],
        files: layouts,
    };
    let reuse = previous.filter(|_| !catalog.files.is_empty());
    let mut stats = Stats::default();
    let index = index_group_sources(
        &inputs,
        snapshot.binding.clone(),
        views,
        max_value_bytes,
        None,
        |input, cols| {
            let file = by_name
                .get(input.lake_path.as_str())
                .ok_or(LakeError::Invalid("publication file"))?;
            let bytes = whole(source, file, &mut stats, limits)?;
            let layout = layout::Layout::build(snapshot, file, &bytes)?;
            catalog.files.insert(file.path.clone(), layout);
            Input::from_bytes(bytes, cols)
        },
    )?;
    let index = match reuse {
        Some(prior) => match prior.index.assemble_latest(&index, covered) {
            Ok(merged) => merged,
            // A full build can mark groups as unindexed when the combined postings
            // exceed the cap. Charge reads already spent during the incremental pass.
            Err(crate::puffin::rowgroup::Error::Invalid("posting budget")) => {
                let remaining = Limits {
                    requests: limits.requests - stats.requests,
                    bytes: limits.bytes - stats.bytes,
                    ..limits
                };
                return publish(snapshot, covered, views, max_value_bytes, source, remaining);
            }
            Err(error) => return Err(error.into()),
        },
        None => index,
    };
    let puffin = index.write(snapshot.snapshot_id, snapshot.sequence_number)?;
    catalog.puffin_sha256 = sha256(&puffin);
    let catalog = serde_json::to_vec(&catalog)?;
    if catalog.len() > MAX_CATALOG_BYTES {
        return Err(LakeError::Limit("publication catalog").into());
    }
    Ok(Publication { catalog, puffin })
}

/// Only an independently authenticated catalog digest can authorize an exclusion.
pub struct Coverage {
    index: GroupIndex,
    catalog: Catalog,
}
impl Coverage {
    pub fn open(catalog: &[u8], digest: &Hash, puffin: &[u8]) -> Option<Self> {
        if catalog.len() > MAX_CATALOG_BYTES
            || sha256(catalog) != *digest
            || puffin.len() > crate::puffin::rowgroup::MAX_FILE_BYTES
        {
            return None;
        }
        let catalog: Catalog = serde_json::from_slice(catalog).ok()?;
        if catalog.version != 1
            || catalog.files.len() > MAX_FILES
            || catalog.puffin_sha256 != sha256(puffin)
        {
            return None;
        }
        let index = GroupIndex::read(puffin).ok()?;
        let footer = crate::puffin::puffin::read_footer(puffin).ok()?;
        let blob = footer.blobs.first()?;
        if blob.snapshot_id != catalog.snapshot
            || blob.sequence_number != catalog.sequence
            || index.files().len() != catalog.files.len()
        {
            return None;
        }
        for f in index.files() {
            let l = catalog.files.get(&f.path)?;
            if l.groups.len() != f.groups as usize || !l.valid() {
                return None;
            }
        }
        Some(Self { index, catalog })
    }
}

pub struct Query<'a> {
    pub kind: Kind,
    pub pattern: &'a str,
    pub view: View,
}
