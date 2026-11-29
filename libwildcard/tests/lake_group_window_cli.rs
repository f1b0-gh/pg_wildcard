// SPDX-License-Identifier: Apache-2.0
#![cfg(feature = "cold")]

use std::process::{Command, Output};

fn plan_legacy_groups(mode: &str, options: &str) -> Output {
    plan_legacy_pattern(mode, "regex", "raw", "[0-9]", options)
}

fn plan_legacy_pattern(mode: &str, kind: &str, view: &str, pattern: &str, options: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wc-lake"))
        .args([
            "plan-groups",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/legacy-v1.puffin"
            ),
            "--table-uuid",
            "3e4d06de-1115-461a-8dbf-b0ed0bb444b2",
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
