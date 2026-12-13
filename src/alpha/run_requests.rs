// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Where each "run now" is: in the queue, running, ended with its stored run, or never started.
//!
//! The book lives in the memory of the orchestrator, next to the queue of the scheduler, which
//! is in memory too: when the orchestrator stops, the waiting runs and the book are gone
//! together. A request that ended is forgotten after [`KEPT_AFTER_END`], and the oldest ended
//! ones go first when the book holds more than [`REQUESTS_MAX`]. A request that waits or runs is
//! never forgotten: the queue and the slots bound how many there are.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

/// How long a request that ended is remembered.
pub const KEPT_AFTER_END: Duration = Duration::from_secs(3600);
/// The most requests that are remembered.
pub const REQUESTS_MAX: usize = 10_000;

/// Where a "run now" is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RequestState {
    /// It waits in the queue for a seat of the license and a free slot.
    Queued,
    /// It has a place, and its run goes on or is being stored.
    Running,
    /// Its run is stored: `run_id` is the run. Its exit says how it went.
    Finished,
    /// It never ran: no place can take it, the packages of its test case are not allowed, or
    /// its process could not start. `reason` says which; `run_id` is the failed run that the
    /// server stored for it.
    NotStarted,
    /// It ended, and the server could not store its run.
    NotStored,
}

/// The state of a "run now", as the API shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RequestStatus {
    pub state: RequestState,
    /// The stored run, for `finished` and `not_started`.
    pub run_id: Option<Uuid>,
    /// Why it did not start or was not stored, in words for a user.
    pub reason: Option<String>,
}

impl RequestStatus {
    fn of(state: RequestState) -> Self {
        Self { state, run_id: None, reason: None }
    }
}

struct Entry {
    tenant_id: i32,
    status: RequestStatus,
}

#[derive(Default)]
struct Book {
    entries: HashMap<Uuid, Entry>,
    /// The requests that ended, the oldest first.
    ended: VecDeque<(Uuid, Instant)>,
}

impl Book {
    fn prune(&mut self, now: Instant) {
        while let Some(&(id, at)) = self.ended.front() {
            if now.duration_since(at) < KEPT_AFTER_END && self.entries.len() <= REQUESTS_MAX {
                break;
            }
            self.ended.pop_front();
            self.entries.remove(&id);
        }
    }
}

/// The book of the requests of "run now".
#[derive(Default)]
pub struct RunRequests {
    book: Mutex<Book>,
}

impl RunRequests {
    // A panic while the lock is held leaves the book as it was: it is still right.
    fn book(&self) -> MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A new request of the tenant, in the queue.
    pub fn queued(self: &Arc<Self>, tenant_id: i32) -> Tracked {
        let id = Uuid::new_v4();
        self.book().entries.insert(id, Entry { tenant_id, status: RequestStatus::of(RequestState::Queued) });
        Tracked { id, book: Arc::clone(self) }
    }

    /// The state of a request of the tenant. `None`: the tenant has no such request, or it was
    /// forgotten.
    pub fn status(&self, id: Uuid, tenant_id: i32) -> Option<RequestStatus> {
        let mut book = self.book();
        book.prune(Instant::now());
        book.entries.get(&id).filter(|entry| entry.tenant_id == tenant_id).map(|entry| entry.status.clone())
    }
}

/// A request that a run of the queue carries until its end is known.
#[derive(Clone)]
pub struct Tracked {
    pub id: Uuid,
    book: Arc<RunRequests>,
}

impl std::fmt::Debug for Tracked {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_tuple("Tracked").field(&self.id).finish()
    }
}

impl Tracked {
    /// The queue did not take the run: the request never existed for the caller.
    pub fn forget(&self) {
        self.book.book().entries.remove(&self.id);
    }

    pub fn running(&self) {
        if let Some(entry) = self.book.book().entries.get_mut(&self.id) {
            entry.status = RequestStatus::of(RequestState::Running);
        }
    }

    pub fn ended(&self, status: RequestStatus) {
        let now = Instant::now();
        let mut book = self.book.book();
        if let Some(entry) = book.entries.get_mut(&self.id) {
            entry.status = status;
            book.ended.push_back((self.id, now));
        }
        book.prune(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_told_only_to_its_tenant_through_its_states() {
        let requests = Arc::new(RunRequests::default());
        let request = requests.queued(1);
        assert_eq!(requests.status(request.id, 1), Some(RequestStatus::of(RequestState::Queued)));
        assert_eq!(requests.status(request.id, 2), None);
        assert_eq!(requests.status(Uuid::new_v4(), 1), None);
        request.running();
        assert_eq!(requests.status(request.id, 1).map(|status| status.state), Some(RequestState::Running));
        let run_id = Uuid::new_v4();
        request.ended(RequestStatus { state: RequestState::Finished, run_id: Some(run_id), reason: None });
        assert_eq!(requests.status(request.id, 1).and_then(|status| status.run_id), Some(run_id));
        // A request that the queue did not take is gone.
        let refused = requests.queued(1);
        refused.forget();
        assert_eq!(requests.status(refused.id, 1), None);
    }

    #[test]
    fn the_book_forgets_the_oldest_ended_requests_and_never_a_waiting_one() {
        let requests = Arc::new(RunRequests::default());
        let waiting = requests.queued(1);
        let first = requests.queued(1);
        first.ended(RequestStatus::of(RequestState::NotStored));
        for _ in 0..REQUESTS_MAX {
            requests.queued(1).ended(RequestStatus::of(RequestState::NotStored));
        }
        assert_eq!(requests.book().entries.len(), REQUESTS_MAX);
        assert_eq!(requests.status(first.id, 1), None);
        assert!(requests.status(waiting.id, 1).is_some());
        // An ended request is forgotten after its time.
        let late = Instant::now() + KEPT_AFTER_END;
        requests.book().prune(late);
        assert_eq!(requests.book().entries.len(), 1);
        assert!(requests.status(waiting.id, 1).is_some());
    }
}
