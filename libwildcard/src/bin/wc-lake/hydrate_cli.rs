// SPDX-License-Identifier: Apache-2.0
use crate::{Args, read_file_limited};
use libwildcard::lake::hydrate::*;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;

struct Sources(BTreeMap<String, String>);
impl RangeSource for &Sources {
    fn read_exact(&mut self, f: &Original, range: Range<u64>, to: &mut [u8]) -> io::Result<()> {
        let path = self
            .0
            .get(f.path.as_str())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no local source mapping"))?;
        if path.starts_with("http://") || path.starts_with("https://") {
            return super::hydrate_http::read(path, f.length, range, to);
        }
        let mut file = File::open(path)?;
        if file.metadata()?.len() != f.length {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "original length mismatch",
            ));
        }
        file.seek(SeekFrom::Start(range.start))?;
        file.read_exact(to)
    }
}

fn artifact(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let mut out = File::create_new(dir.join(name))?;
    out.write_all(bytes)?;
    out.sync_all()
}

pub(super) fn run(cmd: &str, args: &Args) -> Result<(), String> {
    let raw = read_file_limited(args.get("snapshot")?, 8 << 20)?;
    let snapshot: Snapshot = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    snapshot.validate().map_err(|e| e.to_string())?;
    let mut source = Sources(if let Some(p) = args.opt.get("sources") {
        serde_json::from_slice(&read_file_limited(p, 2 << 20)?).map_err(|e| e.to_string())?
    } else {
        BTreeMap::new()
    });
    if source
        .0
        .keys()
        .any(|p| !snapshot.files.iter().any(|f| &f.path == p))
    {
        return Err("unknown file in source mappings".into());
    }
    for mapping in &args.pos {
        let (local, path) = mapping.split_once('=').ok_or("expected LOCAL=LAKE_PATH")?;
        if source.0.insert(path.to_owned(), local.to_owned()).is_some()
            || !snapshot.files.iter().any(|f| f.path == path)
        {
            return Err("duplicate or unknown source mapping".into());
        }
    }
    let defaults = Limits::default();
    let limits = Limits {
        requests: args.num("max-requests", defaults.requests)?,
        bytes: args.num("max-read-bytes", defaults.bytes)?,
        matches: args.num("max-matches", defaults.matches)?,
        result_bytes: args.num("max-result-bytes", defaults.result_bytes)?,
    };
    let coverage = match (args.opt.get("coverage-dir"), args.opt.get("catalog-sha256")) {
        (None, None) => None,
        (Some(dir), Some(hash)) => {
            let hash = parse_hash(hash).ok_or("invalid --catalog-sha256")?;
            let dir = Path::new(dir);
            let read = |name: &str, n| {
                dir.join(name)
                    .to_str()
                    .and_then(|p| read_file_limited(p, n).ok())
            };
            read("catalog.json", MAX_CATALOG_BYTES)
                .zip(read(
                    "groups.puffin",
                    libwildcard::puffin::rowgroup::MAX_FILE_BYTES,
                ))
                .and_then(|(catalog, puffin)| Coverage::open(&catalog, &hash, &puffin))
        }
        _ => return Err("supply both --coverage-dir and --catalog-sha256".into()),
    };
    if cmd == "publish-hydration" {
        let covered = source.0.keys().map(|p| p.to_string()).collect::<Vec<_>>();
        let views = args
            .get("views")
            .unwrap_or("raw")
            .split(',')
            .map(str::parse)
            .collect::<Result<Vec<_>, _>>()?;
        let pubn = publish_with_coverage(
            &snapshot,
            &covered,
            &views,
            args.num("max-value-bytes", 8192)?,
            &mut &source,
            limits,
            coverage.as_ref(),
        )
        .map_err(|e| e.to_string())?;
        let dir = Path::new(args.get("out-dir")?);
        std::fs::create_dir(dir).map_err(|e| e.to_string())?;
        artifact(dir, "groups.puffin", &pubn.puffin)
            .and_then(|_| artifact(dir, "catalog.json", &pubn.catalog))
            .map_err(|e| e.to_string())?;
        println!("{}", format_hash(&sha256(&pubn.catalog)));
        return Ok(());
    }
    let query = Query {
        pattern: args.get("pattern")?,
        kind: args.get("kind").unwrap_or("wildcard").parse()?,
        view: args.get("view").unwrap_or("raw").parse()?,
    };
    let cost = ReadCost {
        bytes_per_second: args.num("bytes-per-second", 1 << 30)?,
        request_latency_us: args.num("request-latency-us", 1000)?,
        max_gap: args.num("max-gap", 2048)?,
    };
    let result = scan_parallel(
        &snapshot,
        coverage.as_ref(),
        query,
        cost,
        limits,
        args.num("readers", 4)?,
        || &source,
    )
    .map_err(|e| e.to_string())?;
    serde_json::to_writer(io::stdout().lock(), &result).map_err(|e| e.to_string())
}
