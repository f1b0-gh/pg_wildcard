// SPDX-License-Identifier: Apache-2.0
#![cfg(feature = "cold")]

use std::process::{Command, Output};

fn plan_legacy_groups(pattern: &str, options: &str) -> Output {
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
            "regex",
            "--view",
            "raw",
            "--pattern",
            pattern,
            "--range-sql",
            "on",
        ])
        .args(options.split_ascii_whitespace())
        .output()
        .unwrap()
}

#[test]
fn explicit_integer_clock_applies_time_with_a_gram_free_pattern() {
    let result = plan_legacy_groups(
        "[0-9]",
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
        "--start-ns -1",
        "--end-ns 1",
        "--start-ns 1 --end-ns 1",
        "--start-ns -1 --end-ns 9223372036854775808",
        "--start-ns -1 --end-ns 1 --unix-us-field-id 1",
        "--start-ns -1 --start-ns 0 --end-ns 1",
        "--start-ns 0 --end-ns 1 --start-us 0 --end-us 1 --unix-us-field-id 1",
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
        let result = plan_legacy_groups("[0-9]", options);
        assert!(!result.status.success(), "{options:?}");
        assert!(result.stdout.is_empty(), "{options:?}");
    }
}

#[test]
fn nanosecond_window_never_emits_coarse_guard_ranges() {
    for options in [
        "--start-ns 1791540000123456789 --end-ns 1791540000123456790",
        "--start-ns -1 --end-ns 0",
    ] {
        let output = plan_legacy_groups(".*", options);
        assert!(output.status.success());
        let plan: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(plan["full_scan"], true);
        assert_eq!(plan["files"], serde_json::json!([]));
        for (pattern, expected_ranges, expected_sql) in [
            ("powershell", serde_json::Value::Null, "1"),
            ("target", serde_json::json!([]), "0"),
        ] {
            let output = plan_legacy_groups(pattern, options);
            assert!(output.status.success());
            let plan: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(plan["full_scan"], false);
            let files = plan["files"].as_array().unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!(files[0]["ranges"], expected_ranges);
            assert_eq!(files[0]["range_sql"], expected_sql);
        }
    }
}
