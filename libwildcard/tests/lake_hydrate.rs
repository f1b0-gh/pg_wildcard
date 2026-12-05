// SPDX-License-Identifier: Apache-2.0
#![cfg(feature = "lake")]
use arrow_array::{ArrayRef, BinaryArray, Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use libwildcard::core::{Kind, View};
use libwildcard::lake::hydrate::*;
use libwildcard::puffin::rowgroup::{Binding, GuardType};
use parquet::arrow::ArrowWriter;
use std::collections::BTreeMap;
use std::io;
use std::ops::Range;
use std::sync::Arc;

fn parquet(rows: &[&[u8]], base: i64) -> Vec<u8> {
    parquet_with_ids(rows, |i| base + i as i64)
}

fn parquet_with_ids(rows: &[&[u8]], id: impl Fn(usize) -> i64) -> Vec<u8> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("raw", DataType::Binary, false),
        Field::new("wide", DataType::Binary, false),
    ]));
    let mut buffer = Vec::new();
    let mut w = ArrowWriter::try_new(&mut buffer, schema.clone(), None).unwrap();
    for (n, pair) in rows.chunks(2).enumerate() {
        let ids = Int64Array::from_iter_values((0..pair.len()).map(|r| id(2 * n + r)));
        let pad = (0..8192)
            .map(|i| ((i * 73 + n) % 251) as u8)
            .collect::<Vec<_>>();
        let arrays: Vec<ArrayRef> = vec![
            Arc::new(ids),
            Arc::new(BinaryArray::from_iter_values(pair.iter().copied())),
            Arc::new(BinaryArray::from_iter_values(pair.iter().map(|_| &pad))),
        ];
        w.write(&RecordBatch::try_new(schema.clone(), arrays).unwrap())
            .unwrap();
        w.flush().unwrap();
    }
    w.close().unwrap();
    buffer
}

#[derive(Default)]
struct Store {
    files: BTreeMap<String, Vec<u8>>,
    calls: Vec<(String, Range<u64>)>,
    fault: Option<usize>,
    mutate: Option<usize>,
}
impl RangeSource for Store {
    fn read_exact(&mut self, f: &Original, r: Range<u64>, to: &mut [u8]) -> io::Result<()> {
        self.calls.push((f.path.clone(), r.clone()));
        if self.fault == Some(self.calls.len()) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
        }
        let data = self.files.get(&f.path).unwrap();
        let returned = data
            .get(r.start as usize..r.end as usize)
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        to.copy_from_slice(returned);
        if self.mutate == Some(self.calls.len()) {
            to[0] ^= 1;
        }
        Ok(())
    }
}
fn fixture() -> (Snapshot, Store) {
    let binary: &[u8] = b"vpn-raw\0\xff";
    let rows: &[&[u8]] = &[
        b"ordinary",
        b"item",
        b"vpn-deleted",
        b"vpn-kept",
        b"none",
        b"utf8",
        b"timeout---overlong-keep",
        binary,
    ];
    let mut store = Store::default();
    let mut files = vec![];
    for (name, data, deletes) in [
        ("covered", parquet(rows, 5), vec![2]),
        ("uncovered", parquet(&[b"vpn-gap", b"other"], 55), vec![]),
    ] {
        files.push(Original {
            path: name.to_owned(),
            length: data.len() as u64,
            sha256: sha256(&data),
            deleted_positions: deletes,
        });
        store.files.insert(name.into(), data);
    }
    let snapshot = Snapshot {
        snapshot_id: 500,
        sequence_number: 4,
        occurrence_column: "id".into(),
        occurrence_field_id: None,
        binding: Binding {
            table_uuid: "00000000-0000-0000-0000-000000000001".into(),
            column: "raw".into(),
            column_field_id: 2,
            guard: "id".into(),
            guard_field_id: 1,
            guard_type: GuardType::Int64,
        },
        files,
    };
    (snapshot, store)
}
fn bind(s: &Snapshot, store: &mut Store) -> (Publication, Coverage) {
    let p = publish(
        s,
        &["covered".into()],
        &[View::Raw],
        12,
        store,
        Limits::default(),
    )
    .unwrap();
    let c = Coverage::open(&p.catalog, &sha256(&p.catalog), &p.puffin).unwrap();
    store.calls.clear();
    (p, c)
}
const CHEAP: ReadCost = ReadCost {
    bytes_per_second: 1 << 20,
    request_latency_us: 500,
    max_gap: 2048,
};
const EXPENSIVE: ReadCost = ReadCost {
    bytes_per_second: 1 << 30,
    request_latency_us: 1_000_000,
    max_gap: 2048,
};
fn find(
    s: &Snapshot,
    c: Option<&Coverage>,
    store: &mut Store,
    kind: Kind,
    p: &str,
    cost: ReadCost,
) -> Result<Scan, Error> {
    scan(
        s,
        c,
        Query {
            view: View::Raw,
            kind,
            pattern: p,
        },
        cost,
        Limits::default(),
        store,
    )
}

#[test]
fn complete_original_ids_and_ranges_match_exhaustive_parquet_scan() {
    let (s, mut st) = fixture();
    let (_, c) = bind(&s, &mut st);
    for (kind, p) in [
        (Kind::Wildcard, "vpn-*"),
        (Kind::Wildcard, "*timeout*"),
        (Kind::Wildcard, "*never*"),
        (Kind::Wildcard, "*"),
        (
            Kind::Regex {
                case_insensitive: false,
            },
            "vpn-[a-z]+",
        ),
        (Kind::Like, "%vpn%"),
        (Kind::Wildcard, "?"),
    ] {
        let reference = find(&s, None, &mut st, kind, p, CHEAP).unwrap();
        for cost in [CHEAP, EXPENSIVE] {
            st.calls.clear();
            let actual = find(&s, Some(&c), &mut st, kind, p, cost).unwrap();
            assert_eq!(actual.matches, reference.matches);
            assert!(
                st.calls
                    .iter()
                    .any(|(path, r)| path == "uncovered" && *r == (0..s.files[1].length))
            );
            if p == "vpn-*" {
                assert_eq!(
                    actual
                        .matches
                        .iter()
                        .map(|r| r.occurrence_id)
                        .collect::<Vec<_>>(),
                    [8, 12, 55]
                );
                assert_eq!(actual.matches[1].value, b"vpn-raw\0\xff");
                assert!(actual.stats.groups_decoded < reference.stats.groups_decoded);
                if cost.request_latency_us == CHEAP.request_latency_us {
                    assert_eq!(actual.stats.range_files, 1);
                    assert!(actual.stats.bytes < reference.stats.bytes);
                    assert!(
                        st.calls
                            .iter()
                            .filter(|(p, _)| p == "covered")
                            .all(|(_, r)| r.end - r.start < s.files[0].length)
                    );
                } else {
                    assert_eq!(actual.stats.whole_files, 2);
                }
            }
        }
    }
}

#[test]
fn stale_inventory_binding_and_replaced_bytes_widen_or_fail_closed() {
    let (mut s, mut st) = fixture();
    let (p, c) = bind(&s, &mut st);
    let mut corrupt = p.puffin.clone();
    corrupt[3] ^= 1;
    assert!(Coverage::open(&p.catalog, &sha256(&p.catalog), &corrupt).is_none());
    assert!(Coverage::open(&p.catalog, &[1; 32], &p.puffin).is_none());
    for stale in ["snapshot", "sequence", "schema", "file"] {
        let mut now = s.clone();
        match stale {
            "snapshot" => now.snapshot_id += 1,
            "sequence" => now.sequence_number += 1,
            "schema" => now.binding.column_field_id += 10,
            _ => {
                let new = parquet(&[b"timeout new", b"no", b"yes", b"last"], 66);
                now.files[0].length = new.len() as u64;
                now.files[0].sha256 = sha256(&new);
                st.files.insert("covered".into(), new);
            }
        }
        let a = find(&now, Some(&c), &mut st, Kind::Wildcard, "*timeout*", CHEAP).unwrap();
        assert_eq!(a.stats.whole_files, 2);
        assert_eq!(
            a.matches,
            find(&now, None, &mut st, Kind::Wildcard, "*timeout*", CHEAP)
                .unwrap()
                .matches
        );
        if stale == "file" {
            assert_eq!(a.matches[0].occurrence_id, 66);
        }
    }
    s.files[0].sha256 = [42; 32];
    assert!(find(&s, Some(&c), &mut st, Kind::Wildcard, "*", CHEAP).is_err());
}
#[test]
fn incomplete_range_corruption_and_query_budgets_are_errors() {
    let (s, mut st) = fixture();
    let (_, c) = bind(&s, &mut st);
    for bad in [1, 2] {
        st.calls.clear();
        st.mutate = Some(bad);
        assert!(find(&s, Some(&c), &mut st, Kind::Wildcard, "vpn-*", CHEAP).is_err());
    }
    st.mutate = None;
    st.calls.clear();
    let first = find(&s, Some(&c), &mut st, Kind::Wildcard, "vpn-*", CHEAP).unwrap();
    assert!(first.stats.requests > 1);
    st.calls.clear();
    st.fault = Some(first.stats.requests as usize);
    assert!(find(&s, Some(&c), &mut st, Kind::Wildcard, "vpn-*", CHEAP).is_err());
    st.fault = None;
    for limits in [
        Limits {
            requests: 1,
            ..Limits::default()
        },
        Limits {
            bytes: 64,
            ..Limits::default()
        },
        Limits {
            matches: 1,
            ..Limits::default()
        },
        Limits {
            result_bytes: 0,
            ..Limits::default()
        },
    ] {
        assert!(
            scan(
                &s,
                Some(&c),
                Query {
                    kind: Kind::Wildcard,
                    pattern: "vpn-*",
                    view: View::Raw
                },
                CHEAP,
                limits,
                &mut st
            )
            .is_err()
        );
    }
}

/// A real loopback server records the byte offsets observed outside the CLI process.
#[cfg(feature = "cold")]
#[test]
fn cli_reads_authoritative_http_ranges_and_rejects_wrong_content_range() {
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::process::Command;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};
    let (snap, store) = fixture();
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "wc-hydrate-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    fs::write(dir.join("snapshot"), serde_json::to_vec(&snap).unwrap()).unwrap();
    fs::write(dir.join("original"), &store.files["covered"]).unwrap();
    let exe = env!("CARGO_BIN_EXE_wc-lake");
    let pubn = Command::new(exe)
        .current_dir(&dir)
        .args([
            "publish-hydration",
            "--snapshot",
            "snapshot",
            "--out-dir",
            "publication",
            "--max-value-bytes",
            "12",
            "original=covered",
        ])
        .output()
        .unwrap();
    assert!(
        pubn.status.success(),
        "{}",
        String::from_utf8_lossy(&pubn.stderr)
    );
    let digest = String::from_utf8(pubn.stdout).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let broken = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (end, bad, seen) = (stop.clone(), broken.clone(), calls.clone());
    let server = thread::spawn(move || {
        for conn in listener.incoming() {
            let mut socket = conn.unwrap();
            if end.load(Ordering::Acquire) {
                break;
            }
            let mut reader = BufReader::new(&socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let path = line
                .split_whitespace()
                .nth(1)
                .unwrap()
                .trim_start_matches('/')
                .to_owned();
            let mut range = None;
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(r) = line.trim().strip_prefix("Range: bytes=") {
                    let (a, b) = r.split_once('-').unwrap();
                    range = Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
                }
            }
            let (a, b) = range.unwrap();
            let data = &store.files[&path];
            seen.lock().unwrap().push((path, a, b + 1));
            let wire = b - a + 1;
            let start = if bad.load(Ordering::Acquire) {
                a + 1
            } else {
                a
            };
            write!(socket,"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{b}/{}\r\nContent-Length: {wire}\r\nConnection: close\r\n\r\n",data.len()).unwrap();
            socket.write_all(&data[a..=b]).unwrap();
        }
    });
    let map = serde_json::json!({"covered":format!("http://{addr}/covered"),"uncovered":format!("http://{addr}/uncovered")});
    fs::write(dir.join("mappings"), serde_json::to_vec(&map).unwrap()).unwrap();
    let search = || {
        Command::new(exe)
            .current_dir(&dir)
            .args([
                "scan-groups",
                "--snapshot",
                "snapshot",
                "--coverage-dir",
                "publication",
                "--catalog-sha256",
                digest.trim(),
                "--readers",
                "1",
                "--sources",
                "mappings",
                "--pattern",
                "vpn-*",
                "--request-latency-us",
                "500",
                "--bytes-per-second",
                "1048576",
            ])
            .output()
            .unwrap()
    };
    let good = search();
    broken.store(true, Ordering::Release);
    let rejected = search();
    stop.store(true, Ordering::Release);
    drop(TcpStream::connect(addr).unwrap());
    server.join().unwrap();
    assert!(
        good.status.success(),
        "{}",
        String::from_utf8_lossy(&good.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&good.stdout).unwrap();
    assert_eq!(value["stats"]["range_files"], 1);
    assert_eq!(value["matches"][2]["occurrence_id"], 55);
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    let seen = calls.lock().unwrap();
    assert_eq!(
        seen.len() as u64,
        value["stats"]["requests"].as_u64().unwrap() + 1
    );
    assert!(
        seen.iter()
            .filter(|(p, _, _)| p == "covered")
            .all(|(_, a, b)| b - a < snap.files[0].length as usize)
    );
}

#[test]
fn parallel_files_share_budgets_and_preserve_physical_order() {
    struct Shared<'a>(
        &'a BTreeMap<String, Vec<u8>>,
        &'a std::sync::atomic::AtomicUsize,
    );
    impl RangeSource for Shared<'_> {
        fn read_exact(&mut self, f: &Original, r: Range<u64>, to: &mut [u8]) -> io::Result<()> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if f.path == "covered" {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            to.copy_from_slice(&self.0[&f.path][r.start as usize..r.end as usize]);
            Ok(())
        }
    }
    let (s, mut st) = fixture();
    let (_, c) = bind(&s, &mut st);
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let query = || Query {
        kind: Kind::Wildcard,
        pattern: "vpn-*",
        view: View::Raw,
    };
    let serial = find(&s, Some(&c), &mut st, Kind::Wildcard, "vpn-*", CHEAP).unwrap();
    let run = |limits| {
        scan_parallel(&s, Some(&c), query(), CHEAP, limits, 4, || {
            Shared(&st.files, &calls)
        })
    };
    let parallel = run(Limits::default()).unwrap();
    assert_eq!(parallel.matches, serial.matches);
    assert_eq!(parallel.stats, serial.stats);
    assert!(
        run(Limits {
            matches: 2,
            ..Limits::default()
        })
        .is_err()
    );
    calls.store(0, std::sync::atomic::Ordering::Relaxed);
    assert!(
        run(Limits {
            requests: parallel.stats.requests - 1,
            ..Limits::default()
        })
        .is_err()
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[test]
fn generated_substrings_preserve_membership_with_overlapping_or_null_guards() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("raw", DataType::Binary, false),
        Field::new("clock", DataType::Int64, true),
    ]));
    let mut buffer = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut buffer, schema.clone(), None).unwrap();
    let overflow = "x".repeat(90);
    let words = [
        "alpha",
        "βeta",
        "time-out",
        "bypass",
        "mixed CASE",
        overflow.as_str(),
        "xy%url",
    ];
    for group in 0..7 {
        let rr: Vec<_> = (0..4)
            .map(|row| words[(3 * group + row) % words.len()].as_bytes())
            .collect();
        let data: Vec<ArrayRef> = vec![
            Arc::new(Int64Array::from_iter_values(
                (0..4).map(|row| (4 * group + row) as i64),
            )),
            Arc::new(BinaryArray::from_iter_values(rr.iter().copied())),
            Arc::new(Int64Array::from(
                (0..4)
                    .map(|row| {
                        if group == 4 && row == 2 {
                            None
                        } else {
                            Some(((group + row) % 3) as i64)
                        }
                    })
                    .collect::<Vec<_>>(),
            )),
        ];
        writer
            .write(&RecordBatch::try_new(schema.clone(), data).unwrap())
            .unwrap();
        writer.flush().unwrap();
    }
    writer.close().unwrap();
    let (mut snap, mut store) = fixture();
    snap.files.truncate(1);
    snap.binding.guard = "clock".into();
    snap.binding.guard_field_id = 3;
    snap.occurrence_field_id = Some(1);
    snap.files[0].length = buffer.len() as u64;
    snap.files[0].sha256 = sha256(&buffer);
    store.files.insert("covered".into(), buffer);
    let (_, coverage) = bind(&snap, &mut store);
    for word in &words {
        let chars: Vec<_> = word.chars().take(6).collect();
        for start in 0..chars.len() {
            let end = (start + 3).min(chars.len());
            let frag: String = chars[start..end].iter().collect();
            for p in [format!("{frag}*"), format!("*{frag}*")] {
                let exact = find(&snap, None, &mut store, Kind::Wildcard, &p, CHEAP).unwrap();
                let reduced = find(
                    &snap,
                    Some(&coverage),
                    &mut store,
                    Kind::Wildcard,
                    &p,
                    CHEAP,
                )
                .unwrap();
                assert_eq!(exact.matches, reduced.matches, "pattern {p}");
            }
        }
    }
}

#[test]
fn physical_row_groups_prune_across_more_than_31_indexed_files() {
    let (mut snapshot, mut store) = fixture();
    let mut covered = vec!["covered".to_owned()];
    for n in 0..40 {
        let path = format!("ordinary-{n}");
        let bytes = parquet(&[b"ordinary", b"event"], 100 + 2 * n);
        snapshot.files.push(Original {
            path: path.clone(),
            length: bytes.len() as u64,
            sha256: sha256(&bytes),
            deleted_positions: vec![],
        });
        covered.push(path.clone());
        store.files.insert(path, bytes);
    }
    let publication = publish(
        &snapshot,
        &covered,
        &[View::Raw],
        12,
        &mut store,
        Limits::default(),
    )
    .unwrap();
    let coverage = Coverage::open(
        &publication.catalog,
        &sha256(&publication.catalog),
        &publication.puffin,
    )
    .unwrap();
    for (pattern, expected_ids) in [("vpn-*", vec![8, 12, 55]), ("*timeout*", vec![11])] {
        let full = find(
            &snapshot,
            None,
            &mut store,
            Kind::Wildcard,
            pattern,
            EXPENSIVE,
        )
        .unwrap();
        let pruned = find(
            &snapshot,
            Some(&coverage),
            &mut store,
            Kind::Wildcard,
            pattern,
            EXPENSIVE,
        )
        .unwrap();
        assert_eq!(pruned.matches, full.matches);
        assert_eq!(
            pruned
                .matches
                .iter()
                .map(|m| m.occurrence_id)
                .collect::<Vec<_>>(),
            expected_ids
        );
        eprintln!(
            "{pattern}: exhaustive={:?} physical={:?}",
            full.stats, pruned.stats
        );
        assert_eq!(pruned.stats.files_read, 2);
        assert!(pruned.stats.groups_decoded < full.stats.groups_decoded);
    }
}

#[test]
fn shared_guard_ranges_do_not_force_decoding_disjoint_physical_groups() {
    let (mut snapshot, mut store) = fixture();
    let data = parquet_with_ids(
        &[
            b"ordinary",
            b"normal",
            b"vpn-hit",
            b"normal",
            b"other",
            b"row",
        ],
        |i| [1, 100, 2, 99, 3, 98][i],
    );
    snapshot.files[0].length = data.len() as u64;
    snapshot.files[0].sha256 = sha256(&data);
    snapshot.files[0].deleted_positions.clear();
    store.files.insert("covered".into(), data);
    let (_, coverage) = bind(&snapshot, &mut store);
    let full = find(
        &snapshot,
        None,
        &mut store,
        Kind::Wildcard,
        "vpn-*",
        EXPENSIVE,
    )
    .unwrap();
    let pruned = find(
        &snapshot,
        Some(&coverage),
        &mut store,
        Kind::Wildcard,
        "vpn-*",
        EXPENSIVE,
    )
    .unwrap();
    assert_eq!(pruned.matches, full.matches);
    assert_eq!(
        pruned
            .matches
            .iter()
            .map(|m| m.occurrence_id)
            .collect::<Vec<_>>(),
        [2, 55]
    );
    assert_eq!(pruned.stats.groups_decoded, 2);
}

#[test]
fn refresh_reads_only_changed_immutable_bytes_and_applies_current_deletes() {
    let (mut snapshot, mut store) = fixture();
    let (_, old) = bind(&snapshot, &mut store);
    snapshot.snapshot_id += 1;
    snapshot.sequence_number += 1;
    snapshot.files[0].deleted_positions = vec![3];
    let paths = vec!["uncovered".to_owned(), "covered".to_owned()];
    let published = publish_with_coverage(
        &snapshot,
        &paths,
        &[View::Raw],
        12,
        &mut store,
        Limits::default(),
        Some(&old),
    )
    .unwrap();
    assert_eq!(
        store
            .calls
            .iter()
            .map(|(p, _)| p.as_str())
            .collect::<Vec<_>>(),
        ["uncovered"]
    );
    let admitted = Coverage::open(
        &published.catalog,
        &sha256(&published.catalog),
        &published.puffin,
    )
    .unwrap();
    let exact = find(
        &snapshot,
        None,
        &mut store,
        Kind::Wildcard,
        "vpn-*",
        EXPENSIVE,
    )
    .unwrap();
    let matches = find(
        &snapshot,
        Some(&admitted),
        &mut store,
        Kind::Wildcard,
        "vpn-*",
        EXPENSIVE,
    )
    .unwrap();
    assert_eq!(matches.matches, exact.matches);
    assert_eq!(
        matches
            .matches
            .iter()
            .map(|m| m.occurrence_id)
            .collect::<Vec<_>>(),
        [7, 12, 55]
    );

    let changed = parquet(&[b"ordinary", b"new-timeout"], 80);
    snapshot.files[1].length = changed.len() as u64;
    snapshot.files[1].sha256 = sha256(&changed);
    store.files.insert("uncovered".into(), changed);
    store.calls.clear();
    let p = publish_with_coverage(
        &snapshot,
        &paths,
        &[View::Raw],
        12,
        &mut store,
        Limits::default(),
        Some(&admitted),
    )
    .unwrap();
    assert_eq!(
        store
            .calls
            .iter()
            .map(|(p, _)| p.as_str())
            .collect::<Vec<_>>(),
        ["uncovered"]
    );
    let new = Coverage::open(&p.catalog, &sha256(&p.catalog), &p.puffin).unwrap();
    let matched = find(
        &snapshot,
        Some(&new),
        &mut store,
        Kind::Wildcard,
        "*timeout*",
        EXPENSIVE,
    )
    .unwrap();
    assert_eq!(
        matched
            .matches
            .iter()
            .map(|m| m.occurrence_id)
            .collect::<Vec<_>>(),
        [11, 81]
    );
    store.calls.clear();
    publish_with_coverage(
        &snapshot,
        &paths,
        &[View::Raw],
        12,
        &mut store,
        Limits {
            requests: 0,
            bytes: 0,
            ..Limits::default()
        },
        Some(&new),
    )
    .unwrap();
    assert!(store.calls.is_empty());
    assert!(
        publish_with_coverage(
            &snapshot,
            &paths,
            &[View::Lower],
            12,
            &mut store,
            Limits {
                requests: 0,
                ..Limits::default()
            },
            Some(&new)
        )
        .is_err()
    );
}
