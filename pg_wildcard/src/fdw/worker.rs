// SPDX-License-Identifier: Apache-2.0
//! Join scan tasks on the backend, including tasks that outlive stream cleanup.
use super::BackendWake;
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};
use tokio::task::JoinHandle;

const PENDING: &str = "Antalya worker cancellation is still pending";
const PANICKED: &str = "Antalya scan worker panicked";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Exit {
    Returned,
    Cancelled,
    Panicked,
}

fn poll_exit(task: &mut JoinHandle<()>, waker: &Waker) -> Poll<Exit> {
    Pin::new(task)
        .poll(&mut Context::from_waker(waker))
        .map(|result| match result {
            Ok(()) => Exit::Returned,
            Err(e) if e.is_cancelled() => Exit::Cancelled,
            Err(_) => Exit::Panicked,
        })
}

// Shared by every identity on one backend. No worker takes this lock.
// Only previously admitted scans can add handles while admission is closed.
#[derive(Default)]
pub(super) struct Pending(Mutex<Vec<JoinHandle<()>>>);

impl Pending {
    pub(super) fn check(&self) -> Result<(), &'static str> {
        let mut tasks = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut panicked = false;
        tasks.retain_mut(|task| match poll_exit(task, Waker::noop()) {
            Poll::Pending => true,
            Poll::Ready(exit) => {
                panicked |= exit == Exit::Panicked;
                false
            }
        });
        if panicked {
            Err("previous Antalya scan worker panicked during cancellation")
        } else if tasks.is_empty() {
            Ok(())
        } else {
            Err(PENDING)
        }
    }
}

pub(super) struct Worker {
    // Production scans watch the closed receiver and retain the remote
    // execution for bounded cleanup. Other jobs require an immediate abort.
    cooperative: bool,
    state: State,
    pending: Arc<Pending>,
    deadline: Option<Instant>,
}

enum State {
    Running(JoinHandle<()>),
    Joined(Exit),
    Deferred,
}

impl Worker {
    pub(super) fn new(task: JoinHandle<()>, pending: Arc<Pending>) -> Self {
        Self {
            cooperative: false,
            state: State::Running(task),
            pending,
            deadline: None,
        }
    }

    pub(super) fn cooperative(mut self) -> Self {
        self.cooperative = true;
        self
    }

    #[cfg(test)]
    pub(super) fn is_finished(&self) -> bool {
        match &self.state {
            State::Running(task) => task.is_finished(),
            State::Joined(_) => true,
            State::Deferred => false,
        }
    }

    // A receipt can precede destruction of the future. Only a normal return
    // can confirm success. Never poll a JoinHandle again after Ready.
    pub(super) fn returned(&mut self, check_interrupt: impl FnMut()) -> bool {
        self.wait(check_interrupt) == Some(Exit::Returned)
    }

    pub(super) fn cancel(&mut self, check_interrupt: impl FnMut()) -> Result<(), &'static str> {
        if !self.cooperative
            && let State::Running(task) = &self.state
        {
            task.abort();
        }
        match self.wait(check_interrupt) {
            Some(Exit::Returned | Exit::Cancelled) => Ok(()),
            Some(Exit::Panicked) => Err(PANICKED),
            None => {
                if let State::Running(task) = &self.state {
                    task.abort();
                }
                Err(PENDING)
            }
        }
    }

    fn wait(&mut self, mut check_interrupt: impl FnMut()) -> Option<Exit> {
        let task = match &mut self.state {
            State::Running(task) => task,
            State::Joined(exit) => return Some(*exit),
            State::Deferred => return None,
        };
        let deadline = *self
            .deadline
            .get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
        let waker = Waker::from(Arc::new(BackendWake(std::thread::current())));
        loop {
            if let Poll::Ready(exit) = poll_exit(task, &waker) {
                self.state = State::Joined(exit);
                return Some(exit);
            }
            if Instant::now() >= deadline {
                return None;
            }
            check_interrupt();
            std::thread::park_timeout(
                Duration::from_millis(5).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Stream::drop already spent the available wait budget. Keep the
        // actual handle for the next admission instead of detaching the task.
        if let State::Running(task) = std::mem::replace(&mut self.state, State::Deferred) {
            task.abort();
            self.pending
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(task);
        }
    }
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
