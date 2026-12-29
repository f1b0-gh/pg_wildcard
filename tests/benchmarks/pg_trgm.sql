-- SPDX-License-Identifier: Apache-2.0
-- Run with psql -X -f in a disposable database. All rows live in this session.
\set ON_ERROR_STOP on
CREATE EXTENSION IF NOT EXISTS pg_trgm;
SET jit = off;
SET max_parallel_workers_per_gather = 0;
SET maintenance_work_mem = '256MB';
SET work_mem = '64MB';
SELECT version(), extversion FROM pg_extension WHERE extname = 'pg_trgm';
CREATE TEMP TABLE original (
    generation text NOT NULL, occurrence_id bigint NOT NULL, message text NOT NULL,
    covered boolean NOT NULL, PRIMARY KEY (generation, occurrence_id)
);
\timing on
INSERT INTO original
SELECT 'one', id,
       CASE WHEN id % 500 = 0 THEN 'net-' ELSE 'host-' END ||
       (id % 65521)::text || ' GET /' ||
       CASE WHEN id % 625 = 0 THEN 'landing' WHEN id % 7 < 3 THEN 'images' ELSE 'docs' END ||
       '/' || id::text || '.html HTTP/1.1 200', true
FROM generate_series(1, 10000000) AS s(id);
ANALYZE original;
CREATE INDEX message_trgm ON original USING gin (message gin_trgm_ops);
\timing off
SELECT pg_relation_size('original') AS heap_bytes,
       pg_relation_size('message_trgm') AS gin_bytes;
-- Keep an independent expected membership test for every generated row.
SELECT count(*) AS mismatches FROM original WHERE
    (message LIKE 'net-%') <> (occurrence_id % 500 = 0) OR
    (message LIKE '%landing%') <> (occurrence_id % 625 = 0) OR
    (message LIKE '%images%') <> (occurrence_id % 625 <> 0 AND occurrence_id % 7 < 3);
-- Warm both paths once, then alternate their order. EXPLAIN includes all rechecks.
SELECT format(
    'SET enable_bitmapscan = %s; SELECT %s AS round, %L AS pattern, %L AS bitmapscan;
     EXPLAIN (ANALYZE, BUFFERS, TIMING OFF, SUMMARY ON)
     SELECT occurrence_id FROM original WHERE generation = ''one'' AND message LIKE %L;',
    mode, r, pat, mode, pat)
FROM generate_series(0,5) r
CROSS JOIN (VALUES ('net-%'), ('%landing%'), ('%images%')) p(pat)
CROSS JOIN (VALUES ('on'), ('off')) m(mode)
ORDER BY r, pat, (mode = 'on') = (r % 2 = 0)
\gexec
