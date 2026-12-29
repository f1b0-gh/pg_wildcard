// SPDX-License-Identifier: Apache-2.0
//! Read under the active foreign-scan snapshot, including in an already-writing
//! READ COMMITTED transaction. pgrx's regular SPI interface chooses a fresh
//! snapshot for SELECTs after a transaction has acquired an XID.

use pgrx::{FromDatum, datum::DatumWithOid, pg_sys, prelude::*};
use std::collections::VecDeque;
use std::ffi::CStr;

pub(super) fn read(
    statement: &CStr,
    params: &[DatumWithOid<'_>],
    limit: i64,
) -> VecDeque<(i64, String)> {
    Spi::connect(|_| {
        let mut types: Vec<_> = params.iter().map(|p| p.oid()).collect();
        // SPI accepts a const values pointer starting in PostgreSQL 19.
        let mut data: Vec<_> = params
            .iter()
            .map(|p| {
                p.datum()
                    .map(|d| d.sans_lifetime())
                    .unwrap_or_else(|| pg_sys::Datum::from(0usize))
            })
            .collect();
        let nulls: Vec<_> = params
            .iter()
            .map(|p| if p.datum().is_some() { b' ' } else { b'n' } as libc::c_char)
            .collect();
        // SAFETY: all private SQL statements return bigint,text. SPI owns the
        // result tuples and Rust keeps the typed argument arrays alive for the call.
        // Copy both fields before closing the SPI connection.
        unsafe {
            let rc = pg_sys::SPI_execute_with_args(
                statement.as_ptr(),
                params.len() as i32,
                types.as_mut_ptr(),
                data.as_mut_ptr(),
                nulls.as_ptr(),
                true,
                limit as libc::c_long,
            );
            if rc != pg_sys::SPI_OK_SELECT as i32
                || pg_sys::SPI_tuptable.is_null()
                || pg_sys::SPI_processed > limit as u64
            {
                error!("quickwit_fdw: invalid projection result");
            }
            let table = &*pg_sys::SPI_tuptable;
            let mut rows = VecDeque::with_capacity(pg_sys::SPI_processed as usize);
            for i in 0..pg_sys::SPI_processed as usize {
                let tuple = *table.vals.add(i);
                let mut isnull = false;
                let id = pg_sys::SPI_getbinval(tuple, table.tupdesc, 1, &mut isnull);
                let id = i64::from_datum(id, isnull)
                    .unwrap_or_else(|| error!("quickwit_fdw: NULL occurrence ID"));
                let msg = pg_sys::SPI_getbinval(tuple, table.tupdesc, 2, &mut isnull);
                let msg = String::from_datum(msg, isnull)
                    .unwrap_or_else(|| error!("quickwit_fdw: NULL projection value"));
                rows.push_back((id, msg));
            }
            rows
        }
    })
}
