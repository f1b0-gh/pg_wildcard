# SPDX-License-Identifier: Apache-2.0
let MergePolicy = {
  type | String | std.contract.from_predicate (fun name => name == "no_merge" || name == "stable_log"),
  min_level_num_docs | std.number.Nat | optional,
  merge_factor | std.number.Nat | optional,
  max_merge_factor | std.number.Nat | optional,
  maturation_period | String | optional,
} in
let ValidMergePolicy = std.contract.from_predicate (fun policy =>
  if policy.type == "no_merge" then std.record.length policy == 1
  else (std.record.get_or "max_merge_factor" 12 policy) >= (std.record.get_or "merge_factor" 10 policy)
) in
{
  # Override these fields by merging a deployment record before exporting.
  backend | [| 'Quickwit, 'Antalya |] | default = 'Quickwit,
  bucket | String | default = "hot-search",
  region | String | default = "us-east-1",
  default_endpoint | String | default = "http://rustfs:9000",
  endpoint | String | default = default_endpoint,
  path_style | Bool | default = true,
  reuse_query_results | Bool | default = true,
  pg_projection_audit | Bool | default = pg_transport == 'Leaf,
  candidate_grams | Bool | default = pg_projection_audit,
  pg_transport | [| 'Compact, 'Hits, 'Leaf |] | default = 'Compact,
  split_cache | Bool | default = false,
  split_cache_size | String | default = "64M",
  # Empty settings delegate publication and compaction to the engine defaults.
  quickwit_indexing | {
    commit_timeout_secs | std.number.Nat | optional,
    split_num_docs_target | std.number.Nat | optional,
    merge_policy | MergePolicy | ValidMergePolicy | optional,
  } | default = {},
  quickwit_url | String | default = "http://quickwit:7280",
  quickwit_grpc_url | String | default = "http://quickwit:7281",
  antalya_url | String | default = "http://antalya:8123",
  antalya_table | String | default = "hot_logs",
  index_id | String | default = "nasa-access",
  postgres = match {
    'Quickwit => {
      wrapper = "quickwit_fdw",
      server_options = {url = quickwit_url} & (if pg_transport == 'Leaf then {grpc_url = quickwit_grpc_url} else {}),
      table_options.index_id = index_id,
      table_options.transport = match { 'Compact => "compact", 'Hits => "hits", 'Leaf => "leaf" } pg_transport,
    },
    'Antalya => {
      wrapper = "wildcard_fdw",
      server_options.url = antalya_url,
      table_options.table = antalya_table,
    },
  } backend,
  selected = let s3_region = region in let s3_endpoint = endpoint in let name = index_id in match {
    'Quickwit => {
      node = {
        # Configuration format shipped with the 0.9.1 engine.
        version = "0.8",
        cluster_id = "hot-search",
        node_id = "node-1",
        listen_address = "0.0.0.0",
        data_dir = "/quickwit/qwdata",
        metastore_uri = "file:///quickwit/qwdata/metastore",
        default_index_root_uri = "s3://%{bucket}/quickwit",
        storage.s3 = {region = s3_region, endpoint = s3_endpoint, force_path_style_access = path_style},
      } & (if split_cache then { searcher.split_cache.max_num_bytes = split_cache_size } else {})
        & (if reuse_query_results then {} else { searcher.partial_request_cache = "0B", searcher.predicate_cache = "0B" }),
      index = {
        # Configuration format shipped with the 0.9.1 engine.
        version = "0.8",
        index_id = name,
        doc_mapping = {
          mode = "strict",
          field_mappings = [
            {name = "message", type = "text", tokenizer = "raw", stored = pg_projection_audit || pg_transport == 'Leaf, record = "basic"},
            {name = "overflow", type = "bool"},
            {name = "occurrence_id", type = "i64", fast = true},
            {name = "unit", type = "text", tokenizer = "raw"},
            {name = "ordinal", type = "u64"},
          ] @ (if candidate_grams || pg_transport == 'Leaf then [
            {name = "keys", type = "array<text>", tokenizer = "raw", stored = pg_projection_audit || pg_transport == 'Leaf, record = "basic"},
          ] else []),
        },
      } & (if std.record.is_empty quickwit_indexing then {} else {indexing_settings = quickwit_indexing}),
    },
    'Antalya => {url = antalya_url, table = antalya_table},
  } backend,
}
