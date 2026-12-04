// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
use libwildcard::quickwit::Generation;
use serde_json::json;
use wildcard_quickwit_client::IndexBinding;

#[test]
fn rejects_metadata_from_another_generation_or_an_unsearchable_key_field() {
    let g = Generation {
        snapshot: "snapshot".into(),
        source_digest: [1; 32],
        source_field: "message".into(),
        index_uid: "logs:01".into(),
        mapping_uid: "m".into(),
    };
    let meta = json!({"index_uid":"logs:01","index_config":{"index_id":"logs","index_uri":"s3://logs/1","doc_mapping":{"doc_mapping_uid":"m","field_mappings":[{"name":"occurrence_id","type":"i64","fast":true},{"name":"overflow","type":"bool"},{"name":"keys","type":"array<text>","tokenizer":"raw"}]}}});
    assert!(IndexBinding::from_metadata(&g, &meta).is_ok());
    let mut bad = meta.clone();
    bad["index_uid"] = "logs:02".into();
    assert!(IndexBinding::from_metadata(&g, &bad).is_err());
    let mut bad = meta.clone();
    bad["index_config"]["doc_mapping"]["field_mappings"][2]["indexed"] = false.into();
    assert!(IndexBinding::from_metadata(&g, &bad).is_err());
    let mut bad = meta;
    bad["index_config"]["doc_mapping"]["tokenizers"] = json!([{"name":"raw","type":"simple"}]);
    assert!(IndexBinding::from_metadata(&g, &bad).is_err());
}
