// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The scheduler of the headless runs. It lives in the orchestrator.
//!
//! At every pass it puts the schedules that are due in a queue, then starts the runs of the queue
//! that have a seat of the license and a free slot of the `RunnerPool`. "Run now" puts a run in
//! the same queue. A run that ended, or that no place can ever take, is sent to the code that
//! stores runs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, EntityTrait};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::alpha::entities::schedules::Model as Schedule;
use crate::alpha::entities::{tenant_files, tenant_packages};
use crate::alpha::packages::{Pin, Refused, check};
use crate::alpha::repositories::schedules::{self, Declared, Definition, Given};
use crate::alpha::repositories::{files, packages, parameters};
use crate::alpha::run_requests::{RunRequests, Tracked};
use crate::alpha::runs::endpoint::{Job, Places, execute_on};
use crate::alpha::runs::pool::{Need, NoPlace, Slot};
use crate::alpha::runs::run::{Executed, Failure, Request, RunFile};
use crate::alpha::runs::wire::Package;
use crate::alpha::schemas::FileName;
use crate::alpha::session::messages::Trigger;
use crate::alpha::tenant_secrets;
use crate::entities::timeperiods;
use crate::integrations::timeperiods::{TimeperiodVerdict, evaluate_now};
use crate::repositories::agents;
use crate::secrets::Secrets;

/// The schedules that one pass takes. The others are taken by the next pass.
const DUE_BATCH: u64 = 200;
/// The most runs that wait at the same time. A schedule has one at most, so only "run now" and
/// very many schedules can fill the queue.
const WAITING_MAX: usize = 1000;
/// The most runs of one tenant that wait at the same time: half of the queue, so no tenant
/// alone can keep the schedules of the others out.
const TENANT_WAITING_MAX: usize = WAITING_MAX / 2;
/// A run that waited longer than this for a seat or a slot is written in the log.
const LONG_WAIT: chrono::Duration = chrono::Duration::seconds(60);
/// The ended runs that may wait for the code that stores them.
const ENDED_BUFFER: usize = 64;

pub struct Settings {
    /// The time between two passes. A run that ends, and "run now", start a pass at once.
    pub tick: Duration,
    /// The whole run. After it everything is killed.
    pub time_limit: Duration,
    pub store_screenshots: bool,
}

/// How many headless runs may go at the same time: the seats of the license that the desktop
/// sessions do not hold, and never more than the slots of the server. An invalid license has no
/// sessions, so it gives zero.
pub fn parallel_runs(slots: u32, licensed_sessions: usize, desktop_sessions: usize) -> usize {
    licensed_sessions.saturating_sub(desktop_sessions).min(usize::try_from(slots).unwrap_or(usize::MAX))
}

/// The test cases that no place can take, with what the log said of each: a test case with the
/// location that its runs ask for, and the reason.
#[derive(Default)]
struct WithoutPlace(HashMap<(Uuid, Option<String>), String>);

impl WithoutPlace {
    /// What the log must say now that a run of the test case got a place (`None`) or can get
    /// none: a message when this begins, when its reason changes and when it ends, and nothing
    /// for the runs in between, which are stored as failed one by one.
    // shortcut: a test case that is deleted while no place can take it keeps its entry until the
    // server starts again; remove the entries of deleted test cases when servers have very many.
    fn change(&mut self, run: &Wanted, no_place: Option<&NoPlace>) -> Option<String> {
        let key = (run.testcase_id, run.location.clone());
        let Some(no_place) = no_place else {
            let at = key.1.as_ref().map(|location| format!(" at the location \"{location}\"")).unwrap_or_default();
            return self.0.remove(&key).map(|_| format!("The test case \"{}\" of the tenant {} can run again{at}", run.testcase_name, run.tenant_id));
        };
        let reason = no_place.to_string();
        if self.0.get(&key) == Some(&reason) {
            return None;
        }
        let message = format!("The test case \"{}\" of the tenant {} cannot run, and its runs are stored as failed ({}) until this changes: {reason}", run.testcase_name, run.tenant_id, no_place.code());
        self.0.insert(key, reason);
        Some(message)
    }
}

/// Writes a message that must be seen whatever the level of the log is: a row of the `log` table
/// and a line on the standard error, which the journal of systemd or the log of a container
/// keeps. The standard error of a Windows service goes nowhere, so there the Event Log gets the
/// message too.
fn say(message: String) {
    if tracing::enabled!(tracing::Level::ERROR) {
        tracing::error!("{message}");
    } else {
        // The log is off: the line is written all the same.
        eprintln!("{message}");
    }
    // The tests do not write into the Event Log of the machine.
    #[cfg(all(windows, not(test)))]
    drop(tokio::task::spawn_blocking(move || crate::service::windows::report_error(crate::platform::identity::ORCHESTRATOR_SERVICE_NAME, &message)));
}

/// A run that waits for a place, or has one.
#[derive(Debug, Clone)]
pub struct Wanted {
    pub tenant_id: i32,
    pub testcase_id: Uuid,
    pub testcase_name: String,
    pub revision_id: Uuid,
    pub required_capabilities: Vec<String>,
    pub schedule_id: Option<i64>,
    pub trigger: Trigger,
    /// The location that was asked for; `None`: any place.
    pub location: Option<String>,
    pub arguments: Map<String, Value>,
    /// The names of the secret parameters of the revision. Their values are read from the secrets
    /// store only when the run has its place.
    pub secrets: Vec<String>,
    /// The Python packages of the revision, with every SHA-256 of the allow list of the tenant as
    /// it was when the run was put in the queue.
    pub packages: Vec<Package>,
    /// The file parameters of the revision, each with the name of the file of the tenant that it
    /// gets. The files are read only when the run has its place.
    pub files: Vec<(String, String)>,
    pub queued_at: DateTime<Utc>,
    /// The request of "run now" that the run answers; `None` for a run of a schedule.
    pub request: Option<Tracked>,
}

/// Where a run went.
#[derive(Debug, PartialEq, Eq)]
pub struct Placed {
    /// The name of the runner; `None` is the local slots of the host.
    pub runner: Option<String>,
    pub location: String,
}

/// How a run of the queue ended.
#[derive(Debug)]
pub enum End {
    Executed(Executed),
    Failed(Failure),
    /// It never started: no place can take it as things are.
    NoPlace(NoPlace),
    /// It never looked for a place: the allow list of its tenant does not have its packages.
    Refused(Refused),
}

/// A run that left the scheduler, for the code that stores runs.
#[derive(Debug)]
pub struct Ended {
    pub run: Wanted,
    /// `None`: the run never had a place.
    pub place: Option<Placed>,
    /// When the run got its place, or was refused.
    pub started_at: DateTime<Utc>,
    pub end: End,
}

/// "Run now": one run of a test case, also of a revision that has no schedule. The web server
/// sends it to the orchestrator through the internal endpoint.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunNow {
    pub tenant_id: i32,
    pub testcase_id: Uuid,
    /// `None`: the head revision.
    pub revision_id: Option<Uuid>,
    pub location: Option<String>,
    pub arguments: Map<String, Value>,
}

/// The answer to "run now".
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Asked {
    /// In the queue: the request tells where the run is.
    Queued { request_id: Uuid },
    /// The tenant has no such test case or revision.
    NotFound,
    /// Too many runs wait already.
    QueueFull,
}

/// What the scheduler is doing now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Status {
    /// The headless runs that the license lets go at the same time, as counted at the last pass.
    /// The license is the limit when this is lower than the slots of the server.
    pub seats: usize,
    /// The runs that wait for a seat or for a free slot.
    pub waiting: usize,
    pub in_progress: usize,
    /// How long the oldest waiting run has waited.
    pub longest_wait_seconds: u64,
}

/// The runs that wait and the count of the ones in progress.
#[derive(Default)]
struct Queue {
    last: u64,
    waiting: Vec<(u64, Wanted)>,
    /// The runs in progress of each tenant.
    in_progress: HashMap<i32, usize>,
    /// The schedules with a run that waits or is in progress.
    schedules: HashSet<i64>,
}

impl Queue {
    /// The schedule that a run blocks until it ends: "run now" blocks none.
    fn blocked_by(run: &Wanted) -> Option<i64> {
        run.schedule_id.filter(|_| run.trigger == Trigger::Schedule)
    }

    /// `false`: the run is not taken, because its schedule has a run already, the queue is full,
    /// or its tenant has its share of the queue already.
    fn push(&mut self, run: Wanted) -> bool {
        let of_tenant = self.waiting.iter().filter(|(_, waiting)| waiting.tenant_id == run.tenant_id).count();
        if self.waiting.len() >= WAITING_MAX || of_tenant >= TENANT_WAITING_MAX || Self::blocked_by(&run).is_some_and(|schedule| !self.schedules.insert(schedule)) {
            return false;
        }
        self.last += 1;
        self.waiting.push((self.last, run));
        true
    }

    /// The waiting runs, the next to start first: the tenant with fewest runs in progress, then
    /// the run that waited longest. So one tenant with many schedules does not starve the others.
    fn order(&self) -> Vec<u64> {
        let mut order: Vec<(usize, u64)> = self.waiting.iter().map(|(number, run)| (self.in_progress.get(&run.tenant_id).copied().unwrap_or(0), *number)).collect();
        order.sort_unstable();
        order.into_iter().map(|(_, number)| number).collect()
    }

    fn get(&self, number: u64) -> Option<&Wanted> {
        self.waiting.iter().find(|(waiting, _)| *waiting == number).map(|(_, run)| run)
    }

    /// Takes a run out of the queue. `started`: it is in progress until [`Queue::ended`].
    fn remove(&mut self, number: u64, started: bool) -> Option<Wanted> {
        let at = self.waiting.iter().position(|(waiting, _)| *waiting == number)?;
        let (_, run) = self.waiting.remove(at);
        if started {
            *self.in_progress.entry(run.tenant_id).or_default() += 1;
        } else if let Some(schedule) = Self::blocked_by(&run) {
            self.schedules.remove(&schedule);
        }
        Some(run)
    }

    fn ended(&mut self, run: &Wanted) {
        if let Some(count) = self.in_progress.get_mut(&run.tenant_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.in_progress.remove(&run.tenant_id);
            }
        }
        if let Some(schedule) = Self::blocked_by(run) {
            self.schedules.remove(&schedule);
        }
    }

    fn total_in_progress(&self) -> usize {
        self.in_progress.values().sum()
    }
}

/// A slot of the pool of the orchestrator, with the connection of its runner.
type Taken = Slot<oneshot::Sender<Job>>;

/// Whether now is inside the timeperiod of the schedule, with the function that Alyvix 4 uses.
/// A schedule without one is always inside; one whose timeperiod cannot be read never is.
pub async fn in_timeperiod(db: &impl ConnectionTrait, schedule: &Schedule) -> Result<bool, DbErr> {
    let Some(id) = schedule.timeperiod_id else {
        return Ok(true);
    };
    let Some(period) = timeperiods::Entity::find_by_id(id).one(db).await? else {
        return Ok(true);
    };
    match evaluate_now(&period.display_name, &period.object_name, &period.ranges) {
        Ok(verdict) => Ok(verdict == TimeperiodVerdict::Inside),
        Err(error) => {
            tracing::error!("The timeperiod \"{}\" of the schedule {} cannot be read: {error}", period.display_name, schedule.id);
            Ok(false)
        }
    }
}

/// The arguments of a run: the values of the tenant, with the ones of the schedule or of "run now"
/// over them, of the parameters that the revision declares as values. The runtime refuses a name
/// that the test case does not declare, and a secret or a file given as a value.
fn arguments(declared: &[Declared], mut tenant: Map<String, Value>, given: Map<String, Value>) -> Map<String, Value> {
    tenant.extend(given);
    tenant.retain(|name, _| declared.iter().any(|parameter| parameter.given == Given::Argument && parameter.name == *name));
    tenant
}

/// The packages that `requirements.txt` of a revision asks for, each with every SHA-256 of the
/// allow list of the tenant; or why the tenant may not use them.
fn allowed_packages(requirements: Option<&str>, allowed: &[tenant_packages::Model]) -> Result<Vec<Package>, Refused> {
    // A row that cannot be read is a package that the list does not allow.
    let damaged = |row: &tenant_packages::Model| Refused::PackageNotAllowed(vec![Pin { name: row.name.clone(), version: row.version.clone() }]);
    check(requirements, allowed).and_then(|rows| rows.into_iter().map(|row| Package::try_from(row).map_err(|_| damaged(row))).collect())
}

/// The package lists that the enabled schedules of a tenant need now, checked against the allow
/// list of the tenant as it is now, as [`Scheduler::admit`] checks a run: for a runner of the
/// tenant, which installs them when it connects. A list that the allow list refuses is left out:
/// its runs are refused when they are due. Each list comes once, in the order of the schedules.
pub async fn package_lists(db: &impl ConnectionTrait, tenant_id: i32) -> Result<Vec<Vec<Package>>, DbErr> {
    let allowed = packages::of_tenant(db, tenant_id).await?;
    let mut lists: Vec<Vec<Package>> = Vec::new();
    for (testcase_id, revision_id) in schedules::enabled_of_tenant(db, tenant_id).await? {
        let Some(definition) = schedules::definition(db, tenant_id, testcase_id, revision_id).await? else {
            continue;
        };
        if let Ok(list) = allowed_packages(definition.requirements.as_deref(), &allowed)
            && !list.is_empty()
            && !lists.contains(&list)
        {
            lists.push(list);
        }
    }
    Ok(lists)
}

/// The file of the tenant that each file parameter of the revision gets: the one named by the text
/// that the schedule or "run now" gives for the parameter, or else the one with the name of the
/// parameter. A value that is not a text names no file, and the runtime refuses the run.
fn file_names(declared: &[Declared], given: &Map<String, Value>) -> Vec<(String, String)> {
    let named = |parameter: &Declared| match given.get(&parameter.name) {
        None => Some(parameter.name.clone()),
        Some(Value::String(name)) => Some(name.clone()),
        Some(_) => None,
    };
    declared.iter().filter(|parameter| parameter.given == Given::File).filter_map(|parameter| Some((parameter.name.clone(), named(parameter)?))).collect()
}

pub struct Scheduler {
    db: DatabaseConnection,
    /// Where the secrets of the tenants are.
    secrets: Secrets,
    pool: Places,
    /// The sessions of the license, zero when it is not valid. The one place where the scheduler
    /// reads the license, so a license field for headless slots stays a small change.
    licensed_sessions: Box<dyn Fn() -> usize + Send + Sync>,
    settings: Settings,
    queue: Mutex<Queue>,
    /// The seats of the last pass.
    seats: AtomicUsize,
    /// The seats and the slots of the last time the log said that the license limits the runs.
    limit_said: Mutex<Option<(usize, u32)>>,
    without_place: Mutex<WithoutPlace>,
    /// Where each "run now" is.
    requests: Arc<RunRequests>,
    wake: Notify,
    ended: mpsc::Sender<Ended>,
}

impl Scheduler {
    /// The scheduler, and where the runs that left it arrive.
    pub fn new(db: DatabaseConnection, secrets: Secrets, pool: Places, licensed_sessions: Box<dyn Fn() -> usize + Send + Sync>, settings: Settings) -> (Arc<Self>, mpsc::Receiver<Ended>) {
        let (ended, receiver) = mpsc::channel(ENDED_BUFFER);
        let scheduler = Self { db, secrets, pool, licensed_sessions, settings, queue: Mutex::new(Queue::default()), seats: AtomicUsize::new(0), limit_said: Mutex::new(None), without_place: Mutex::default(), requests: Arc::default(), wake: Notify::new(), ended };
        (Arc::new(scheduler), receiver)
    }

    /// Passes until `shutdown`. A pass that fails is written in the log, and the next one tries
    /// again.
    pub async fn run(self: Arc<Self>, shutdown: CancellationToken) {
        loop {
            if let Err(error) = self.pass().await {
                tracing::error!("The scheduler of the new test cases could not read or write the database: {error}");
            }
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(self.settings.tick) => {}
                () = self.wake.notified() => {}
            }
        }
    }

    /// One run of a test case, in the queue with the runs of the schedules.
    pub async fn run_now(&self, ask: RunNow) -> Result<Asked, DbErr> {
        let Some(definition) = schedules::definition(&self.db, ask.tenant_id, ask.testcase_id, ask.revision_id).await? else {
            return Ok(Asked::NotFound);
        };
        let Definition { testcase_name, revision_id, required_capabilities, requirements, parameters } = definition;
        let run = Wanted {
            tenant_id: ask.tenant_id,
            testcase_id: ask.testcase_id,
            testcase_name,
            revision_id,
            required_capabilities,
            schedule_id: None,
            trigger: Trigger::Manual,
            location: ask.location,
            arguments: ask.arguments,
            secrets: Vec::new(),
            packages: Vec::new(),
            files: Vec::new(),
            queued_at: Utc::now(),
            // In the book before the run can leave the queue and end.
            request: Some(self.requests.queued(ask.tenant_id)),
        };
        let request = run.request.clone();
        if !self.admit(run, requirements.as_deref(), &parameters).await? {
            request.iter().for_each(Tracked::forget);
            return Ok(Asked::QueueFull);
        }
        self.wake.notify_one();
        Ok(request.map_or(Asked::QueueFull, |request| Asked::Queued { request_id: request.id }))
    }

    /// Where each "run now" is.
    pub fn requests(&self) -> &RunRequests {
        &self.requests
    }

    /// Puts a run in the queue, with the parameters that its revision declares: the values of the
    /// tenant under the ones of the run, the names of the secrets, and the names of the files. A
    /// run whose packages the allow list of the tenant does not have, as it is now, goes to the
    /// code that stores runs at once. `false`: the queue did not take the run.
    async fn admit(&self, mut run: Wanted, requirements: Option<&str>, declared: &[Declared]) -> Result<bool, DbErr> {
        let tenant = parameters::of_tenant(&self.db, run.tenant_id).await?;
        run.files = file_names(declared, &run.arguments);
        run.arguments = arguments(declared, tenant, std::mem::take(&mut run.arguments));
        run.secrets = declared.iter().filter(|parameter| parameter.given == Given::Secret).map(|parameter| parameter.name.clone()).collect();
        let allowed = packages::of_tenant(&self.db, run.tenant_id).await?;
        match allowed_packages(requirements, &allowed) {
            Ok(packages) => run.packages = packages,
            Err(refused) => {
                tracing::warn!("A run of the test case \"{}\" was not started: {refused}", run.testcase_name);
                self.report(Ended { run, place: None, started_at: Utc::now(), end: End::Refused(refused) }).await;
                return Ok(true);
            }
        }
        Ok(self.queue().push(run))
    }

    pub fn status(&self) -> Status {
        let queue = self.queue();
        let oldest = queue.waiting.iter().map(|(_, run)| run.queued_at).min();
        let longest_wait_seconds = oldest.map_or(0, |oldest| u64::try_from((Utc::now() - oldest).num_seconds()).unwrap_or(0));
        Status { seats: self.seats.load(Ordering::Relaxed), waiting: queue.waiting.len(), in_progress: queue.total_in_progress(), longest_wait_seconds }
    }

    // A panic while the lock is held leaves the queue as it was: it is still right.
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn pass(self: &Arc<Self>) -> Result<(), DbErr> {
        let now = Utc::now();
        for schedule in schedules::due(&self.db, now, DUE_BATCH).await? {
            let queued = self.consider(&schedule, now).await?;
            schedules::advance(&self.db, &schedule, now, queued).await?;
        }
        let seats = self.seats().await?;
        while let Some((run, slot)) = self.next(seats) {
            let changed = self.without_place.lock().unwrap_or_else(PoisonError::into_inner).change(&run, slot.as_ref().err());
            changed.into_iter().for_each(say);
            match slot {
                Ok(slot) => {
                    run.request.iter().for_each(Tracked::running);
                    self.start(run, slot);
                }
                Err(no_place) => self.report(Ended { run, place: None, started_at: Utc::now(), end: End::NoPlace(no_place) }).await,
            }
        }
        Ok(())
    }

    /// `true`: a run of the schedule is in the queue now.
    async fn consider(&self, schedule: &Schedule, now: DateTime<Utc>) -> Result<bool, DbErr> {
        if self.queue().schedules.contains(&schedule.id) {
            tracing::warn!("The schedule {} was skipped: its run before this one has not ended", schedule.id);
            return Ok(false);
        }
        if !in_timeperiod(&self.db, schedule).await? {
            return Ok(false);
        }
        let Some(definition) = schedules::definition(&self.db, schedule.tenant_id, schedule.testcase_id, schedule.revision_id).await? else {
            tracing::warn!("The schedule {} was skipped: its test case is deleted or has no revision", schedule.id);
            return Ok(false);
        };
        let Definition { testcase_name, revision_id, required_capabilities, requirements, parameters } = definition;
        let run = Wanted {
            tenant_id: schedule.tenant_id,
            testcase_id: schedule.testcase_id,
            testcase_name,
            revision_id,
            required_capabilities,
            schedule_id: Some(schedule.id),
            trigger: Trigger::Schedule,
            location: schedule.location.clone(),
            arguments: schedule.parameters.as_object().cloned().unwrap_or_default(),
            secrets: Vec::new(),
            packages: Vec::new(),
            files: Vec::new(),
            queued_at: now,
            request: None,
        };
        let queued = self.admit(run, requirements.as_deref(), &parameters).await?;
        if !queued {
            tracing::warn!("The schedule {} was skipped: too many runs wait already", schedule.id);
        }
        Ok(queued)
    }

    /// The seats of the headless runs now. The log says once when they are fewer than the slots.
    async fn seats(&self) -> Result<usize, DbErr> {
        let licensed = (self.licensed_sessions)();
        // The first sessions by id hold a seat, also when idle.
        let desktop = agents::licensed_ids(&self.db, licensed).await?.len();
        let capacity = self.pool.capacity();
        let slots = capacity.local_slots + capacity.runners.iter().map(|runner| runner.slots).sum::<u32>();
        let seats = parallel_runs(slots, licensed, desktop);
        self.seats.store(seats, Ordering::Relaxed);
        let limited = (seats < usize::try_from(slots).unwrap_or(usize::MAX)).then_some((seats, slots));
        let mut said = self.limit_said.lock().unwrap_or_else(PoisonError::into_inner);
        if *said != limited {
            if limited.is_some() {
                tracing::warn!("The license lets {seats} headless runs go at the same time; the server has {slots} slots ({licensed} licensed sessions, {desktop} held by desktop sessions)");
            }
            *said = limited;
        }
        Ok(seats)
    }

    /// The next run of the queue that can leave it: with its slot, or with the reason why no
    /// place can ever take it. `None`: no seat is free, or every waiting run must wait.
    fn next(&self, seats: usize) -> Option<(Wanted, Result<Taken, NoPlace>)> {
        let mut queue = self.queue();
        // The pool is asked only with a free seat: a taken slot uses up the connection of its
        // runner, so it cannot be given back unused.
        if queue.total_in_progress() >= seats {
            return None;
        }
        for number in queue.order() {
            let run = queue.get(number)?;
            let need = Need { tenant: run.tenant_id, capabilities: &run.required_capabilities, location: run.location.as_deref() };
            match self.pool.take(need) {
                Ok(Some(slot)) => return queue.remove(number, true).map(|run| (run, Ok(slot))),
                Ok(None) => {}
                Err(no_place) => return queue.remove(number, false).map(|run| (run, Err(no_place))),
            }
        }
        None
    }

    fn start(self: &Arc<Self>, run: Wanted, mut slot: Taken) {
        let scheduler = Arc::clone(self);
        tokio::spawn(async move {
            let started_at = Utc::now();
            if started_at - run.queued_at > LONG_WAIT {
                tracing::warn!("A run of the test case \"{}\" waited {} seconds for a seat of the license or a free slot", run.testcase_name, (started_at - run.queued_at).num_seconds());
            }
            let place = Placed { runner: slot.runner.clone(), location: slot.location.clone() };
            let end = match scheduler.execute(&run, slot.connection.take()).await {
                Ok(executed) => End::Executed(executed),
                Err(failure) => End::Failed(failure),
            };
            drop(slot);
            scheduler.queue().ended(&run);
            scheduler.report(Ended { run, place: Some(place), started_at, end }).await;
            scheduler.wake.notify_one();
        });
    }

    async fn execute(&self, run: &Wanted, connection: Option<oneshot::Sender<Job>>) -> Result<Executed, Failure> {
        // The pool of the orchestrator has no local slots until a local run has the identity of
        // its tenant.
        let connection = connection.ok_or_else(|| Failure::Start(io::Error::other("a run on the machine of the server has no tenant identity yet")))?;
        let archive = schedules::archive(&self.db, run.revision_id).await.map_err(|error| Failure::Start(io::Error::other(error)))?;
        let archive = archive.ok_or_else(|| Failure::Start(io::Error::new(io::ErrorKind::NotFound, "the revision of the run is not in the database")))?;
        // The store is opened only for a test case that declares a secret. A declared secret that
        // the tenant does not have is refused by the runtime, which names it.
        let mut secrets = BTreeMap::new();
        if !run.secrets.is_empty() {
            secrets = tenant_secrets::values(&self.secrets, run.tenant_id).await.map_err(|error| Failure::Start(io::Error::other(format!("the secrets of the tenant cannot be read: {error:#}"))))?;
            secrets.retain(|name, _| run.secrets.contains(name));
        }
        let request = Request {
            archive,
            trigger: run.trigger,
            testcase_name: run.testcase_name.clone(),
            arguments: run.arguments.clone(),
            secrets,
            store_screenshots: self.settings.store_screenshots,
            time_limit: self.settings.time_limit,
            packages: run.packages.clone(),
            files: self.read_files(run).await?,
        };
        execute_on(connection, request).await
    }

    /// The files of the file parameters of a run, read only for a test case that declares one. A
    /// file that the tenant does not have is not given: the runtime refuses the run and names the
    /// parameter.
    async fn read_files(&self, run: &Wanted) -> Result<Vec<(String, RunFile)>, Failure> {
        if run.files.is_empty() {
            return Ok(Vec::new());
        }
        let names: Vec<String> = run.files.iter().map(|(_, name)| name.clone()).collect();
        let rows = files::for_run(&self.db, run.tenant_id, &names).await.map_err(|error| Failure::Start(io::Error::other(error)))?;
        let given: Vec<(&String, &tenant_files::Model)> = run.files.iter().filter_map(|(parameter, name)| Some((parameter, rows.iter().find(|row| row.name == *name)?))).collect();
        // Two parameters may get the same file, so a run can be over the limits of the files of
        // its tenant, which a runner keeps too.
        let total: u64 = given.iter().map(|(_, row)| row.content.len() as u64).sum();
        if given.len() > files::COUNT_MAX || total > files::TOTAL_MAX_BYTES {
            let message = format!("The files of the file parameters of the run are more than {} or take more than 64 MiB.", files::COUNT_MAX);
            return Err(Failure::Refused { code: Some("files_too_large".to_owned()), message });
        }
        let mut run_files = Vec::with_capacity(given.len());
        for (parameter, row) in given {
            match FileName::try_from(row.file_name.clone()) {
                Ok(file_name) => run_files.push((parameter.clone(), RunFile { file_name, content: row.content.clone() })),
                // The table keeps only checked names; a damaged row is no file.
                Err(_) => tracing::warn!("The file \"{}\" of the tenant {} has a file name that is not valid, and is not given to a run", row.name, run.tenant_id),
            }
        }
        Ok(run_files)
    }

    async fn report(&self, ended: Ended) {
        if let Err(not_sent) = self.ended.send(ended).await {
            tracing::warn!("A run of the test case \"{}\" is not stored: the server is stopping", not_sent.0.run.testcase_name);
        }
    }
}

#[cfg(test)]
mod tests {
    use sea_orm::sea_query::Expr;
    use sea_orm::{ActiveModelTrait, ActiveValue, ColumnTrait, QueryFilter};
    use serde_json::json;

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::alpha::entities::enums::{Platform, RevisionOrigin, RunExit};
    use crate::alpha::entities::{schedules as schedule_rows, testcase_revisions, testcases};
    use crate::alpha::run_requests::RequestState;
    use crate::alpha::runs::pool::{Runner, RunnerPool};
    use crate::alpha::session::messages::RunFinished;
    use crate::entities::tenants;
    use crate::secrets::testing::TempStore;

    fn run(tenant_id: i32, schedule_id: Option<i64>, trigger: Trigger) -> Wanted {
        Wanted {
            tenant_id,
            testcase_id: Uuid::nil(),
            testcase_name: format!("of-{tenant_id}"),
            revision_id: Uuid::nil(),
            required_capabilities: Vec::new(),
            schedule_id,
            trigger,
            location: None,
            arguments: Map::new(),
            secrets: Vec::new(),
            packages: Vec::new(),
            files: Vec::new(),
            queued_at: Utc::now(),
            request: None,
        }
    }

    #[test]
    fn the_log_says_once_that_a_test_case_has_no_place_and_once_that_it_has_one_again() {
        let mut without_place = WithoutPlace::default();
        let (login, elsewhere) = (run(1, Some(7), Trigger::Schedule), Wanted { location: Some("oslo".to_owned()), ..run(1, None, Trigger::Manual) });
        let no_runner = NoPlace::NoRunnerAvailable { location: None };
        let no_desktop = NoPlace::CapabilityMissing { location: None, missing: vec!["desktop".to_owned()] };

        // A run that gets a place says nothing.
        assert_eq!(without_place.change(&login, None), None);
        // The first run without a place says it, the next ones do not.
        let begun = without_place.change(&login, Some(&no_runner)).unwrap();
        assert_eq!(begun, "The test case \"of-1\" of the tenant 1 cannot run, and its runs are stored as failed (no_runner_available) until this changes: No place can run this test case.");
        assert_eq!(without_place.change(&login, Some(&no_runner)), None);
        // Another reason is said, and so is the same test case at another location.
        assert!(without_place.change(&login, Some(&no_desktop)).unwrap().ends_with("(capability_missing) until this changes: No place has what this test case needs: desktop."));
        assert_eq!(without_place.change(&login, Some(&no_desktop)), None);
        assert!(without_place.change(&elsewhere, Some(&NoPlace::NoRunnerAvailable { location: Some("oslo".to_owned()) })).is_some());
        // The end is said once, for each of the two.
        assert_eq!(without_place.change(&login, None).unwrap(), "The test case \"of-1\" of the tenant 1 can run again");
        assert_eq!(without_place.change(&login, None), None);
        assert_eq!(without_place.change(&elsewhere, None).unwrap(), "The test case \"of-1\" of the tenant 1 can run again at the location \"oslo\"");
        assert!(without_place.0.is_empty());
    }

    #[test]
    fn the_headless_runs_get_the_seats_that_the_desktop_sessions_leave() {
        // 5 licensed sessions, 2 desktop sessions: 3 runs, however many slots there are.
        assert_eq!(parallel_runs(10, 5, 2), 3);
        // A container has no desktop sessions.
        assert_eq!(parallel_runs(10, 5, 0), 5);
        // Never more than the slots.
        assert_eq!(parallel_runs(2, 5, 0), 2);
        // The new line never takes a seat from a desktop session, and an invalid license gives zero.
        assert_eq!((parallel_runs(4, 2, 2), parallel_runs(4, 0, 0), parallel_runs(0, 5, 0)), (0, 0, 0));
    }

    #[test]
    fn the_queue_takes_one_run_for_each_schedule_and_lets_the_tenants_take_turns() {
        let mut queue = Queue::default();
        assert!(queue.push(run(1, Some(10), Trigger::Schedule)));
        assert!(queue.push(run(1, Some(11), Trigger::Schedule)));
        assert!(queue.push(run(2, Some(20), Trigger::Schedule)));
        // The schedule 10 has a run that waits. "Run now" is never refused for that.
        assert!(!queue.push(run(1, Some(10), Trigger::Schedule)));
        assert!(queue.push(run(1, Some(10), Trigger::Manual)));
        assert_eq!(queue.order(), [1, 2, 3, 4]);

        // The tenant 1 has a run in progress: the tenant 2 is next, before the older runs of 1.
        let first = queue.remove(1, true).unwrap();
        assert_eq!((queue.order(), queue.total_in_progress()), (vec![3, 2, 4], 1));
        // In progress, the run still holds its schedule.
        assert!(!queue.push(run(1, Some(10), Trigger::Schedule)));
        queue.ended(&first);
        assert_eq!((queue.order(), queue.total_in_progress()), (vec![2, 3, 4], 0));
        assert!(queue.push(run(1, Some(10), Trigger::Schedule)));

        // A run that leaves the queue without a start gives its schedule back too.
        assert_eq!(queue.remove(3, false).unwrap().schedule_id, Some(20));
        assert!(queue.push(run(2, Some(20), Trigger::Schedule)));
        assert!(queue.remove(99, true).is_none());
    }

    #[test]
    fn a_file_parameter_gets_the_file_named_by_the_run_or_by_itself_and_is_never_an_argument() {
        let declared: Vec<Declared> = serde_json::from_value(json!([
            {"name": "city", "type": "string"}, {"name": "data", "type": "file"}, {"name": "photo", "type": "file"}, {"name": "list", "type": "file"},
        ]))
        .unwrap();
        let given = json!({"city": "rome", "data": "customers", "list": 3}).as_object().cloned().unwrap();
        let pair = |parameter: &str, file: &str| (parameter.to_owned(), file.to_owned());
        assert_eq!(file_names(&declared, &given), [pair("data", "customers"), pair("photo", "photo")]);
        assert_eq!(Value::Object(arguments(&declared, Map::new(), given)), json!({"city": "rome"}));
    }

    #[test]
    fn the_queue_has_an_end_and_one_tenant_fills_half_of_it_at_most() {
        let mut queue = Queue::default();
        assert!((0..TENANT_WAITING_MAX).all(|_| queue.push(run(1, None, Trigger::Manual))));
        assert!(!queue.push(run(1, None, Trigger::Manual)));
        // The schedules of another tenant still find room.
        assert!(queue.push(run(2, Some(20), Trigger::Schedule)));
        assert!((1..TENANT_WAITING_MAX).all(|_| queue.push(run(2, None, Trigger::Manual))));
        assert_eq!(queue.waiting.len(), WAITING_MAX);
        assert!(!queue.push(run(3, None, Trigger::Manual)));
    }

    /// A scheduler on a new database, with the runs that leave it.
    struct Fixture {
        database: TestDatabase,
        _store: TempStore,
        secrets: Secrets,
        pool: Places,
        scheduler: Arc<Scheduler>,
        ended: mpsc::Receiver<Ended>,
    }

    impl Fixture {
        async fn new(licensed_sessions: usize) -> Self {
            let database = TestDatabase::with_alpha().await;
            let (_store, store) = TempStore::new();
            let secrets = Secrets::new(store);
            let pool: Places = RunnerPool::new(0, Vec::new());
            let settings = Settings { tick: Duration::from_secs(3600), time_limit: Duration::from_secs(60), store_screenshots: true };
            let (scheduler, ended) = Scheduler::new(database.db.clone(), secrets.clone(), pool.clone(), Box::new(move || licensed_sessions), settings);
            Self { database, _store, secrets, pool, scheduler, ended }
        }

        fn db(&self) -> &DatabaseConnection {
            &self.database.db
        }

        async fn tenant(&self, name: &str) -> i32 {
            tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(self.db()).await.unwrap().id
        }

        /// A test case with one revision, which is its head.
        async fn testcase(&self, tenant_id: i32, name: &str) -> Uuid {
            let (id, revision) = (Uuid::new_v4(), Uuid::new_v4());
            testcases::ActiveModel { id: ActiveValue::Set(id), tenant_id: ActiveValue::Set(tenant_id), name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(self.db()).await.unwrap();
            testcase_revisions::ActiveModel {
                id: ActiveValue::Set(revision),
                testcase_id: ActiveValue::Set(id),
                logic_sha256: ActiveValue::Set(vec![1; 32]),
                content_sha256: ActiveValue::Set(vec![2; 32]),
                archive: ActiveValue::Set(name.as_bytes().to_vec()),
                graph: ActiveValue::Set(json!({"testcase": {"parameters": [
                    {"name": "city", "type": "string"},
                    {"name": "region", "type": "string"},
                    {"name": "password", "type": "secret"},
                    {"name": "token", "type": "secret"},
                    {"name": "data", "type": "file"},
                ]}})),
                required_capabilities: ActiveValue::Set(vec!["browser".to_owned()]),
                size_bytes: ActiveValue::Set(1),
                origin: ActiveValue::Set(RevisionOrigin::Editor),
                ..Default::default()
            }
            .insert(self.db())
            .await
            .unwrap();
            let head = Expr::value(Some(revision));
            testcases::Entity::update_many().col_expr(testcases::Column::HeadRevisionId, head).filter(testcases::Column::Id.eq(id)).exec(self.db()).await.unwrap();
            id
        }

        async fn require(&self, testcase_id: Uuid, requirements: &str) {
            let text = Expr::value(Some(requirements.to_owned()));
            testcase_revisions::Entity::update_many().col_expr(testcase_revisions::Column::Requirements, text).filter(testcase_revisions::Column::TestcaseId.eq(testcase_id)).exec(self.db()).await.unwrap();
        }

        async fn schedule(&self, tenant_id: i32, testcase_id: Uuid, timeperiod_id: Option<i32>) -> i64 {
            schedule_rows::ActiveModel {
                tenant_id: ActiveValue::Set(tenant_id),
                testcase_id: ActiveValue::Set(testcase_id),
                interval_minutes: ActiveValue::Set(5),
                timeperiod_id: ActiveValue::Set(timeperiod_id),
                parameters: ActiveValue::Set(json!({"city": "rome"})),
                ..Default::default()
            }
            .insert(self.db())
            .await
            .unwrap()
            .id
        }

        async fn stored(&self, schedule_id: i64) -> Schedule {
            schedule_rows::Entity::find_by_id(schedule_id).one(self.db()).await.unwrap().unwrap()
        }

        async fn make_due(&self, schedule_id: i64) {
            let past = Expr::value(Utc::now() - chrono::Duration::minutes(1));
            schedule_rows::Entity::update_many().col_expr(schedule_rows::Column::NextRunAt, past).filter(schedule_rows::Column::Id.eq(schedule_id)).exec(self.db()).await.unwrap();
        }

        /// One connection of a runner of a tenant, as the runner endpoint gives it.
        fn connection(&self, runner: &str, tenant: i32, location: &str) -> oneshot::Receiver<Job> {
            let (connection, job) = oneshot::channel();
            let runner = Runner { name: runner.to_owned(), tenant, location: location.to_owned(), capabilities: vec!["browser".to_owned()], slots: 8 };
            assert!(self.pool.connected(runner, connection).is_ok());
            job
        }

        async fn next_ended(&mut self) -> Ended {
            tokio::time::timeout(Duration::from_secs(30), self.ended.recv()).await.expect("a run that left the scheduler").unwrap()
        }

        fn counts(&self) -> (usize, usize) {
            let status = self.scheduler.status();
            (status.waiting, status.in_progress)
        }
    }

    /// The runner of a connection gets its run and answers with `result`.
    async fn taken(job: oneshot::Receiver<Job>, result: Result<Executed, Failure>) -> Request {
        let (request, reply) = tokio::time::timeout(Duration::from_secs(30), job).await.expect("a run on the connection").unwrap();
        assert!(reply.send(result).is_ok());
        request
    }

    const LOST: Result<Executed, Failure> = Err(Failure::RunnerLost);

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_due_schedule_runs_once_at_a_time_inside_its_timeperiod() {
        let mut fixture = Fixture::new(5).await;
        let ours = fixture.tenant("ours").await;
        let testcase = fixture.testcase(ours, "login").await;
        let schedule = fixture.schedule(ours, testcase, None).await;
        // A timeperiod with no range has no moment inside.
        let never = timeperiods::ActiveModel {
            display_name: ActiveValue::Set("Never".to_owned()),
            object_name: ActiveValue::Set("never".to_owned()),
            ranges: ActiveValue::Set(json!({})),
            hash: ActiveValue::Set(String::new()),
            ..Default::default()
        }
        .insert(fixture.db())
        .await
        .unwrap()
        .id;
        let outside = fixture.schedule(ours, testcase, Some(never)).await;
        let (first, second) = (fixture.connection("rome-1", ours, "default"), fixture.connection("rome-1", ours, "default"));

        fixture.scheduler.pass().await.unwrap();
        assert_eq!(fixture.counts(), (0, 1));
        let moved = fixture.stored(schedule).await;
        assert!(moved.last_run_at.is_some() && moved.next_run_at.unwrap() > Utc::now() + chrono::Duration::minutes(4));
        // Outside its timeperiod a schedule moves on and no run is made.
        let skipped = fixture.stored(outside).await;
        assert!(skipped.last_run_at.is_none() && skipped.next_run_at.is_some());

        // Due again while its run goes on: skipped, and moved one interval on.
        fixture.make_due(schedule).await;
        fixture.scheduler.pass().await.unwrap();
        assert_eq!(fixture.counts(), (0, 1));
        let again = fixture.stored(schedule).await;
        assert!(again.last_run_at == moved.last_run_at && again.next_run_at.unwrap() > Utc::now());

        let request = taken(first, LOST).await;
        assert_eq!((request.archive.as_slice(), request.testcase_name.as_str(), request.trigger), (b"login".as_slice(), "login", Trigger::Schedule));
        assert_eq!((request.arguments.get("city"), request.time_limit, request.store_screenshots), (Some(&json!("rome")), Duration::from_secs(60), true));
        let ended = fixture.next_ended().await;
        assert_eq!((ended.run.schedule_id, ended.run.tenant_id, ended.run.testcase_id), (Some(schedule), ours, testcase));
        assert_eq!(ended.place, Some(Placed { runner: Some("rome-1".to_owned()), location: "default".to_owned() }));
        assert!(matches!(ended.end, End::Failed(Failure::RunnerLost)));
        assert_eq!(fixture.counts(), (0, 0));

        // After its run ended the schedule runs again when it is due.
        fixture.make_due(schedule).await;
        fixture.scheduler.pass().await.unwrap();
        let run_id = Uuid::new_v4();
        let finished = RunFinished { run_id, exit: RunExit::Ok, state: 0, duration_us: 1, error_code: None, error_message: None, report_path: None };
        let executed = Executed { runtime_version: "1.0.0".to_owned(), platform: Platform::Linux, finished, report: None };
        assert_eq!(taken(second, Ok(executed)).await.testcase_name, "login");
        let ended = fixture.next_ended().await;
        let End::Executed(executed) = &ended.end else { panic!("the run failed: {:?}", ended.end) };
        assert_eq!(executed.finished.run_id, run_id);
        assert!(ended.started_at >= ended.run.queued_at);
        fixture.database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn the_license_limits_the_runs_and_a_run_without_a_place_fails() {
        let mut fixture = Fixture::new(2).await;
        let (ours, others) = (fixture.tenant("ours").await, fixture.tenant("others").await);
        let (login, search, theirs) = (fixture.testcase(ours, "login").await, fixture.testcase(ours, "search").await, fixture.testcase(others, "theirs").await);
        for (tenant, testcase) in [(ours, login), (ours, search), (others, theirs)] {
            fixture.schedule(tenant, testcase, None).await;
        }
        let connections = [fixture.connection("rome-1", ours, "default"), fixture.connection("oslo-1", others, "default"), fixture.connection("rome-1", ours, "default")];

        // Three runs are due and three slots are free, but the license has two seats.
        fixture.scheduler.pass().await.unwrap();
        assert_eq!(fixture.counts(), (1, 2));
        let [first, second, third] = connections;
        // The second seat went to the other tenant, before the second run of the first one.
        let mut started = vec![taken(first, LOST).await.testcase_name, taken(second, LOST).await.testcase_name];
        started.sort();
        assert_eq!(started, ["login", "theirs"]);
        fixture.next_ended().await;
        fixture.next_ended().await;
        fixture.scheduler.pass().await.unwrap();
        assert_eq!(taken(third, LOST).await.testcase_name, "search");
        fixture.next_ended().await;

        // "Run now" needs a test case of the tenant that asks.
        let ask = |tenant_id, testcase_id, location: Option<&str>| RunNow { tenant_id, testcase_id, revision_id: None, location: location.map(str::to_owned), arguments: Map::new() };
        assert_eq!(fixture.scheduler.run_now(ask(others, login, None)).await.unwrap(), Asked::NotFound);
        assert!(matches!(fixture.scheduler.run_now(ask(ours, login, Some("oslo"))).await.unwrap(), Asked::Queued { .. }));
        let manual = fixture.connection("rome-1", ours, "default");
        fixture.scheduler.pass().await.unwrap();
        // No place has the location: the run fails at once, it does not wait.
        let refused = fixture.next_ended().await;
        assert!(refused.place.is_none() && refused.run.trigger == Trigger::Manual);
        let End::NoPlace(no_place) = refused.end else { panic!("the run had a place") };
        assert_eq!((no_place.code(), no_place.to_string().as_str()), ("no_runner_available", "No place can run this test case at the location \"oslo\"."));

        // "Run now" wakes the loop, however long its tick is.
        let shutdown = CancellationToken::new();
        let looping = tokio::spawn(Arc::clone(&fixture.scheduler).run(shutdown.clone()));
        let Asked::Queued { request_id } = fixture.scheduler.run_now(ask(ours, login, Some("default"))).await.unwrap() else { panic!("the run is not in the queue") };
        assert_eq!(taken(manual, LOST).await.trigger, Trigger::Manual);
        // Its request says that it runs, to its tenant only.
        assert_eq!(fixture.scheduler.requests().status(request_id, ours).map(|status| status.state), Some(RequestState::Running));
        assert_eq!(fixture.scheduler.requests().status(request_id, others), None);
        assert_eq!(fixture.next_ended().await.run.schedule_id, None);
        shutdown.cancel();
        looping.await.unwrap();

        // A desktop session holds a seat of the license, also when idle.
        let _idle = fixture.connection("rome-1", ours, "default");
        assert_eq!(fixture.scheduler.seats().await.unwrap(), 2);
        crate::entities::agents::ActiveModel {
            domain: ActiveValue::Set(".".to_owned()),
            username: ActiveValue::Set("alyvix01".to_owned()),
            width: ActiveValue::Set(1920),
            height: ActiveValue::Set(1080),
            scaling_factor: ActiveValue::Set(100),
            testcase_waiting_period: ActiveValue::Set(10),
            agent_waiting_period: ActiveValue::Set(10),
            ..Default::default()
        }
        .insert(fixture.db())
        .await
        .unwrap();
        assert_eq!(fixture.scheduler.seats().await.unwrap(), 1);
        fixture.database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_run_gets_the_declared_values_of_its_tenant_and_only_the_allowed_packages() {
        let mut fixture = Fixture::new(5).await;
        let (ours, others) = (fixture.tenant("ours").await, fixture.tenant("others").await);
        let login = fixture.testcase(ours, "login").await;
        fixture.schedule(ours, login, None).await;
        let values = |pairs: &[(&str, &str)]| pairs.iter().map(|(name, value)| ((*name).to_owned(), json!(value))).collect::<Map<String, Value>>();
        parameters::replace(fixture.db(), ours, values(&[("city", "milan"), ("region", "lazio"), ("unknown", "x"), ("data", "file.csv"), ("password", "plain")])).await.unwrap();
        parameters::replace(fixture.db(), others, values(&[("region", "theirs")])).await.unwrap();
        for (tenant, name, value) in [(ours, "password", "s3cret"), (ours, "unused", "u"), (others, "token", "theirs")] {
            assert!(tenant_secrets::put(&fixture.secrets, tenant, name.to_owned(), crate::secrets::SecretString::new(value)).await.unwrap());
        }
        let connection = fixture.connection("rome-1", ours, "default");

        // The schedule says the city; the tenant gives the region. A name that the revision does
        // not declare as a value is not sent, and neither is a secret of another tenant.
        fixture.scheduler.pass().await.unwrap();
        let request = taken(connection, LOST).await;
        assert_eq!(request.arguments, values(&[("city", "rome"), ("region", "lazio")]));
        let secrets: Vec<(&str, &str)> = request.secrets.iter().map(|(name, value)| (name.as_str(), value.expose())).collect();
        assert_eq!(secrets, [("password", "s3cret")]);
        fixture.next_ended().await;

        // A package that the allow list of the tenant does not have with that version: the run
        // fails before it looks for a place. The list of another tenant does not count.
        fixture.require(login, "# pinned\nNumPy==2.0.0\n").await;
        let numpy = |version: &str| vec![packages::Allowed { name: "numpy".to_owned(), version: version.to_owned(), hashes: vec![[7; 32], [9; 32]] }];
        packages::replace(fixture.db(), ours, numpy("1.0.0")).await.unwrap();
        packages::replace(fixture.db(), others, numpy("2.0.0")).await.unwrap();
        let ask = RunNow { tenant_id: ours, testcase_id: login, revision_id: None, location: None, arguments: Map::new() };
        assert!(matches!(fixture.scheduler.run_now(ask).await.unwrap(), Asked::Queued { .. }));
        let refused = fixture.next_ended().await;
        assert!(refused.place.is_none() && refused.run.trigger == Trigger::Manual);
        let End::Refused(refused) = refused.end else { panic!("the run was not refused: {:?}", refused.end) };
        assert_eq!((refused.code(), refused.to_string().contains("numpy==2.0.0")), ("package_not_allowed", true));
        assert_eq!(fixture.counts(), (0, 0));

        // With the version in its allow list the run starts, and takes every hash of the list.
        packages::replace(fixture.db(), ours, numpy("2.0.0")).await.unwrap();
        let connection = fixture.connection("rome-1", ours, "default");
        let ask = RunNow { tenant_id: ours, testcase_id: login, revision_id: None, location: None, arguments: Map::new() };
        assert!(matches!(fixture.scheduler.run_now(ask).await.unwrap(), Asked::Queued { .. }));
        fixture.scheduler.pass().await.unwrap();
        let request = taken(connection, LOST).await;
        assert_eq!(request.arguments, values(&[("city", "milan"), ("region", "lazio")]));
        let sent: Vec<(&str, &str, Vec<[u8; 32]>)> = request.packages.iter().map(|package| (package.name.as_str(), package.version.as_str(), package.hashes.as_slice().iter().map(|hash| hash.0).collect())).collect();
        assert_eq!(sent, [("numpy", "2.0.0", vec![[7; 32], [9; 32]])]);
        fixture.next_ended().await;
        fixture.database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_runner_gets_each_allowed_package_list_of_the_enabled_schedules_of_its_tenant_once() {
        let fixture = Fixture::new(5).await;
        let db = fixture.db();
        let (ours, others, lone) = (fixture.tenant("ours").await, fixture.tenant("others").await, fixture.tenant("lone").await);
        let allowed = |name: &str, version: &str| packages::Allowed { name: name.to_owned(), version: version.to_owned(), hashes: vec![[7; 32], [9; 32]] };
        packages::replace(db, ours, vec![allowed("numpy", "2.0.0"), allowed("requests", "2.32.3")]).await.unwrap();
        packages::replace(db, others, vec![allowed("pandas", "2.2.0")]).await.unwrap();
        let scheduled = async |tenant: i32, name: &str, requirements: Option<&str>| {
            let testcase = fixture.testcase(tenant, name).await;
            if let Some(requirements) = requirements {
                fixture.require(testcase, requirements).await;
            }
            fixture.schedule(tenant, testcase, None).await
        };

        // Two schedules of one test case and one of another, with the same list: one list, with
        // every hash of the allow list.
        let login = scheduled(ours, "login", Some("NumPy==2.0.0\n")).await;
        let login = fixture.stored(login).await.testcase_id;
        fixture.schedule(ours, login, None).await;
        scheduled(ours, "search", Some("# the same\nnumpy==2.0.0\n")).await;
        // A list that the allow list refuses, a disabled schedule, a test case without packages,
        // and the schedule of another tenant give nothing.
        scheduled(ours, "refused", Some("numpy==1.0.0\n")).await;
        let disabled = scheduled(ours, "disabled", Some("requests==2.32.3\n")).await;
        schedule_rows::Entity::update_many().col_expr(schedule_rows::Column::Enabled, Expr::value(false)).filter(schedule_rows::Column::Id.eq(disabled)).exec(db).await.unwrap();
        scheduled(ours, "plain", None).await;
        scheduled(others, "theirs", Some("pandas==2.2.0\n")).await;

        let named = |lists: Vec<Vec<Package>>| lists.iter().map(|list| list.iter().map(|package| format!("{}=={} {}", package.name.as_str(), package.version.as_str(), package.hashes.as_slice().len())).collect::<Vec<String>>()).collect::<Vec<Vec<String>>>();
        assert_eq!(named(package_lists(db, ours).await.unwrap()), [["numpy==2.0.0 2"]]);
        assert_eq!(named(package_lists(db, others).await.unwrap()), [["pandas==2.2.0 2"]]);
        assert!(package_lists(db, lone).await.unwrap().is_empty());
        // Enabled again, the schedule gives its list, after the lists of the older schedules.
        schedule_rows::Entity::update_many().col_expr(schedule_rows::Column::Enabled, Expr::value(true)).filter(schedule_rows::Column::Id.eq(disabled)).exec(db).await.unwrap();
        assert_eq!(named(package_lists(db, ours).await.unwrap()), [["numpy==2.0.0 2"], ["requests==2.32.3 2"]]);
        fixture.database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_run_gets_the_file_of_its_tenant_that_the_schedule_names_or_the_one_of_the_parameter() {
        let mut fixture = Fixture::new(5).await;
        let (ours, others) = (fixture.tenant("ours").await, fixture.tenant("others").await);
        let login = fixture.testcase(ours, "login").await;
        for (tenant_id, name, file_name) in [(ours, "data", "data.csv"), (ours, "customers", "customers.csv"), (others, "theirs", "theirs.csv")] {
            let file = files::NewFile { name: name.to_owned(), file_name: file_name.to_owned(), sha256: [0; 32], content: format!("{name} of {tenant_id}").into_bytes() };
            assert_eq!(files::put(fixture.db(), tenant_id, file).await.unwrap(), files::Put::Stored);
        }
        let given = |request: &Request| request.files.iter().map(|(parameter, file)| (parameter.clone(), file.file_name.as_str().to_owned(), file.content.clone())).collect::<Vec<_>>();
        let ask = |arguments: Value| RunNow { tenant_id: ours, testcase_id: login, revision_id: None, location: None, arguments: arguments.as_object().cloned().unwrap() };

        // Without a value the parameter gets the file with its own name.
        let connection = fixture.connection("rome-1", ours, "default");
        assert!(matches!(fixture.scheduler.run_now(ask(json!({}))).await.unwrap(), Asked::Queued { .. }));
        fixture.scheduler.pass().await.unwrap();
        let request = taken(connection, LOST).await;
        assert_eq!(given(&request), [("data".to_owned(), "data.csv".to_owned(), format!("data of {ours}").into_bytes())]);
        fixture.next_ended().await;

        // The schedule names another file of the tenant; it is not an argument.
        let schedule = fixture.schedule(ours, login, None).await;
        let named = Expr::value(json!({"city": "rome", "data": "customers"}));
        schedule_rows::Entity::update_many().col_expr(schedule_rows::Column::Parameters, named).filter(schedule_rows::Column::Id.eq(schedule)).exec(fixture.db()).await.unwrap();
        let connection = fixture.connection("rome-1", ours, "default");
        fixture.scheduler.pass().await.unwrap();
        let request = taken(connection, LOST).await;
        assert_eq!(given(&request), [("data".to_owned(), "customers.csv".to_owned(), format!("customers of {ours}").into_bytes())]);
        assert_eq!(Value::Object(request.arguments), json!({"city": "rome"}));
        fixture.next_ended().await;

        // A file of another tenant, or one that is not there, is not given: the runtime refuses
        // the run and names the parameter.
        for name in ["theirs", "missing"] {
            let connection = fixture.connection("rome-1", ours, "default");
            assert!(matches!(fixture.scheduler.run_now(ask(json!({"data": name}))).await.unwrap(), Asked::Queued { .. }));
            fixture.scheduler.pass().await.unwrap();
            assert!(taken(connection, LOST).await.files.is_empty());
            fixture.next_ended().await;
        }
        fixture.database.drop().await;
    }
}
