// SPDX-License-Identifier: Apache-2.0
//! Quickwit supplies candidate IDs. The PostgreSQL projection supplies originals,
//! handles every uncovered row, and PostgreSQL evaluates every scan qual locally.

mod audit;
mod manifest;
#[cfg(feature = "quickwit-native")]
mod native;
mod projection;
#[cfg(feature = "quickwit-native")]
mod publication;
#[cfg(feature = "quickwit-native")]
mod ranges;
mod replay;
mod scope;
mod transport;
use crate::fdw_common::{
    add_foreign_path, make_string, read_options, str_val, strip_relabel, var_column, wc_call,
};
use libwildcard::core::{verify::Kind, views::View};
use libwildcard::quickwit::raw_candidate;
use pgrx::{PgList, PgMemoryContexts, pg_sys, prelude::*};
use scope::Scope;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::ffi::CStr;
use transport::{Progress, Remote};

fn checked<T>(value: transport::Result<T>) -> T {
    value.unwrap_or_else(|e| error!("quickwit_fdw: {e}"))
}

#[pg_extern(sql = false)]
fn quickwit_fdw_validator(options: pgrx::Array<'_, &str>, catalog: pg_sys::Oid) {
    crate::fdw_common::validate_options(options, catalog, |catalog, key, value| {
        let valid = match (catalog, key) {
            (pg_sys::ForeignServerRelationId, "url") => transport::origin(value).is_ok(),
            #[cfg(feature = "quickwit-native")]
            (pg_sys::ForeignServerRelationId, "grpc_url") => transport::origin(value).is_ok(),
            (pg_sys::UserMappingRelationId, "bearer_token") => !value.is_empty(),
            #[cfg(feature = "quickwit-native")]
            (pg_sys::UserMappingRelationId, "leaf_bearer_token") => !value.is_empty(),
            (pg_sys::ForeignTableRelationId, "generation") => (1..=200).contains(&value.len()),
            (pg_sys::ForeignTableRelationId, "index_id") => transport::valid_index(value),
            (pg_sys::ForeignTableRelationId, "transport") => {
                matches!(value, "compact" | "hits")
                    || (cfg!(feature = "quickwit-native") && value == "leaf")
            }
            (pg_sys::ForeignTableRelationId, "page_size") => value
                .parse::<usize>()
                .is_ok_and(|n| (1..=1024).contains(&n)),
            _ => error!("quickwit_fdw: unknown or misplaced option"),
        };
        if !valid {
            error!("quickwit_fdw: invalid value for {key}");
        }
    });
}

struct Config {
    generation: String,
    index: String,
    url: String,
    token: Option<String>,
    size: usize,
    compact: bool,
    adaptive: bool,
    leaf: bool,
    #[cfg(feature = "quickwit-native")]
    grpc_url: Option<String>,
    #[cfg(feature = "quickwit-native")]
    grpc_token: Option<String>,
}

impl Config {
    fn remote(&self) -> Remote {
        checked(Remote::new(&self.url, &self.index, self.token.clone()))
    }
    unsafe fn for_table(oid: pg_sys::Oid) -> Self {
        // SAFETY: this is a catalog-owned foreign table/server/mapping on the backend thread.
        unsafe {
            let table = pg_sys::GetForeignTable(oid);
            let server = pg_sys::GetForeignServer((*table).serverid);
            let fdw = pg_sys::GetForeignDataWrapper((*server).fdwid);
            let name = CStr::from_ptr((*fdw).fdwname);
            let ext = pg_sys::get_extension_oid(c"pg_wildcard".as_ptr(), false);
            if name != c"quickwit_fdw"
                || pg_sys::getExtensionOfObject(pg_sys::ForeignDataWrapperRelationId, (*fdw).fdwid)
                    != ext
            {
                error!("quickwit_fdw: expected a pg_wildcard Quickwit foreign table");
            }
            let mut opts = HashMap::new();
            read_options((*server).options, &mut opts);
            let url = opts
                .remove("url")
                .unwrap_or_else(|| error!("quickwit_fdw: missing server URL"));
            #[cfg(feature = "quickwit-native")]
            let grpc_url = opts.remove("grpc_url");
            if !opts.is_empty() {
                error!("quickwit_fdw: unknown server option");
            }
            let um = pg_sys::GetUserMapping(pg_sys::GetUserId(), (*table).serverid);
            read_options((*um).options, &mut opts);
            let token = opts.remove("bearer_token");
            #[cfg(feature = "quickwit-native")]
            let grpc_token = opts.remove("leaf_bearer_token");
            if !opts.is_empty() {
                error!("quickwit_fdw: unknown user mapping option");
            }
            read_options((*table).options, &mut opts);
            let generation = opts
                .remove("generation")
                .filter(|s| !s.is_empty() && s.len() <= 200)
                .unwrap_or_else(|| error!("quickwit_fdw: invalid generation"));
            let index = opts
                .remove("index_id")
                .unwrap_or_else(|| error!("quickwit_fdw: missing index_id"));
            let (compact, leaf) = match opts.remove("transport").as_deref() {
                None | Some("compact") => (true, false),
                Some("hits") => (false, false),
                #[cfg(feature = "quickwit-native")]
                Some("leaf") if grpc_url.is_some() => (true, true),
                Some("leaf") => error!(
                    "quickwit_fdw: leaf transport requires quickwit-native and a server grpc_url"
                ),
                _ => error!("quickwit_fdw: invalid candidate transport"),
            };
            let adaptive = !opts.contains_key("page_size") && compact;
            let size = opts
                .remove("page_size")
                .map(|v| {
                    v.parse()
                        .ok()
                        .filter(|n| (1..=1024).contains(n))
                        .unwrap_or_else(|| error!("quickwit_fdw: page_size must be 1 to 1024"))
                })
                .unwrap_or(128);
            if !opts.is_empty() {
                error!("quickwit_fdw: unknown table option");
            }
            Self {
                generation,
                index,
                url,
                token,
                size,
                compact,
                adaptive,
                leaf,
                #[cfg(feature = "quickwit-native")]
                grpc_url,
                #[cfg(feature = "quickwit-native")]
                grpc_token,
            }
        }
    }
}

/// Audit each stored document against the authoritative original before allowing
/// it to prune. Both coverage flags and the manifest commit in this transaction.
#[pg_extern(sql = false)]
fn wc_quickwit_seal(target: pg_sys::Oid) -> i64 {
    // SAFETY: GetForeignTable checks the supplied catalog OID.
    let cfg = unsafe { Config::for_table(target) };
    Spi::run("LOCK TABLE wildcard_qw.original, wildcard_qw.manifest IN SHARE ROW EXCLUSIVE MODE")
        .unwrap_or_else(|e| error!("quickwit_fdw: {e}"));
    // A publisher with row security might retain previously covered rows it
    // cannot see when changing the manifest for readers with broader access.
    let restricted = Spi::get_one::<bool>(
        "SELECT pg_catalog.row_security_active('wildcard_qw.original'::regclass)
             OR pg_catalog.row_security_active('wildcard_qw.manifest'::regclass)",
    )
    .unwrap_or_else(|e| error!("quickwit_fdw: {e}"));
    if restricted != Some(false) {
        error!("quickwit_fdw: publishing requires unrestricted access to the coverage tables");
    }
    let remote = cfg.remote();
    let (binding, _metadata, _inventory) = checked(remote.details());
    #[cfg(feature = "quickwit-native")]
    let mut publisher = if cfg.grpc_url.is_some() && remote.auditable_keys.get() {
        Some(checked(publication::Publisher::new(
            &cfg,
            &remote,
            &binding,
            &_metadata,
            &_inventory,
        )))
    } else if cfg.leaf {
        error!("quickwit_fdw: LeafSearch requires audited stored keys")
    } else {
        None
    };
    let mut audit = audit::Audit::new(remote.auditable_keys.get());
    let mut progress = Progress {
        documents: binding["documents"].as_u64().unwrap_or_default(),
        ..Progress::default()
    };
    Spi::run_with_args(
        "UPDATE wildcard_qw.original SET covered=false WHERE generation=$1 AND covered",
        &[cfg.generation.as_str().into()],
    )
    .unwrap_or_else(|e| error!("quickwit_fdw: {e}"));
    let mut marked = 0i64;
    while !progress.complete() {
        let page = checked(remote.page(&json!({"match_all":{}}), 512, &mut progress, true));
        #[cfg(feature = "quickwit-native")]
        if let Some(p) = publisher.as_mut() {
            checked(p.push(&cfg, &remote, &page, progress.documents));
        }
        let (ids, messages): (Vec<_>, Vec<_>) = page
            .into_iter()
            .filter_map(|(id, source)| audit.original(&source).map(|m| (id, m.to_owned())))
            .unzip();
        // An omitted, stale, oversized or nonidentical original remains uncovered.
        let update = "
            WITH marked AS (
                UPDATE wildcard_qw.original AS o SET covered=true
                FROM ROWS FROM (pg_catalog.unnest($2::bigint[]), pg_catalog.unnest($3::text[])) AS r(id,msg)
                WHERE o.generation=$1 AND o.occurrence_id=r.id AND o.message COLLATE pg_catalog.\"C\"=r.msg
                RETURNING 1
            ) SELECT count(*) FROM marked";
        let args = [cfg.generation.as_str().into(), ids.into(), messages.into()];
        marked += Spi::get_one_with_args::<i64>(update, &args)
            .unwrap_or_else(|e| error!("quickwit_fdw: {e}"))
            .unwrap_or_else(|| error!("quickwit_fdw: missing coverage count"));
    }
    if progress.total != Some(progress.documents) || checked(remote.binding()) != binding {
        error!("quickwit_fdw: index changed during audit");
    }
    let manifest = audit.manifest(binding.clone());
    #[cfg(feature = "quickwit-native")]
    let manifest = if let Some(p) = publisher {
        let mut m = manifest;
        m["native"] = checked(p.finish(&remote, &binding));
        m
    } else {
        manifest
    };
    Spi::run_with_args("INSERT INTO wildcard_qw.manifest(generation,binding) VALUES($1,$2) ON CONFLICT(generation) DO UPDATE SET binding=excluded.binding",
        &[cfg.generation.as_str().into(),manifest.to_string().into()]).unwrap_or_else(|e|error!("quickwit_fdw: {e}"));
    marked
}

#[pg_guard]
unsafe extern "C-unwind" fn size(
    _root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
    _oid: pg_sys::Oid,
) {
    // SAFETY: planner supplies its relation descriptor.
    unsafe {
        (*rel).rows = 1000.0;
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn paths(
    root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
    oid: pg_sys::Oid,
) {
    // SAFETY: use a PostgreSQL sort path only for the single builtin ascending
    // bigint key that all remote/local window merges emit in sorted order.
    unsafe {
        let q = &*(*root).parse;
        let order = PgList::<pg_sys::SortGroupClause>::from_pg(q.sortClause);
        let keys = if order.len() == 1
            && PgList::<pg_sys::PathKey>::from_pg((*root).sort_pathkeys).len() == 1
            && order.iter_ptr().next().is_some_and(|c| {
                let expr = strip_relabel(pg_sys::get_sortgroupclause_expr(c, q.targetList));
                var_column(expr, oid, (*rel).relid).as_deref() == Some("occurrence_id")
                    && (*(expr as *mut pg_sys::Var)).vartype == pg_sys::INT8OID
                    && (*c).sortop.to_u32() < pg_sys::FirstNormalObjectId
                    && CStr::from_ptr(pg_sys::get_opname((*c).sortop)) == c"<"
            }) {
            (*root).sort_pathkeys
        } else {
            std::ptr::null_mut()
        };
        add_foreign_path(root, rel, keys);
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn plan(
    _root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
    oid: pg_sys::Oid,
    _path: *mut pg_sys::ForeignPath,
    targets: *mut pg_sys::List,
    clauses: *mut pg_sys::List,
    outer: *mut pg_sys::Plan,
) -> *mut pg_sys::ForeignScan {
    // SAFETY: RestrictInfo, tlists and private plan nodes belong to the active planner context.
    unsafe {
        crate::fdw_common::warn_parameter_pattern(rel, oid, true);
        let relid = (*rel).relid;
        let mut private = PgList::<pg_sys::Node>::new();
        let mut scope = Scope::FULL;
        let mut pattern = None;
        for r in PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo).iter_ptr() {
            scope.constrain((*r).clause.cast(), oid, relid);
            if pattern.is_none()
                && let Some(call) = wc_call((*r).clause.cast(), oid, relid)
                && call.kind == Kind::Wildcard
                && call.view == View::Raw
                && call.column == "message"
            {
                pattern = Some(call.pattern);
            }
        }
        private.push(make_string(&scope.lo.to_string()));
        private.push(make_string(&scope.hi.to_string()));
        if let Some(pattern) = pattern {
            private.push(make_string(&pattern));
        }
        pg_sys::make_foreignscan(
            targets,
            pg_sys::extract_actual_clauses(clauses, false),
            relid,
            std::ptr::null_mut(),
            private.into_pg(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            outer,
        )
    }
}

struct Scan {
    config: Config,
    pattern: Option<String>,
    scope: Scope,
    gram: bool,
    replay: replay::Replay,
    #[cfg(feature = "quickwit-native")]
    leaf: Option<native::Leaf>,
    leaf_pages: u64,
    leaf_bytes: u64,
    query: Option<Value>,
    remote: Option<Remote>,
    binding: Option<Value>,
    progress: Progress,
    started: bool,
    confirmed: bool,
    done: bool,
    ids: Vec<i64>,
    upper: Option<i64>,
    after: Option<i64>,
    window: bool,
    pending: VecDeque<(i64, String)>,
    pages: u64,
    batches: u64,
    requests: u64,
    bytes: u64,
    rows: u64,
}

impl Scan {
    fn start(&mut self) {
        self.started = true;
        if self.scope.lo > self.scope.hi {
            self.done = true;
            return;
        }
        if let Some(pattern) = &self.pattern
            && let Some(publication) = manifest::get(&self.config)
        {
            let manifest = &publication.data;
            self.gram = self.config.compact && manifest["format"] == "audited-keys-1";
            if self.config.leaf && !self.gram {
                error!("quickwit_fdw: LeafSearch requires an audited key generation");
            }
            self.query = if self.gram {
                audit::query(manifest, pattern, self.config.leaf)
            } else {
                raw_candidate(pattern)
            };
            if self.query.is_none() {
                return;
            }
            let remote = self.config.remote();
            let active = if self.config.leaf {
                #[cfg(feature = "quickwit-native")]
                {
                    let mut leaf = checked(native::Leaf::open(&self.config, &remote, manifest));
                    checked(leaf.select(&publication, pattern, self.scope));
                    self.leaf = Some(leaf);
                }
                audit::binding(manifest).clone()
            } else {
                let active = checked(remote.binding());
                if audit::binding(manifest) != &active {
                    error!("quickwit_fdw: stale generation; republish the coverage audit");
                }
                active
            };
            self.progress.documents = active["documents"].as_u64().unwrap_or_default();
            self.binding = Some(active);
            self.remote = Some(remote);
            if self.config.compact {
                self.replay.start();
            }
        }
    }
    fn check_binding(&self) {
        if let (Some(remote), Some(binding)) = (&self.remote, &self.binding) {
            #[cfg(feature = "quickwit-native")]
            if let Some(leaf) = &self.leaf {
                return checked(leaf.confirm(remote, binding));
            }
            if checked(remote.binding()) != *binding {
                error!("quickwit_fdw: remote generation changed while scanning");
            }
        }
    }
    fn next_window(&mut self) {
        if let (Some(remote), Some(query)) = (&self.remote, &self.query) {
            let size = if self.config.adaptive && self.progress.received > 0 {
                1024
            } else {
                self.config.size
            };
            self.ids = if self.config.leaf {
                #[cfg(feature = "quickwit-native")]
                {
                    self.leaf_pages +=
                        u64::from(self.leaf.as_ref().is_some_and(|l| l.selected() > 0));
                    let (ids, bytes) = checked(
                        self.leaf
                            .as_mut()
                            .unwrap_or_else(|| error!("quickwit_fdw: missing LeafSearch cursor"))
                            .page(remote, query, size, &mut self.progress),
                    );
                    self.leaf_bytes += bytes;
                    ids
                }
                #[cfg(not(feature = "quickwit-native"))]
                {
                    error!("quickwit_fdw: native transport unavailable")
                }
            } else if self.config.compact && !self.progress.use_hits {
                checked(remote.compact_ids(query, size, &mut self.progress))
            } else {
                checked(remote.hit_ids(query, size, &mut self.progress))
            };
            if self.scope != Scope::FULL {
                self.ids
                    .retain(|id| (self.scope.lo..=self.scope.hi).contains(id));
            }
            self.pages += 1;
            self.upper = if self.progress.complete() {
                None
            } else {
                self.progress.last
            };
            // REST search-after resolves a mutable external index. Check each
            // intermediate window. Native pages address immutable footers.
            // Terminal confirmation follows projection exhaustion or early close.
            if !self.config.leaf && !self.progress.complete() {
                self.check_binding();
            }
        }
        self.window = true;
    }
    fn read_local(&mut self) {
        let batch: i64 = if self.config.compact { 128 } else { 32 };
        self.batches += 1;
        let params = [
            self.config.generation.as_str().into(),
            self.after.into(),
            self.scope.lo.max(self.after.unwrap_or(i64::MIN)).into(),
            self.scope.hi.min(self.upper.unwrap_or(i64::MAX)).into(),
            self.ids.clone().into(),
            batch.into(),
        ];
        // A non-null lower bound lets the primary and partial indexes seek to
        // the cursor even for a generic SPI plan. The inclusive minimum also
        // admits i64::MIN on the first page without a sentinel collision.
        self.pending = if self.remote.is_none() {
            projection::read(
                c"SELECT occurrence_id,message FROM wildcard_qw.original
                  WHERE generation=$1
                    AND occurrence_id BETWEEN $3 AND $4
                    AND ($2 IS NULL OR occurrence_id > $2)
                  ORDER BY occurrence_id LIMIT $6",
                &params,
                batch,
            )
        } else {
            projection::read(
                c"SELECT occurrence_id,message FROM (
                    SELECT occurrence_id,message FROM wildcard_qw.original
                    WHERE generation=$1 AND covered AND occurrence_id=ANY($5::bigint[])
                    UNION ALL
                    SELECT occurrence_id,message FROM wildcard_qw.original
                    WHERE generation=$1 AND NOT covered
                      AND occurrence_id BETWEEN $3 AND $4
                  ) AS originals WHERE ($2 IS NULL OR occurrence_id > $2)
                  ORDER BY occurrence_id LIMIT $6",
                &params,
                batch,
            )
        };
        if let Some((id, _)) = self.pending.back() {
            self.after = Some(*id);
        }
        if self.pending.len() < batch as usize {
            self.window = false;
            if self.upper.is_none() {
                self.done = true;
            } else {
                self.after = self.upper;
            }
        }
    }
    fn next(&mut self) -> Option<(i64, String)> {
        if !self.started {
            self.start();
        }
        if self.replay.position.is_some() {
            let row = self.replay.next();
            if row.is_some() {
                self.rows += 1;
            }
            if row.is_none() {
                self.confirm_completion();
            }
            return row;
        }
        loop {
            if let Some(row) = self.pending.pop_front() {
                self.rows += 1;
                if self.remote.is_some() && self.config.compact {
                    self.replay.record(&row);
                }
                return Some(row);
            }
            if self.done {
                self.confirm_completion();
                return None;
            }
            if !self.window {
                self.next_window();
            }
            self.read_local();
        }
    }
    fn confirm_completion(&mut self) {
        if !self.confirmed {
            self.check_binding();
            self.confirmed = true;
        }
    }
    fn finish(&mut self) {
        while self.replay.position.is_none() && self.remote.is_some() && !self.progress.complete() {
            self.next_window();
        }
        self.confirm_completion();
        if let Some(remote) = self.remote.take() {
            self.requests += remote.requests.get();
            self.bytes += remote.wire_bytes.get();
        }
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn begin(node: *mut pg_sys::ForeignScanState, _flags: i32) {
    // SAFETY: PostgreSQL owns the relation, descriptor, plan and query memory context.
    unsafe {
        let rel = (*node).ss.ss_currentRelation;
        let attrs = pgrx::PgTupleDesc::from_pg_unchecked((*rel).rd_att);
        let schema = [
            (c"occurrence_id", pg_sys::INT8OID),
            (c"message", pg_sys::TEXTOID),
        ];
        if attrs.len() != 2
            || !attrs.iter().zip(schema).all(|(a, (n, t))| {
                !a.attisdropped && a.atttypid == t && CStr::from_ptr(a.attname.data.as_ptr()) == n
            })
        {
            error!("quickwit_fdw: expected (occurrence_id bigint, message text)");
        }
        let plan = (*node).ss.ps.plan.cast::<pg_sys::ForeignScan>();
        let private = PgList::<pg_sys::Node>::from_pg((*plan).fdw_private);
        let mut values = private.iter_ptr().map(|n| str_val(n));
        let scope = if private.len() >= 2 {
            let mut bound = || {
                values
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or_else(|| error!("quickwit_fdw: invalid occurrence-ID plan"))
            };
            Scope {
                lo: bound(),
                hi: bound(),
            }
        } else {
            Scope::FULL
        };
        let scan = Scan {
            config: Config::for_table((*rel).rd_id),
            pattern: values.next(),
            scope,
            gram: false,
            replay: Default::default(),
            #[cfg(feature = "quickwit-native")]
            leaf: None,
            leaf_pages: 0,
            leaf_bytes: 0,
            query: None,
            remote: None,
            binding: None,
            progress: Progress::default(),
            started: false,
            confirmed: false,
            done: false,
            ids: Vec::new(),
            upper: None,
            after: None,
            window: false,
            pending: VecDeque::new(),
            pages: 0,
            requests: 0,
            bytes: 0,
            batches: 0,
            rows: 0,
        };
        (*node).fdw_state = PgMemoryContexts::CurrentMemoryContext
            .leak_and_drop_on_delete(scan)
            .cast();
    }
}
#[pg_guard]
unsafe extern "C-unwind" fn iterate(
    node: *mut pg_sys::ForeignScanState,
) -> *mut pg_sys::TupleTableSlot {
    // SAFETY: begin validated the virtual slot's two ordinal types; ToDatum copies text into the tuple context.
    unsafe {
        let state = &mut *(*node).fdw_state.cast::<Scan>();
        let slot = (*node).ss.ss_ScanTupleSlot;
        ((*(*slot).tts_ops)
            .clear
            .unwrap_or_else(|| error!("quickwit_fdw: no tuple clear callback")))(slot);
        if let Some((id, msg)) = state.next() {
            *(*slot).tts_values = id
                .into_datum()
                .unwrap_or_else(|| error!("quickwit_fdw: invalid ID"));
            *(*slot).tts_values.add(1) = msg
                .into_datum()
                .unwrap_or_else(|| error!("quickwit_fdw: invalid message"));
            *(*slot).tts_isnull = false;
            *(*slot).tts_isnull.add(1) = false;
            pg_sys::ExecStoreVirtualTuple(slot);
        }
        slot
    }
}
#[pg_guard]
unsafe extern "C-unwind" fn end(node: *mut pg_sys::ForeignScanState) {
    // SAFETY: state is registered for cleanup in begin, including error unwinds.
    unsafe {
        if let Some(s) = (*node).fdw_state.cast::<Scan>().as_mut() {
            s.finish();
        }
    }
}
#[pg_guard]
unsafe extern "C-unwind" fn rescan(node: *mut pg_sys::ForeignScanState) {
    // SAFETY: Postgres only rescans a live executor state; discard continuation before starting over.
    unsafe {
        let s = &mut *(*node).fdw_state.cast::<Scan>();
        let exhausted =
            s.remote.is_some() && s.progress.complete() && s.done && s.pending.is_empty();
        s.finish();
        s.replay.rescan(exhausted);
        #[cfg(feature = "quickwit-native")]
        {
            s.leaf = None;
        }
        s.progress = Progress::default();
        s.binding = None;
        s.after = None;
        s.upper = None;
        s.window = false;
        s.done = false;
        s.started = false;
        s.confirmed = false;
        s.ids.clear();
        s.pending.clear();
    }
}
#[pg_guard]
unsafe extern "C-unwind" fn explain(
    node: *mut pg_sys::ForeignScanState,
    es: *mut pg_sys::ExplainState,
) {
    // SAFETY: ExplainState and scan state are live for the callback.
    unsafe {
        let s = &*(*node).fdw_state.cast::<Scan>();
        let mode = if s.pattern.is_some() && (!s.started || s.binding.is_some()) {
            if s.gram {
                c"audited byte grams with exact local recheck"
            } else {
                c"sealed raw wildcard with exact local recheck"
            }
        } else {
            c"local original scan"
        };
        pg_sys::ExplainPropertyText(c"Quickwit strategy".as_ptr(), mode.as_ptr(), es);
        pg_sys::ExplainPropertyText(
            c"Quickwit transport".as_ptr(),
            if s.config.leaf {
                c"pinned LeafSearch 0.9.1"
            } else if s.config.compact {
                c"compact IDs"
            } else {
                c"stored hits"
            }
            .as_ptr(),
            es,
        );
        if s.scope != Scope::FULL {
            pg_sys::ExplainPropertyInteger(
                c"Occurrence ID lower bound".as_ptr(),
                std::ptr::null(),
                s.scope.lo,
                es,
            );
            pg_sys::ExplainPropertyInteger(
                c"Occurrence ID upper bound".as_ptr(),
                std::ptr::null(),
                s.scope.hi,
                es,
            );
        }
        if (*es).analyze {
            pg_sys::ExplainPropertyBool(
                c"Quickwit integer seek fallback".as_ptr(),
                s.progress.use_hits,
                es,
            );
            #[cfg(feature = "quickwit-native")]
            if let Some(leaf) = &s.leaf {
                for (name, value) in [
                    (c"Quickwit sealed splits", leaf.splits.len()),
                    (c"Quickwit certified splits", leaf.certified),
                    (c"Quickwit selected splits", leaf.selected()),
                ] {
                    pg_sys::ExplainPropertyInteger(
                        name.as_ptr(),
                        std::ptr::null(),
                        value as i64,
                        es,
                    );
                }
            }
            let requests = s.requests + s.remote.as_ref().map_or(0, |r| r.requests.get());
            let bytes = s.bytes + s.remote.as_ref().map_or(0, |r| r.wire_bytes.get());
            for (name, value) in [
                (c"Quickwit REST requests", requests),
                (c"Quickwit native pages", s.leaf_pages),
                (c"Quickwit protobuf response bytes", s.leaf_bytes),
                (c"Quickwit REST response bytes", bytes),
                (c"Projection batches", s.batches),
                (c"Projection replays", s.replay.uses),
            ] {
                pg_sys::ExplainPropertyInteger(name.as_ptr(), std::ptr::null(), value as i64, es);
            }
            pg_sys::ExplainPropertyInteger(
                c"Quickwit pages".as_ptr(),
                std::ptr::null(),
                s.pages as i64,
                es,
            );
            pg_sys::ExplainPropertyInteger(
                c"Originals returned".as_ptr(),
                std::ptr::null(),
                s.rows as i64,
                es,
            );
        }
    }
}

#[pg_extern(sql = false)]
fn quickwit_fdw_handler() -> PgBox<pg_sys::FdwRoutine> {
    // SAFETY: PostgreSQL allocates a zeroed FDW routine, then calls these handlers on its backend thread.
    unsafe {
        let mut r = PgBox::<pg_sys::FdwRoutine>::alloc_node(pg_sys::NodeTag::T_FdwRoutine);
        r.GetForeignRelSize = Some(size);
        r.GetForeignPaths = Some(paths);
        r.GetForeignPlan = Some(plan);
        r.BeginForeignScan = Some(begin);
        r.IterateForeignScan = Some(iterate);
        r.ReScanForeignScan = Some(rescan);
        r.EndForeignScan = Some(end);
        r.ExplainForeignScan = Some(explain);
        r.into_pg_boxed()
    }
}
