// SPDX-License-Identifier: Apache-2.0
use super::{Hash, LakeError, Original, ReadCost, Snapshot, sha256};
use crate::lake::input::{self, checked_metadata};
use bytes::Bytes;
use parquet::errors::ParquetError;
use parquet::file::reader::{ChunkReader, Length};
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use std::ops::Range;
use std::sync::Arc;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Chunk {
    pub start: u64,
    pub end: u64,
    #[serde(with = "super::hex_hash")]
    pub sha256: Hash,
}
impl Chunk {
    pub fn range(&self) -> Range<u64> {
        self.start..self.end
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Layout {
    pub length: u64,
    #[serde(with = "super::hex_hash")]
    pub digest: Hash,
    pub footer: Chunk,
    pub groups: Vec<Vec<Chunk>>,
}

pub(super) fn trailer(length: u64, bytes: &[u8]) -> Result<u64, LakeError> {
    let trailer = bytes
        .last_chunk::<8>()
        .ok_or(LakeError::Invalid("Parquet trailer"))?;
    if &trailer[4..] != b"PAR1" {
        return Err(LakeError::Invalid("Parquet footer magic"));
    }
    let n = u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]) as usize;
    if n > input::MAX_METADATA_BYTES {
        return Err(LakeError::Limit("Parquet footer"));
    }
    length
        .checked_sub(n as u64 + 8)
        .filter(|n| *n >= 4)
        .ok_or(LakeError::Invalid("Parquet footer offset"))
}

impl Layout {
    pub fn build(snapshot: &Snapshot, file: &Original, bytes: &Bytes) -> Result<Self, LakeError> {
        if bytes.get(..4) != Some(b"PAR1") {
            return Err(LakeError::Invalid("Parquet magic"));
        }
        let start = trailer(file.length, bytes)?;
        let mut groups = Vec::<Vec<Chunk>>::new();
        let data = &bytes[start as usize..bytes.len() - 8];
        let meta = checked_metadata(
            data,
            start,
            &[&snapshot.binding.column, &snapshot.occurrence_column],
            |idx, r, pages| {
                if idx >= groups.len() {
                    groups.resize_with(idx + 1, Vec::new);
                }
                let b = bytes.slice(r.start as usize..r.end as usize);
                groups[idx].push(Chunk {
                    start: r.start,
                    end: r.end,
                    sha256: sha256(&b),
                });
                input::inspect_pages(&mut Cursor::new(b), 0, r.end - r.start, pages)
            },
        )?;
        super::scan::columns(&meta, snapshot)?;
        groups.resize_with(meta.metadata().num_row_groups(), Vec::new);
        Ok(Self {
            length: file.length,
            digest: file.sha256,
            footer: Chunk {
                start,
                end: file.length,
                sha256: sha256(&bytes[start as usize..]),
            },
            groups,
        })
    }
    pub fn valid(&self) -> bool {
        self.length <= super::MAX_OBJECT_BYTES
            && self.footer.start >= 4
            && self.footer.end == self.length
            && self
                .footer
                .end
                .checked_sub(self.footer.start)
                .is_some_and(|n| (8..=input::MAX_METADATA_BYTES as u64 + 8).contains(&n))
            && self.groups.iter().all(|g| {
                g.len() == 2
                    && g.iter()
                        .all(|c| c.start >= 4 && c.start <= c.end && c.end <= self.footer.start)
            })
    }

    pub fn ranges(&self, selected: &[bool], cost: ReadCost) -> Option<Vec<Range<u64>>> {
        let request_price = u128::from(cost.request_latency_us) * u128::from(cost.bytes_per_second);
        let cheap_gap = (request_price / 1_000_000).min(cost.max_gap.into()) as u64;
        let mut chunks: Vec<_> = self
            .groups
            .iter()
            .zip(selected)
            .filter(|(_, keep)| **keep)
            .flat_map(|(g, _)| g.iter().map(Chunk::range).filter(|r| !r.is_empty()))
            .collect();
        chunks.sort_unstable_by_key(|r| r.start);
        let mut ranges: Vec<Range<u64>> = Vec::new();
        for r in chunks {
            if let Some(last) = ranges.last_mut()
                && r.start.saturating_sub(last.end) <= cheap_gap
            {
                last.end = last.end.max(r.end);
            } else {
                ranges.push(r);
            }
        }
        let bytes = self.footer.end - self.footer.start
            + ranges.iter().map(|r| r.end - r.start).sum::<u64>();
        let saved = self.length.saturating_sub(bytes);
        // Each candidate span adds one call relative to downloading the complete object.
        (u128::from(saved) * 1_000_000 > request_price * ranges.len() as u128).then_some(ranges)
    }
}

/// A missed or cross-span Parquet read is an error. Gaps never synthesize zeroes.
#[derive(Clone)]
pub(super) struct Chunks {
    length: u64,
    spans: Arc<[(u64, Bytes)]>,
}
impl Chunks {
    pub fn new(length: u64, spans: Vec<(u64, Bytes)>) -> Self {
        Self {
            length,
            spans: spans.into(),
        }
    }
    fn bytes_at(&self, start: u64) -> parquet::errors::Result<Bytes> {
        let index = self.spans.partition_point(|(pos, _)| *pos <= start);
        let (offset, bytes) = index
            .checked_sub(1)
            .and_then(|i| self.spans.get(i))
            .ok_or_else(|| ParquetError::EOF("unfetched Parquet offset".into()))?;
        let pos = usize::try_from(start - offset)
            .ok()
            .filter(|n| *n <= bytes.len())
            .ok_or_else(|| ParquetError::EOF("unfetched Parquet offset".into()))?;
        Ok(bytes.slice(pos..))
    }
}
impl Length for Chunks {
    fn len(&self) -> u64 {
        self.length
    }
}
impl ChunkReader for Chunks {
    type T = Cursor<Bytes>;
    fn get_read(&self, start: u64) -> parquet::errors::Result<Self::T> {
        Ok(Cursor::new(self.bytes_at(start)?))
    }
    fn get_bytes(&self, start: u64, length: usize) -> parquet::errors::Result<Bytes> {
        if length == 0 && start <= self.length {
            return Ok(Bytes::new());
        }
        let bytes = self.bytes_at(start)?;
        if length > bytes.len() {
            return Err(ParquetError::EOF(
                "range crosses unfetched Parquet bytes".into(),
            ));
        }
        Ok(bytes.slice(..length))
    }
}
