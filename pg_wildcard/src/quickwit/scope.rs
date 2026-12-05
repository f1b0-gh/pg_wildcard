// SPDX-License-Identifier: Apache-2.0
//! Inclusive signed occurrence-ID bounds derived from proven PostgreSQL integer comparisons.

use crate::fdw_common::var_column;
use pgrx::{FromDatum, PgList, pg_sys};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Scope {
    pub lo: i64,
    pub hi: i64,
}
impl Scope {
    pub const FULL: Self = Self {
        lo: i64::MIN,
        hi: i64::MAX,
    };
    const EMPTY: Self = Self { lo: 1, hi: 0 };

    /// Only complete, top-level conjuncts with a builtin integer comparison,
    /// a plain local bigint Var and an integer constant establish a bound.
    pub unsafe fn constrain(&mut self, node: *mut pg_sys::Node, oid: pg_sys::Oid, rel: u32) {
        unsafe {
            if node.is_null() || (*node).type_ != pg_sys::NodeTag::T_OpExpr {
                return;
            }
            let op = &*node.cast::<pg_sys::OpExpr>();
            if op.opno.to_u32() >= pg_sys::FirstNormalObjectId {
                return;
            }
            let args = PgList::<pg_sys::Node>::from_pg(op.args);
            if args.len() != 2 {
                return;
            }
            let (Some(left), Some(right)) = (args.get_ptr(0), args.get_ptr(1)) else {
                return;
            };
            let reversed = (*right).type_ == pg_sys::NodeTag::T_Var;
            let (var, literal) = if reversed {
                (right, left)
            } else {
                (left, right)
            };
            if (*var).type_ != pg_sys::NodeTag::T_Var
                || (*var.cast::<pg_sys::Var>()).vartype != pg_sys::INT8OID
                || var_column(var, oid, rel).as_deref() != Some("occurrence_id")
                || (*literal).type_ != pg_sys::NodeTag::T_Const
            {
                return;
            }
            let c = &*literal.cast::<pg_sys::Const>();
            if c.constisnull {
                return;
            }
            let n = match c.consttype {
                pg_sys::INT2OID => i16::from_datum(c.constvalue, false).map(i64::from),
                pg_sys::INT4OID => i32::from_datum(c.constvalue, false).map(i64::from),
                pg_sys::INT8OID => i64::from_datum(c.constvalue, false),
                _ => None,
            };
            let Some(n) = n else { return };
            let family = pg_sys::INTEGER_BTREE_FAM_OID;
            let strategy = pg_sys::get_op_opfamily_strategy(op.opno, family);
            let (a, b) = if reversed {
                (c.consttype, pg_sys::INT8OID)
            } else {
                (pg_sys::INT8OID, c.consttype)
            };
            if !(1..=5).contains(&strategy)
                || pg_sys::get_opfamily_member(family, a, b, strategy as i16) != op.opno
            {
                return;
            }
            // Reverse the order of the five btree comparison strategies when the
            // column is the right operand. Equality is its own commutator.
            let strategy = if reversed { 6 - strategy } else { strategy };
            match strategy as u32 {
                pg_sys::BTLessStrategyNumber => {
                    if let Some(v) = n.checked_sub(1) {
                        self.hi = self.hi.min(v)
                    } else {
                        *self = Self::EMPTY
                    }
                }
                pg_sys::BTLessEqualStrategyNumber => self.hi = self.hi.min(n),
                pg_sys::BTEqualStrategyNumber => {
                    self.lo = self.lo.max(n);
                    self.hi = self.hi.min(n);
                }
                pg_sys::BTGreaterEqualStrategyNumber => self.lo = self.lo.max(n),
                pg_sys::BTGreaterStrategyNumber => {
                    if let Some(v) = n.checked_add(1) {
                        self.lo = self.lo.max(v)
                    } else {
                        *self = Self::EMPTY
                    }
                }
                _ => {}
            }
        }
    }
}
