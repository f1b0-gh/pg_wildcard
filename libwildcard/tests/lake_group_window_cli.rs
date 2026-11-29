// SPDX-License-Identifier: Apache-2.0
#![cfg(feature = "cold")]

use std::path::Path;
use std::process::{Command, Output};

const TABLE_UUID: &str = "3e4d06de-1115-461a-8dbf-b0ed0bb444b2";

fn plan_legacy_groups(mode: &str, options: &str) -> Output {
    plan_legacy_pattern(mode, "regex", "raw", "[0-9]", options)
}

fn plan_legacy_pattern(mode: &str, kind: &str, view: &str, pattern: &str, options: &str) -> Output {
    let legacy = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/legacy-v1.puffin");
    plan_pattern(&legacy, mode, kind, view, pattern, options)
}

fn plan_pattern(
    path: &Path,
    mode: &str,
    kind: &str,
    view: &str,
    pattern: &str,
    options: &str,
) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wc-lake"))
        .arg("plan-groups")
        .arg(path)
        .args([
            "--table-uuid",
            TABLE_UUID,
            "--column",
            "message",
            "--field-id",
            "2",
            "--guard",
            "id",
            "--guard-field-id",
            "1",
            "--kind",
            kind,
            "--view",
            view,
            "--pattern",
            pattern,
            "--range-sql",
            mode,
        ])
        .args(options.split_ascii_whitespace())
        .output()
        .unwrap()
}

#[test]
fn group_search_widens_after_31_files_or_128_merged_ranges_and_retains_exact_re2() {
    use libwildcard::core::View;
    use libwildcard::puffin::ngram::NgramIndexBuilder;
    use libwildcard::puffin::rowgroup::{Binding, DataFile, Group, GroupIndex, GuardType};

    let dir = std::env::temp_dir().join(format!("wc-group-limits-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("groups.puffin");
    let binding = Binding {
        table_uuid: TABLE_UUID.into(),
        column: "message".into(),
        column_field_id: 2,
        guard: "id".into(),
        guard_field_id: 1,
        guard_type: GuardType::Int64,
    };
    // The two-tick window selects just the first of 31/32 files. The single-file
    // cases keep all groups and isolate the range limit after adjacent ticks merge.
    for (file_count, ranges_per_file, end_us, full_scan) in [
        (31, 1, 2, false),
        (32, 1, 2, true),
        (1, 128, 400, false),
        (1, 129, 400, true),
    ] {
        let mut grams = NgramIndexBuilder::new(&[View::Raw], 32);
        let mut files = Vec::new();
        let mut groups = Vec::new();
        for file in 0..file_count {
            files.push(DataFile {
                path: format!("p{file}"),
                groups: 2 * ranges_per_file,
            });
            for ordinal in 0..2 * ranges_per_file {
                let tick = i64::from(3 * (file * ranges_per_file + ordinal / 2) + ordinal % 2);
                groups.push(Group {
                    file,
                    ordinal,
                    bounds: Some((tick, tick)),
                });
                let group = grams.add_file(&(groups.len() - 1).to_string());
                grams.add_value(group, b"target7");
            }
        }
        let index = GroupIndex::new(binding.clone(), files, groups, grams.finish(), 32).unwrap();
        std::fs::write(&path, index.write(42, 1).unwrap()).unwrap();
        let options = format!("--start-us 0 --end-us {end_us} --unix-us-field-id 1");
        let plan = |mode| {
            let output = plan_pattern(&path, mode, "regex", "raw", "target[0-9]", &options);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
        };
        let raw = plan("off");
        let search = plan("search");
        assert_eq!(
            raw["full_scan"], full_scan,
            "{file_count} files, {ranges_per_file} ranges"
        );
        assert_eq!(search["full_scan"], full_scan);
        assert_eq!(search["match_sql"], "match(message, 'target[0-9]')");
        if full_scan {
            assert_eq!(raw["files"], serde_json::json!([]));
            assert_eq!(search["branches"], serde_json::json!(["1"]));
        } else {
            let files = raw["files"].as_array().unwrap();
            assert_eq!(files.len(), file_count as usize);
            let ranges: Vec<_> = (0..ranges_per_file).map(|i| [3 * i, 3 * i + 1]).collect();
            assert_eq!(files[0]["ranges"], serde_json::json!(ranges));
            assert!(
                files[1..]
                    .iter()
                    .all(|f| f["ranges"] == serde_json::json!([]))
            );
            let branches = search["branches"].as_array().unwrap();
            assert_eq!(branches.len(), 2);
            assert!(branches[0].as_str().unwrap().starts_with("_path NOT IN ("));
            let covered = branches[1].as_str().unwrap();
            assert!(covered.starts_with("_path IN ('p0') AND ("));
            assert_eq!(covered.matches(" BETWEEN ").count(), ranges.len());
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn explicit_integer_clock_applies_time_with_a_gram_free_pattern() {
    let result = plan_legacy_groups(
        "on",
        "--start-us -9223372036854775808 --end-us -9223372036854775807 --unix-us-field-id 1",
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let plan: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(plan["full_scan"], false);
    let files = plan["files"].as_array().unwrap();
    assert!(!files.is_empty());
    assert!(files.iter().all(|f| f["range_sql"] == "0"));
}

#[test]
fn invalid_window_or_unbound_integer_clock_fails_without_emitting_guards() {
    for options in [
        "--start-us -1",
        "--end-us 1",
        "--start-us -1 --end-us 1",
        "--unix-us-field-id 1",
        "--start-us -1 --end-us 1 --unix-us-field-id 2",
        "--start-us 1 --end-us 1 --unix-us-field-id 1",
        "--start-us 1 --end-us -1 --unix-us-field-id 1",
        "--start-us -1 --end-us 9223372036854775808 --unix-us-field-id 1",
        "--start-us -1 --start-us 0 --end-us 1 --unix-us-field-id 1",
    ] {
        let result = plan_legacy_groups("on", options);
        assert!(!result.status.success(), "{options:?}");
        assert!(result.stdout.is_empty(), "{options:?}");
    }
}

#[test]
fn branches_retain_unlisted_paths_and_widen_when_there_is_no_plan() {
    let outside = plan_legacy_groups("branches", "--start-us -2 --end-us -1 --unix-us-field-id 1");
    assert!(
        outside.status.success(),
        "{}",
        String::from_utf8_lossy(&outside.stderr)
    );
    let plan: serde_json::Value = serde_json::from_slice(&outside.stdout).unwrap();
    let branches = plan["branches"].as_array().unwrap();
    assert_eq!(branches.len(), 1);
    assert!(branches[0].as_str().unwrap().starts_with("_path NOT IN ("));
    let unrestricted = plan_legacy_groups("branches", "");
    assert!(unrestricted.status.success());
    let plan: serde_json::Value = serde_json::from_slice(&unrestricted.stdout).unwrap();
    assert_eq!(plan["branches"], serde_json::json!(["1"]));
    assert_eq!(plan["full_scan"], true);
    assert_eq!(plan["files"], serde_json::json!([]));
}

#[test]
fn search_keeps_the_exact_view_and_pattern_when_pruning_widens() {
    let result = plan_legacy_pattern("search", "iregex", "decoded", "[a-z]'", "");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let plan: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(
        plan,
        serde_json::json!({
            "full_scan": true,
            "branches": ["1"],
            "match_sql": r"match(lower(decodeURLComponent(message)), '(?i)[a-z]\'')",
        })
    );
}

#[test]
fn search_applies_the_same_window_branches_without_per_file_json() {
    let options = "--start-us -2 --end-us -1 --unix-us-field-id 1";
    let branches = plan_legacy_groups("branches", options);
    let search = plan_legacy_groups("search", options);
    assert!(branches.status.success() && search.status.success());
    let prior: serde_json::Value = serde_json::from_slice(&branches.stdout).unwrap();
    let plan: serde_json::Value = serde_json::from_slice(&search.stdout).unwrap();
    assert_eq!(
        plan,
        serde_json::json!({
            "full_scan": false,
            "branches": prior["branches"],
            "match_sql": "match(message, '[0-9]')",
        })
    );

    let invalid = plan_legacy_pattern("search", "regex", "decoded", "(?=x)", "");
    assert!(!invalid.status.success() && invalid.stdout.is_empty());
}
