// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
use super::{
    CompleteSearch, Error, LeafSearch, NativeClient, SearchError, deadline_error, deliver,
};
use std::future::{Future, poll_fn};
use std::ops::ControlFlow;
use std::pin::pin;
use std::task::Poll;
use tokio::time::Instant;

/// Controls first-page latency independently from candidate page size and routing.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum FirstPagePolicy {
    /// Start verification when the initial RPC returns.
    #[default]
    RemoteOnly,
    /// Race the initial RPC with a bounded exact scan of the earliest authorized originals.
    Overlap,
}

impl NativeClient {
    pub fn set_first_page_policy(&mut self, policy: FirstPagePolicy) {
        self.first_page_policy = policy;
    }

    pub(super) async fn search_overlapping(
        &mut self,
        search: LeafSearch<'_>,
        deadline: Instant,
        mut visit: impl FnMut(&[i64]) -> ControlFlow<()>,
    ) -> Result<CompleteSearch, Error> {
        let request = search.request().ok_or(SearchError::Unfinished)?;
        let (page, witness) = first_rpc(
            self.fetch_page(request, deadline),
            search.probe_first_eight(tokio::task::yield_now),
            |ids| deliver(deadline, &mut visit, ids),
        )
        .await
        .map_err(|e| match e {
            Error::Search(inner) => deadline_error(inner, deadline),
            other => other,
        })?;
        let Some(ids) = witness else {
            return self.exhaust(search, Some(page), deadline, visit).await;
        };
        let mut replay = Replay::new(&ids);
        let done = self
            .exhaust(search, Some(page), deadline, |hits| {
                replay.forward(hits, &mut visit)
            })
            .await;
        replay.finish(done)
    }
}

enum First<T> {
    Remote(T),
    Probe(Option<[i64; 8]>),
}

/// Both futures run on the calling task. Poll the outstanding RPC before each scan
/// quantum so remote completion or failure immediately retires the probe.
async fn first_rpc<T>(
    remote: impl Future<Output = Result<T, Error>>,
    probe: impl Future<Output = Option<[i64; 8]>>,
    mut publish: impl FnMut(&[i64]) -> ControlFlow<()>,
) -> Result<(T, Option<[i64; 8]>), Error> {
    let mut remote = pin!(remote);
    let first = {
        let mut probe = pin!(probe);
        poll_fn(|cx| {
            if let Poll::Ready(result) = remote.as_mut().poll(cx) {
                return Poll::Ready(First::Remote(result));
            }
            probe.as_mut().poll(cx).map(First::Probe)
        })
        .await
    };
    match first {
        First::Remote(result) => Ok((result?, None)),
        First::Probe(witness) => {
            if witness.as_ref().is_some_and(|ids| publish(ids).is_break()) {
                return Err(SearchError::Cancelled.into());
            }
            Ok((remote.await?, witness))
        }
    }
}

struct Replay<'a> {
    pending: &'a [i64],
    diverged: bool,
}

impl<'a> Replay<'a> {
    fn new(ids: &'a [i64; 8]) -> Self {
        Self {
            pending: ids,
            diverged: false,
        }
    }

    fn forward(
        &mut self,
        hits: &[i64],
        visit: &mut impl FnMut(&[i64]) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let count = self.pending.len().min(hits.len());
        if self.pending[..count] != hits[..count] {
            self.diverged = true;
            return ControlFlow::Break(());
        }
        self.pending = &self.pending[count..];
        visit(&hits[count..])
    }

    fn finish<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        if self.diverged {
            return Err(Error::EarlyWitness);
        }
        let done = result?;
        if self.pending.is_empty() {
            Ok(done)
        } else {
            Err(Error::EarlyWitness)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::future::{pending, ready};
    use std::task::{Context, Waker};

    const EARLY: [i64; 8] = [i64::MIN, -9, -4, 0, 1, 2, 8, i64::MAX];

    #[tokio::test]
    async fn ready_remote_preempts_the_probe_and_remote_errors_propagate() {
        let unused = || async { panic!("no source work after remote completion") };
        let (page, witness) = first_rpc(ready(Ok(7)), unused(), |_| panic!("unexpected witness"))
            .await
            .unwrap();
        assert_eq!((page, witness), (7, None));
        assert!(matches!(
            first_rpc(ready(Err::<(), _>(Error::Binding)), unused(), |_| panic!()).await,
            Err(Error::Binding)
        ));
    }

    #[tokio::test]
    async fn arriving_rpc_interrupts_an_in_progress_probe_at_its_next_yield() {
        let polls = Cell::new(0);
        let remote = async {
            tokio::task::yield_now().await;
            Ok(9)
        };
        let probe = poll_fn(|cx| {
            polls.set(polls.get() + 1);
            cx.waker().wake_by_ref();
            Poll::Pending
        });
        let result = first_rpc(remote, probe, |_| panic!("incomplete witness"))
            .await
            .unwrap();
        assert_eq!(result, (9, None));
        assert_eq!(polls.get(), 1);
    }

    #[tokio::test]
    async fn source_first_is_delivered_once_and_a_short_probe_defers_to_the_rpc() {
        let remote = || async {
            tokio::task::yield_now().await;
            Ok(7)
        };
        let mut delivered = Vec::new();
        let (_, witness) = first_rpc(remote(), ready(Some(EARLY)), |ids| {
            delivered.extend_from_slice(ids);
            ControlFlow::Continue(())
        })
        .await
        .unwrap();
        let ids = witness.unwrap();
        let mut replay = Replay::new(&ids);
        for chunk in EARLY.chunks(3) {
            assert!(
                replay
                    .forward(chunk, &mut |hits| {
                        delivered.extend_from_slice(hits);
                        ControlFlow::Continue(())
                    })
                    .is_continue()
            );
        }
        replay.finish(Ok(())).unwrap();
        assert_eq!(delivered, EARLY);
        assert!(
            first_rpc(remote(), ready(None), |_| panic!("incomplete first page"))
                .await
                .unwrap()
                .1
                .is_none()
        );
    }

    #[test]
    fn missing_reordered_or_truncated_early_witness_fails_before_receipt() {
        for batch in [&EARLY[1..4], &[i64::MIN, -4, -9][..]] {
            let mut replay = Replay::new(&EARLY);
            assert!(
                replay
                    .forward(batch, &mut |_| panic!("divergent data"))
                    .is_break()
            );
            assert!(matches!(replay.finish(Ok(())), Err(Error::EarlyWitness)));
        }
        let mut replay = Replay::new(&EARLY);
        assert!(
            replay
                .forward(&EARLY[..7], &mut |_| ControlFlow::Continue(()))
                .is_continue()
        );
        assert!(matches!(replay.finish(Ok(())), Err(Error::EarlyWitness)));
        assert!(matches!(
            replay.finish::<()>(Err(Error::Deadline)),
            Err(Error::Deadline)
        ));
    }

    #[tokio::test]
    async fn a_plausible_native_total_cannot_hide_a_missing_covered_witness() {
        use libwildcard::hot::native::{
            Coverage, LeafHit, LeafPage, PageSizes, ProjectionLimits, ResidentOriginals,
        };
        use libwildcard::quickwit::{
            Generation, PublishedRow, Split, SplitCatalog, SplitSummary, index_keys,
        };
        use std::collections::BTreeMap;

        let g = Generation {
            snapshot: "s".into(),
            source_digest: [1; 32],
            source_field: "raw".into(),
            index_uid: "q:1".into(),
            mapping_uid: "m".into(),
        };
        let split = Split {
            id: "a".into(),
            footer_start: 1,
            footer_end: 10,
            documents: 9,
            delete_opstamp: 0,
        };
        let raw = b"vpn-event";
        let published: Vec<_> = (1..=9)
            .map(|id| PublishedRow {
                id,
                overflow: id == 2,
                keys: if id == 2 {
                    Default::default()
                } else {
                    index_keys(raw).unwrap()
                },
            })
            .collect();
        let summary = SplitSummary::audit(
            &g,
            &split,
            (1..=9).map(|id| (id, raw.as_slice())),
            &published,
        )
        .unwrap();
        let catalog = SplitCatalog::admit(g.clone(), vec![split], [summary]).unwrap();
        let mut source = ResidentOriginals::from_verified_rows(
            g,
            (0..=9).map(|id| {
                (
                    id,
                    raw,
                    if id == 0 {
                        Coverage::Uncovered
                    } else {
                        Coverage::Indexed
                    },
                )
            }),
            ProjectionLimits {
                max_rows: 10,
                max_value_bytes: 100,
            },
        )
        .unwrap();
        let mut audit = source.audit_coverage(&catalog).unwrap();
        for id in 1..=9 {
            audit.published_in("a", id).unwrap();
        }
        audit.finish().unwrap();
        let mut search = LeafSearch::new(
            &source,
            &catalog,
            "vpn-*",
            &BTreeMap::new(),
            Default::default(),
            PageSizes::default(),
        )
        .unwrap();
        let ids = search
            .probe_first_eight(tokio::task::yield_now)
            .await
            .unwrap();
        assert_eq!(ids, [0, 1, 2, 3, 4, 5, 6, 7]);
        let mut replay = Replay::new(&ids);
        // The authorized gap at zero and the local overflow at two are real matches.
        // Quickwit falsely claims its seven later covered matches are exhaustive.
        let page = LeafPage {
            total: 7,
            attempted: 1,
            successful: 1,
            failed: 0,
            hits: (3..=9)
                .map(|id| LeafHit {
                    id,
                    split_id: "a".into(),
                    segment: 0,
                    document: id as u32,
                })
                .collect(),
        };
        let accepted = search.accept(page, &mut |batch| {
            replay.forward(batch, &mut |_| ControlFlow::Continue(()))
        });
        assert!(accepted.is_err());
        assert!(matches!(
            replay.finish(accepted.map_err(Error::from)),
            Err(Error::EarlyWitness)
        ));
        assert!(search.finish(&mut |_| ControlFlow::Continue(())).is_err());
    }

    struct Dropped<'a>(&'a Cell<bool>);
    impl Drop for Dropped<'_> {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    #[tokio::test]
    async fn dropping_the_race_or_stopping_the_early_visitor_cancels_the_inflight_work() {
        let remote_dropped = Cell::new(false);
        let remote = || async {
            let _guard = Dropped(&remote_dropped);
            pending::<Result<(), Error>>().await
        };
        let probe_dropped = Cell::new(false);
        let probe = async {
            let _guard = Dropped(&probe_dropped);
            pending().await
        };
        let mut race = Box::pin(first_rpc(remote(), probe, |_| panic!()));
        assert!(
            race.as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        drop(race);
        assert!(remote_dropped.get() && probe_dropped.get());
        remote_dropped.set(false);
        assert!(matches!(
            first_rpc(remote(), ready(Some(EARLY)), |_| ControlFlow::Break(())).await,
            Err(Error::Search(SearchError::Cancelled))
        ));
        assert!(remote_dropped.get());
    }
}
