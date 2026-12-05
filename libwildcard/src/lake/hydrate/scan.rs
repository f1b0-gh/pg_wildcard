// SPDX-License-Identifier: Apache-2.0
use super::layout::{Chunks, Layout, trailer};
use super::*;
use crate::core::{Matcher, verify::MatchCache};
use crate::lake::input::{self, checked_metadata};
use arrow_array::{Array, BinaryViewArray, Int64Array, StringViewArray};
use arrow_schema::DataType;
use parquet::arrow::{
    ProjectionMask,
    arrow_reader::{ArrowReaderMetadata, ParquetRecordBatchReaderBuilder},
};
use parquet::file::reader::ChunkReader;
use std::io::Cursor;

/// Position is zero-based in the pinned file. File ordinal indexes the caller's snapshot inventory.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Match {
    pub file: usize,
    pub position: u64,
    pub occurrence_id: i64,
    pub value: Vec<u8>,
}
#[derive(Debug, Default, Serialize)]
pub struct Scan {
    pub matches: Vec<Match>,
    pub stats: Stats,
}

pub(super) fn columns(meta: &ArrowReaderMetadata, s: &Snapshot) -> Result<[usize; 2], LakeError> {
    let schema = meta.schema();
    let value = schema
        .index_of(&s.binding.column)
        .map_err(|_| LakeError::Invalid("search column absent"))?;
    let id = schema
        .index_of(&s.occurrence_column)
        .map_err(|_| LakeError::Invalid("occurrence column absent"))?;
    if schema.field(id).data_type() != &DataType::Int64
        || !matches!(
            schema.field(value).data_type(),
            DataType::Utf8View | DataType::BinaryView
        )
    {
        return Err(LakeError::Invalid("search/occurrence type"));
    }
    let schema = meta.metadata().file_metadata().schema_descr();
    for col in schema.columns() {
        let field = col.self_type().get_basic_info();
        if field.has_id()
            && (col.path().parts() == [s.binding.column.as_str()]
                && field.id() != s.binding.column_field_id
                || (col.path().parts() == [s.occurrence_column.as_str()]
                    && Some(field.id()) != s.id_field())
                || col.path().parts() == [s.binding.guard.as_str()]
                    && field.id() != s.binding.guard_field_id)
        {
            return Err(LakeError::Invalid(
                "physical field id differs from snapshot",
            ));
        }
    }
    Ok([value, id])
}

/// GroupIndex validates the physical (file, ordinal) of each posting when opened.
fn group_masks<'a>(coverage: &'a Coverage, matcher: &Matcher) -> BTreeMap<&'a str, Vec<bool>> {
    let index = &coverage.index;
    let selected = index.grams().candidate_ordinals(matcher);
    let mut masks: Vec<_> = index
        .files()
        .iter()
        .map(|f| vec![selected.is_none(); f.groups as usize])
        .collect();
    if let Some(selected) = selected {
        for ordinal in selected {
            let group = &index.groups()[ordinal as usize];
            masks[group.file as usize][group.ordinal as usize] = true;
        }
    }
    index
        .files()
        .iter()
        .map(|f| f.path.as_str())
        .zip(masks)
        .collect()
}

struct SourceData {
    chunks: Chunks,
    footer: Bytes,
    footer_start: u64,
}
impl SourceData {
    fn full(f: &Original, b: Bytes) -> Result<Self, LakeError> {
        if b.get(..4) != Some(b"PAR1") {
            return Err(LakeError::Invalid("original Parquet magic"));
        }
        let start = trailer(f.length, &b)?;
        Ok(Self {
            footer: b.slice(start as usize..b.len() - 8),
            chunks: Chunks::new(f.length, vec![(0, b)]),
            footer_start: start,
        })
    }
    fn ranges(
        source: &mut impl RangeSource,
        f: &Original,
        layout: &Layout,
        ranges: &[Range<u64>],
        selected: &[bool],
        stats: &mut Stats,
        limits: Limits,
    ) -> Result<Self, LakeError> {
        let footer = fetch(source, f, layout.footer.range(), stats, limits)?;
        if sha256(&footer) != layout.footer.sha256
            || trailer(f.length, &footer)? != layout.footer.start
        {
            return Err(LakeError::Invalid("original Parquet footer digest"));
        }
        let mut bytes = Vec::with_capacity(ranges.len());
        for r in ranges {
            bytes.push((r.start, fetch(source, f, r.clone(), stats, limits)?));
        }
        let chunks = Chunks::new(f.length, bytes);
        let mut verified = Vec::new();
        for (g, _) in layout
            .groups
            .iter()
            .zip(selected)
            .filter(|(_, keep)| **keep)
        {
            for c in g {
                let b = if c.start == c.end {
                    Bytes::new()
                } else {
                    chunks.get_bytes(c.start, (c.end - c.start) as usize)?
                };
                if sha256(&b) != c.sha256 {
                    return Err(LakeError::Invalid("original Parquet column digest"));
                }
                if !b.is_empty() {
                    verified.push((c.start, b));
                }
            }
        }
        verified.sort_unstable_by_key(|(start, _)| *start);
        Ok(Self {
            chunks: Chunks::new(f.length, verified),
            footer: footer.slice(..footer.len() - 8),
            footer_start: layout.footer.start,
        })
    }
}

struct Search<'a> {
    snapshot: &'a Snapshot,
    matcher: &'a Matcher,
    cache: MatchCache,
    limits: Limits,
    result: Scan,
    budget: &'a OutputBudget,
}

struct OutputBudget(std::sync::Mutex<(usize, usize)>);
impl OutputBudget {
    fn charge(&self, len: usize, limits: Limits) -> Result<(), LakeError> {
        let mut used = self
            .0
            .lock()
            .map_err(|_| LakeError::Invalid("query budget unavailable"))?;
        if used.0 >= limits.matches {
            return Err(LakeError::Limit("verified result count"));
        }
        used.1 = used
            .1
            .checked_add(len)
            .filter(|n| *n <= limits.result_bytes)
            .ok_or(LakeError::Limit("verified result bytes"))?;
        used.0 += 1;
        Ok(())
    }
}
impl Search<'_> {
    fn decode(
        &mut self,
        data: SourceData,
        number: usize,
        selected: Option<&[bool]>,
    ) -> Result<(), LakeError> {
        let s = self.snapshot;
        let f = &s.files[number];
        let enabled = |i: usize| selected.is_none_or(|g| g.get(i) == Some(&true));
        let meta = checked_metadata(
            &data.footer,
            data.footer_start,
            &[&s.binding.column, &s.occurrence_column],
            |idx, r, pages| {
                if !enabled(idx) || r.is_empty() {
                    return Ok(0);
                }
                let b = data.chunks.get_bytes(r.start, (r.end - r.start) as usize)?;
                input::inspect_pages(&mut Cursor::new(b), 0, r.end - r.start, pages)
            },
        )?;
        let cols = columns(&meta, s)?;
        if selected.is_some_and(|g| g.len() != meta.metadata().num_row_groups()) {
            return Err(LakeError::Invalid("original row group count"));
        }
        let schema = meta.metadata().file_metadata().schema_descr();
        let mask = ProjectionMask::roots(schema, cols);
        let mut offset = 0u64;
        for (i, g) in meta.metadata().row_groups().iter().enumerate() {
            let start = offset;
            offset = offset
                .checked_add(g.num_rows() as u64)
                .ok_or(LakeError::Limit("file rows"))?;
            if !enabled(i) {
                continue;
            }
            self.result.stats.groups_decoded += 1;
            let builder = ParquetRecordBatchReaderBuilder::new_with_metadata(
                data.chunks.clone(),
                meta.clone(),
            )
            .with_projection(mask.clone())
            .with_row_groups(vec![i])
            .with_batch_size(8192);
            let mut pos = start;
            for batch in input::batches(builder)? {
                let batch = batch?;
                let values = batch
                    .column_by_name(&s.binding.column)
                    .ok_or(LakeError::Invalid("original values absent"))?;
                let ids = batch
                    .column_by_name(&s.occurrence_column)
                    .and_then(|a| a.as_any().downcast_ref::<Int64Array>())
                    .ok_or(LakeError::Invalid("original ids absent"))?;
                let string = values.as_any().downcast_ref::<StringViewArray>();
                let binary = values.as_any().downcast_ref::<BinaryViewArray>();
                for row in 0..batch.num_rows() {
                    let physical = pos;
                    pos += 1;
                    if f.deleted_positions.binary_search(&physical).is_ok() || values.is_null(row) {
                        continue;
                    }
                    let raw = if let Some(a) = string {
                        a.value(row).as_bytes()
                    } else if let Some(a) = binary {
                        a.value(row)
                    } else {
                        return Err(LakeError::Invalid("invalid original value type"));
                    };
                    self.result.stats.rows_checked += 1;
                    if self.matcher.is_match_with(&mut self.cache, raw) {
                        if ids.is_null(row) {
                            return Err(LakeError::Invalid("null occurrence id"));
                        }
                        self.budget.charge(raw.len(), self.limits)?;
                        self.result.matches.push(Match {
                            file: number,
                            position: physical,
                            occurrence_id: ids.value(row),
                            value: raw.to_vec(),
                        });
                    }
                }
            }
            if pos != offset {
                return Err(LakeError::Invalid("incomplete original row group"));
            }
        }
        if f.deleted_positions.last().is_some_and(|p| *p >= offset) {
            return Err(LakeError::Invalid("delete outside original file"));
        }
        Ok(())
    }
}

enum Access<'a> {
    Whole,
    Ranges(&'a Layout, Vec<Range<u64>>),
}
struct Job<'a> {
    file: usize,
    selected: Option<Vec<bool>>,
    access: Access<'a>,
}
struct Prepared<'a> {
    snapshot: &'a Snapshot,
    matcher: Matcher,
    jobs: Vec<Job<'a>>,
    limits: Limits,
    budget: OutputBudget,
}
impl<'a> Prepared<'a> {
    fn new(
        snapshot: &'a Snapshot,
        coverage: Option<&'a Coverage>,
        query: Query<'_>,
        cost: ReadCost,
        limits: Limits,
    ) -> Result<Self, Error> {
        snapshot.validate()?;
        if cost.bytes_per_second == 0
            || cost.request_latency_us > 60_000_000
            || cost.bytes_per_second > 1 << 50
        {
            return Err(LakeError::Invalid("storage pricing").into());
        }
        let matcher = Matcher::new(query.kind, query.pattern, query.view)?;
        let coverage = coverage.filter(|c| {
            c.catalog.snapshot == snapshot.snapshot_id
                && c.catalog.sequence == snapshot.sequence_number
                && c.catalog.occurrence_column == snapshot.occurrence_column
                && Some(c.catalog.occurrence_field_id) == snapshot.id_field()
                && c.index.binding() == &snapshot.binding
        });
        let mut masks = coverage
            .map(|c| group_masks(c, &matcher))
            .unwrap_or_default();
        let mut jobs = vec![];
        let (mut requests, mut bytes) = (0u32, 0u64);
        for (number, file) in snapshot.files.iter().enumerate() {
            let layout = coverage
                .and_then(|c| c.catalog.files.get(&file.path))
                .filter(|l| l.digest == file.sha256 && l.length == file.length);
            let selected = layout.and_then(|_| masks.remove(file.path.as_str()));
            if selected.as_ref().is_some_and(|s| !s.iter().any(|g| *g)) {
                continue;
            }
            let priced = layout
                .zip(selected.as_deref())
                .and_then(|(layout, gs)| layout.ranges(gs, cost).map(|r| (layout, r)));
            let (access, n, len) = match priced {
                Some((l, r)) => {
                    let len = l.footer.end - l.footer.start
                        + r.iter().map(|r| r.end - r.start).sum::<u64>();
                    let n = r.len() as u32 + 1;
                    (Access::Ranges(l, r), n, len)
                }
                None => (Access::Whole, 1, file.length),
            };
            requests = requests
                .checked_add(n)
                .filter(|n| *n <= limits.requests)
                .ok_or(LakeError::Limit("source request budget"))?;
            bytes = bytes
                .checked_add(len)
                .filter(|n| *n <= limits.bytes)
                .ok_or(LakeError::Limit("source byte budget"))?;
            jobs.push(Job {
                file: number,
                selected,
                access,
            });
        }
        Ok(Self {
            snapshot,
            matcher,
            jobs,
            limits,
            budget: OutputBudget(std::sync::Mutex::default()),
        })
    }
    fn worker(&self) -> Search<'_> {
        Search {
            snapshot: self.snapshot,
            matcher: &self.matcher,
            cache: self.matcher.create_cache(),
            limits: self.limits,
            result: Scan::default(),
            budget: &self.budget,
        }
    }
}
impl Search<'_> {
    fn read(&mut self, job: &Job<'_>, source: &mut impl RangeSource) -> Result<(), LakeError> {
        let file = &self.snapshot.files[job.file];
        let stats = &mut self.result.stats;
        stats.files_read += 1;
        let data = match &job.access {
            Access::Ranges(layout, ranges) => {
                stats.range_files += 1;
                SourceData::ranges(
                    source,
                    file,
                    layout,
                    ranges,
                    job.selected
                        .as_deref()
                        .ok_or(LakeError::Invalid("unplanned source ranges"))?,
                    stats,
                    self.limits,
                )?
            }
            Access::Whole => {
                stats.whole_files += 1;
                SourceData::full(file, whole(source, file, stats, self.limits)?)?
            }
        };
        self.decode(data, job.file, job.selected.as_deref())
    }
}
/// Returns matches only after all admitted reads, hashes, decompression and exact checks succeed.
pub fn scan(
    snapshot: &Snapshot,
    coverage: Option<&Coverage>,
    query: Query<'_>,
    cost: ReadCost,
    limits: Limits,
    source: &mut impl RangeSource,
) -> Result<Scan, Error> {
    let ready = Prepared::new(snapshot, coverage, query, cost, limits)?;
    let mut worker = ready.worker();
    for job in &ready.jobs {
        worker.read(job, source)?;
    }
    Ok(worker.result)
}

/// Scan independent files with 1–8 bounded readers. Each worker owns a transport,
/// one file's buffers and its matcher scratch. All workers share one query budget.
pub fn scan_parallel<S: RangeSource>(
    snapshot: &Snapshot,
    coverage: Option<&Coverage>,
    query: Query<'_>,
    cost: ReadCost,
    limits: Limits,
    readers: usize,
    source: impl Fn() -> S + Sync,
) -> Result<Scan, Error> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    if !(1..=8).contains(&readers) {
        return Err(LakeError::Limit("source readers must be 1..8").into());
    }
    let ready = Prepared::new(snapshot, coverage, query, cost, limits)?;
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let mut handles = vec![];
        let mut failed = None;
        for _ in 0..readers.min(ready.jobs.len()) {
            let task = std::thread::Builder::new().spawn_scoped(scope, || {
                let mut s = source();
                let mut worker = ready.worker();
                while let Some(job) = ready.jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if let Err(e) = worker.read(job, &mut s) {
                        next.store(ready.jobs.len(), Ordering::Relaxed);
                        return Err(e);
                    }
                }
                Ok(worker.result)
            });
            match task {
                Ok(h) => handles.push(h),
                Err(e) => {
                    next.store(ready.jobs.len(), Ordering::Relaxed);
                    failed = Some(e.into());
                    break;
                }
            }
        }
        let mut result = Scan::default();
        for handle in handles {
            match handle
                .join()
                .unwrap_or(Err(LakeError::Invalid("hydration worker panicked")))
            {
                Ok(part) if failed.is_none() => {
                    let (a, b) = (&mut result.stats, part.stats);
                    a.requests += b.requests;
                    a.bytes += b.bytes;
                    a.files_read += b.files_read;
                    a.whole_files += b.whole_files;
                    a.range_files += b.range_files;
                    a.groups_decoded += b.groups_decoded;
                    a.rows_checked += b.rows_checked;
                    result.matches.extend(part.matches);
                }
                Err(e) => {
                    next.store(ready.jobs.len(), Ordering::Relaxed);
                    failed.get_or_insert(e);
                }
                Ok(_) => {}
            }
        }
        if let Some(e) = failed {
            return Err(e.into());
        }
        result
            .matches
            .sort_unstable_by_key(|r| (r.file, r.position));
        Ok(result)
    })
}
