// SPDX-License-Identifier: Apache-2.0
//! A backend keeps at most one authenticated publication, keyed by its current
//! MVCC-visible digest, role and generation. No original row enters this cache.
use super::{Config, checked, projection};
use pgrx::pg_sys;
use serde_json::Value;
use std::{cell::RefCell, rc::Rc};
#[cfg(feature = "quickwit-native")]
use {libwildcard::quickwit::SplitCatalog, std::cell::OnceCell};

pub(super) struct Manifest {
    pub data: Value,
    #[cfg(feature = "quickwit-native")]
    pub catalog: OnceCell<SplitCatalog>,
    #[cfg(feature = "quickwit-native")]
    pub ranges:
        OnceCell<std::collections::BTreeMap<String, libwildcard::quickwit::OccurrenceRange>>,
}
struct Entry {
    generation: String,
    role: pg_sys::Oid,
    digest: String,
    #[cfg(feature = "quickwit-native")]
    authority: [u8; 32],
    data: Rc<Manifest>,
}
thread_local! { static VISIBLE:RefCell<Option<Entry>>=const{RefCell::new(None)}; }

pub(super) fn get(cfg: &Config) -> Option<Rc<Manifest>> {
    let args = [cfg.generation.as_str().into()];
    // Re-evaluate visibility under the active statement snapshot even on a hit.
    // A pre-summary installation can still read its seals and computes
    // the same digest at scan start. Fresh installations store it on publication.
    // SAFETY: catalog lookup on the backend thread; no retained catalog pointers.
    let (role, stored) = unsafe {
        let schema = pg_sys::get_namespace_oid(c"wildcard_qw".as_ptr(), false);
        let rel = pg_sys::get_relname_relid(c"manifest".as_ptr(), schema);
        let role = pg_sys::GetUserId();
        let col = pg_sys::get_attnum(rel, c"binding_digest".as_ptr());
        let readable = col > 0
            && (pg_sys::pg_class_aclcheck(rel, role, pg_sys::ACL_SELECT.into())
                == pg_sys::AclResult::ACLCHECK_OK
                || pg_sys::pg_attribute_aclcheck(rel, col, role, pg_sys::ACL_SELECT.into())
                    == pg_sys::AclResult::ACLCHECK_OK);
        (role, readable)
    };
    let statement = if stored {
        c"SELECT 0::bigint,pg_catalog.encode(binding_digest,'hex')
          FROM wildcard_qw.manifest WHERE generation=$1 AND binding IS NOT NULL
            AND NOT pg_catalog.row_security_active('wildcard_qw.original'::regclass)
            AND NOT pg_catalog.row_security_active('wildcard_qw.manifest'::regclass)"
    } else {
        c"SELECT 0::bigint,pg_catalog.encode(pg_catalog.sha256(pg_catalog.convert_to(binding,'UTF8')),'hex')
          FROM wildcard_qw.manifest WHERE generation=$1 AND binding IS NOT NULL
            AND NOT pg_catalog.row_security_active('wildcard_qw.original'::regclass)
            AND NOT pg_catalog.row_security_active('wildcard_qw.manifest'::regclass)"
    };
    let (_, digest) = projection::read(statement, &args, 1).pop_front()?;
    #[cfg(feature = "quickwit-native")]
    let authority = {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for field in [
            Some(cfg.url.as_str()),
            cfg.grpc_url.as_deref(),
            cfg.token.as_deref(),
            cfg.grpc_token.as_deref(),
        ] {
            let bytes = field.unwrap_or_default().as_bytes();
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        }
        <[u8; 32]>::from(hash.finalize())
    };
    VISIBLE.with_borrow_mut(|current| {
        if let Some(c) = current
            && c.role == role
            && c.generation == cfg.generation
            && c.digest == digest
        {
            #[cfg(feature = "quickwit-native")]
            let same = c.authority == authority;
            #[cfg(not(feature = "quickwit-native"))]
            let same = true;
            if same {
                return Some(Rc::clone(&c.data));
            }
        }
        let (_, raw) = projection::read(
            c"SELECT 0::bigint,binding FROM wildcard_qw.manifest WHERE generation=$1",
            &args,
            1,
        )
        .pop_front()?;
        let data = Rc::new(Manifest {
            data: checked(serde_json::from_str(&raw).map_err(|_| "invalid published manifest")),
            #[cfg(feature = "quickwit-native")]
            catalog: OnceCell::new(),
            #[cfg(feature = "quickwit-native")]
            ranges: OnceCell::new(),
        });
        *current = Some(Entry {
            generation: cfg.generation.clone(),
            role,
            digest,
            #[cfg(feature = "quickwit-native")]
            authority,
            data: Rc::clone(&data),
        });
        Some(data)
    })
}
