// SPDX-License-Identifier: Apache-2.0
//! Planner utilities shared by both foreign data wrappers.

use libwildcard::core::{verify::Kind, views::View};
use pgrx::prelude::*;
use pgrx::{PgList, pg_sys};
use std::collections::HashMap;
use std::ffi::{CStr, CString};

/// PostgreSQL passes the complete post-DDL option set as key=value text.
pub(super) fn validate_options(
    options: pgrx::Array<'_, &str>,
    catalog: pg_sys::Oid,
    check: fn(pg_sys::Oid, &str, &str),
) {
    for entry in options.iter() {
        let Some((key, value)) = entry.and_then(|s| s.split_once('=')) else {
            error!("pg_wildcard: malformed foreign option");
        };
        check(catalog, key, value);
    }
}

pub(super) unsafe fn read_options(list: *mut pg_sys::List, out: &mut HashMap<String, String>) {
    unsafe {
        for de in PgList::<pg_sys::DefElem>::from_pg(list).iter_ptr() {
            let name = CStr::from_ptr((*de).defname).to_string_lossy().into_owned();
            let val = CStr::from_ptr(pg_sys::defGetString(de))
                .to_string_lossy()
                .into_owned();
            out.insert(name, val);
        }
    }
}

pub(super) unsafe fn strip_relabel(mut n: *mut pg_sys::Node) -> *mut pg_sys::Node {
    unsafe {
        while !n.is_null() && (*n).type_ == pg_sys::NodeTag::T_RelabelType {
            n = (*(n as *mut pg_sys::RelabelType)).arg as *mut pg_sys::Node;
        }
        n
    }
}

/// Column name if `n` is a Var of the scanned relation.
pub(super) unsafe fn var_column(
    n: *mut pg_sys::Node,
    relid: pg_sys::Oid,
    scanrelid: u32,
) -> Option<String> {
    unsafe {
        let n = strip_relabel(n);
        if n.is_null() || (*n).type_ != pg_sys::NodeTag::T_Var {
            return None;
        }
        let v = n as *mut pg_sys::Var;
        if (*v).varno as u32 != scanrelid || (*v).varattno <= 0 || (*v).varlevelsup != 0 {
            return None;
        }
        let name = pg_sys::get_attname(relid, (*v).varattno, false);
        Some(CStr::from_ptr(name).to_string_lossy().into_owned())
    }
}

/// Text form of a non-null Const plus its type.
pub(super) unsafe fn raw_const_text(n: *mut pg_sys::Node) -> Option<(String, pg_sys::Oid)> {
    unsafe {
        let n = strip_relabel(n);
        if n.is_null() || (*n).type_ != pg_sys::NodeTag::T_Const {
            return None;
        }
        let c = n as *mut pg_sys::Const;
        if (*c).constisnull {
            return None;
        }
        let mut out_fn = pg_sys::InvalidOid;
        let mut varlena = false;
        pg_sys::getTypeOutputInfo((*c).consttype, &mut out_fn, &mut varlena);
        let s = pg_sys::OidOutputFunctionCall(out_fn, (*c).constvalue);
        Some((
            CStr::from_ptr(s).to_string_lossy().into_owned(),
            (*c).consttype,
        ))
    }
}

/// What a pushed wc_* call needs for lake pruning.
pub(crate) struct WcCall {
    pub column: String,
    pub kind: Kind,
    pub pattern: String,
    pub view: View,
}

/// Only inspect extension-owned matchers on a column from this scan.
unsafe fn matcher_args(
    n: *mut pg_sys::Node,
    relid: pg_sys::Oid,
    scanrelid: u32,
) -> Option<(String, String, Vec<*mut pg_sys::Node>)> {
    // SAFETY: planner clauses and function argument lists live through planning.
    unsafe {
        if n.is_null() || (*n).type_ != pg_sys::NodeTag::T_FuncExpr {
            return None;
        }
        let f = n as *mut pg_sys::FuncExpr;
        let extension = pg_sys::get_extension_oid(c"pg_wildcard".as_ptr(), true);
        if extension == pg_sys::InvalidOid
            || pg_sys::getExtensionOfObject(pg_sys::ProcedureRelationId, (*f).funcid) != extension
        {
            return None;
        }
        let name = CStr::from_ptr(pg_sys::get_func_name((*f).funcid))
            .to_string_lossy()
            .into_owned();
        let args: Vec<*mut pg_sys::Node> = PgList::<pg_sys::Node>::from_pg((*f).args)
            .iter_ptr()
            .collect();
        if !matches!(
            (name.as_str(), args.len()),
            ("wc_match" | "wc_like", 3) | ("wc_regex", 4)
        ) {
            return None;
        }
        let column = var_column(args[0], relid, scanrelid)?;
        Some((column, name, args))
    }
}

/// Warn once per planned scan. A Param cannot safely become a literal in a
/// cached foreign plan, even if its value is available for this execution.
pub(super) unsafe fn warn_parameter_pattern(
    rel: *mut pg_sys::RelOptInfo,
    oid: pg_sys::Oid,
    quickwit: bool,
) {
    // SAFETY: GetForeignPlan supplies live RestrictInfo nodes for this relation.
    unsafe {
        for r in PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo).iter_ptr() {
            let Some((col, name, args)) = matcher_args((*r).clause.cast(), oid, (*rel).relid)
            else {
                continue;
            };
            let pattern = strip_relabel(args[1]);
            if pattern.is_null() || (*pattern).type_ != pg_sys::NodeTag::T_Param {
                continue;
            }
            if quickwit {
                if name != "wc_match"
                    || col != "message"
                    || !raw_const_text(args[2]).is_some_and(|(v, _)| v.eq_ignore_ascii_case("raw"))
                {
                    continue;
                }
                warning!(
                    "quickwit_fdw: parameterized pattern stays local and may scan all originals. Consider SET LOCAL plan_cache_mode = force_custom_plan"
                );
            } else {
                warning!(
                    "wildcard_fdw: parameterized pattern stays local and may exceed remote result limits. Consider SET LOCAL plan_cache_mode = force_custom_plan"
                );
            }
            break;
        }
    }
}

/// Recognise `wc_match(col, 'p', 'view')`, `wc_like(...)`, `wc_regex(col, 'p', ci, 'view')`.
pub(super) unsafe fn wc_call(
    n: *mut pg_sys::Node,
    relid: pg_sys::Oid,
    scanrelid: u32,
) -> Option<WcCall> {
    // SAFETY: matcher_args checks the function identity, arity and scanned Var.
    unsafe {
        let (column, name, args) = matcher_args(n, relid, scanrelid)?;
        let (pattern, _) = raw_const_text(*args.get(1)?)?;
        let (kind, view_arg) = match (name.as_str(), args.len()) {
            ("wc_match", 3) => (Kind::Wildcard, 2),
            ("wc_like", 3) => (Kind::Like, 2),
            ("wc_regex", 4) => {
                let (ci, _) = raw_const_text(args[2])?;
                (
                    Kind::Regex {
                        case_insensitive: ci == "t",
                    },
                    3,
                )
            }
            _ => return None,
        };
        let view: View = raw_const_text(args[view_arg])?.0.parse().ok()?;
        Some(WcCall {
            column,
            kind,
            pattern,
            view,
        })
    }
}

#[cfg(feature = "antalya")]
#[pg_guard]
pub(super) unsafe extern "C-unwind" fn get_foreign_paths(
    root: *mut pg_sys::PlannerInfo,
    baserel: *mut pg_sys::RelOptInfo,
    _relid: pg_sys::Oid,
) {
    // SAFETY: this callback receives live planner nodes.
    unsafe {
        add_foreign_path(root, baserel, std::ptr::null_mut());
    }
}

pub(super) unsafe fn add_foreign_path(
    root: *mut pg_sys::PlannerInfo,
    baserel: *mut pg_sys::RelOptInfo,
    pathkeys: *mut pg_sys::List,
) {
    // SAFETY: pathkeys is either NIL or a planner-owned proven ordering.
    unsafe {
        let rows = (*baserel).rows;
        #[cfg(any(feature = "pg14", feature = "pg15", feature = "pg16"))]
        let path = pg_sys::create_foreignscan_path(
            root,
            baserel,
            std::ptr::null_mut(),
            rows,
            10.0,
            10.0 + rows,
            pathkeys,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        #[cfg(feature = "pg17")]
        let path = pg_sys::create_foreignscan_path(
            root,
            baserel,
            std::ptr::null_mut(),
            rows,
            10.0,
            10.0 + rows,
            pathkeys,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        #[cfg(any(feature = "pg18", feature = "pg19"))]
        let path = pg_sys::create_foreignscan_path(
            root,
            baserel,
            std::ptr::null_mut(),
            rows,
            0,
            10.0,
            10.0 + rows,
            pathkeys,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        pg_sys::add_path(baserel, path as *mut pg_sys::Path);
    }
}

pub(super) unsafe fn make_string(s: &str) -> *mut pg_sys::Node {
    unsafe {
        let c = CString::new(s.replace('\0', ""))
            .unwrap_or_else(|_| error!("wildcard_fdw: invalid internal string"));
        pg_sys::makeString(pg_sys::pstrdup(c.as_ptr())) as *mut pg_sys::Node
    }
}

pub(super) unsafe fn str_val(n: *mut pg_sys::Node) -> String {
    // SAFETY: FDW private strings are allocated by make_string in PostgreSQL's
    // memory context. PostgreSQL 14 stores String nodes in the Value union.
    unsafe {
        #[cfg(feature = "pg14")]
        let value = (*(n as *mut pg_sys::Value)).val.str_;
        #[cfg(not(feature = "pg14"))]
        let value = (*(n as *mut pg_sys::String)).sval;
        CStr::from_ptr(value).to_string_lossy().into_owned()
    }
}
