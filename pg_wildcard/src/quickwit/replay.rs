// SPDX-License-Identifier: Apache-2.0
//! Bounded projection replay for a rescan of the same PostgreSQL statement.

use pgrx::pg_sys;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity {
    snapshot: usize,
    command: pg_sys::CommandId,
    user: pg_sys::Oid,
}

fn identity() -> Option<Identity> {
    // SAFETY: this runs inside a live scan on the backend thread. The pointer
    // identifies its active snapshot; it is never retained for dereferencing.
    unsafe {
        let snapshot = pg_sys::GetActiveSnapshot();
        if snapshot.is_null() {
            return None;
        }
        Some(Identity {
            snapshot: snapshot as usize,
            command: pg_sys::GetCurrentCommandId(false),
            user: pg_sys::GetUserId(),
        })
    }
}

#[derive(Default)]
pub(super) struct Replay {
    key: Option<Identity>,
    rows: Vec<(i64, String)>,
    bytes: usize,
    complete: bool,
    pub position: Option<usize>,
    pub uses: u64,
}

impl Replay {
    pub fn start(&mut self) {
        let key = identity();
        if self.complete && key.is_some() && self.key == key {
            self.position = Some(0);
            self.uses += 1;
        } else {
            self.rows.clear();
            self.bytes = 0;
            self.complete = false;
            self.position = None;
            self.key = key;
        }
    }

    pub fn record(&mut self, row: &(i64, String)) {
        if self.key.is_none() || self.position.is_some() {
            return;
        }
        self.bytes += row.1.len() + size_of::<(i64, String)>();
        if self.rows.len() >= 4096 || self.bytes > 1 << 20 {
            self.rows = Vec::new();
            self.key = None;
        } else {
            self.rows.push(row.clone());
        }
    }

    pub fn next(&mut self) -> Option<(i64, String)> {
        let position = self.position.as_mut()?;
        let row = self.rows.get(*position)?.clone();
        *position += 1;
        Some(row)
    }

    pub fn rescan(&mut self, exhausted: bool) {
        if self.position.is_none() {
            self.complete = exhausted && self.key.is_some();
        }
        self.position = None;
    }
}
