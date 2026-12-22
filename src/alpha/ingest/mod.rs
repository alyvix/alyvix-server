// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Storing a run. `report` reads the report file as untrusted input into the rows of the database,
//! `store` writes them in one transaction, and [`run`] does both for every run that leaves the
//! scheduler.

pub mod report;
pub mod store;

use std::ops::RangeInclusive;
use std::path::Path;

use alyvix_format::Limits;
use chrono::{DateTime, Duration, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, EntityTrait};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use self::store::{Assigned, Failed, Origin, StoreError, store, store_failed};
use crate::alpha::entities::enums::RunTrigger;
use crate::alpha::entities::schedules;
use crate::alpha::repositories::runners;
use crate::alpha::run_requests::{RequestState, RequestStatus};
use crate::alpha::runs::run::{Executed, Failure, REPORT_MAX_BYTES};
use crate::alpha::scheduler::{End, Ended, in_timeperiod};
use crate::alpha::session::messages::Trigger;
use crate::entities::settings;
use crate::repositories::storage::{self, STORAGE_FULL};
use crate::services::publication::MeasuresPublisher;

/// The clock of a runner may differ from the one of the server by this much.
const CLOCK_MARGIN: Duration = Duration::minutes(10);
/// The code of a run whose report is missing, cannot be read or is of another run, and of an
/// uploaded report that is refused.
pub const REPORT_INVALID: &str = "report_invalid";
/// A database that does not answer is asked again after this time.
const DATABASE_RETRY: std::time::Duration = std::time::Duration::from_secs(30);
/// The times a run is given to a database that answers and still gives an error.
const REFUSALS_MAX: u32 = 2;

/// What the row of a run says of the server that stored it.
pub struct Server {
    pub id: String,
    pub hostname: String,
}

/// Why a "run now" has no run to open, for a user.
const NOT_STORED: &str = "The run ended, but the server could not store it. Ask the administrator: the log of the server says why.";

/// The longest message of a failed run that is stored.
const MESSAGE_MAX_CHARS: usize = 2000;
/// The longest code of a failed run.
const CODE_MAX_BYTES: usize = 64;
/// The code of a failed run whose own code is not a short word.
const CODE_NOT_A_WORD: &str = "run_failed";

/// The code and the message of a failed run as they are stored. Some of them come from a runner
/// or from a runtime on it, which the server does not trust: a code is a short word of letters,
/// digits and `_`, `.` or `-`, and a message is cut at [`MESSAGE_MAX_CHARS`] and has no zero
/// character, which the database does not store.
fn bounded<'a>(code: &'a str, message: &str) -> (&'a str, String) {
    let is_word = (1..=CODE_MAX_BYTES).contains(&code.len()) && code.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'));
    (if is_word { code } else { CODE_NOT_A_WORD }, message.chars().take(MESSAGE_MAX_CHARS).map(|character| if character == '\0' { '\u{fffd}' } else { character }).collect())
}

/// Stores the runs that leave the scheduler, one at a time, until `shutdown`. A run that the stop
/// of the server interrupts is not stored: it says nothing of its test case. While the database
/// does not answer, the run that is being stored waits and the next ones wait behind it. Each
/// stored run is published by `publisher`, which this job never waits for. `quota_mb` is the
/// storage quota of a tenant that has none of its own (`server.tenant_storage_quota_mb`).
pub async fn run(db: DatabaseConnection, server: Server, quota_mb: u32, publisher: MeasuresPublisher, mut ended: mpsc::Receiver<Ended>, shutdown: CancellationToken) {
    loop {
        let next = tokio::select! {
            () = shutdown.cancelled() => return,
            next = ended.recv() => next,
        };
        let Some(next) = next else { return };
        take(&db, &server, quota_mb, &publisher, next, DATABASE_RETRY, &shutdown).await;
    }
}

/// Stores one run, deletes its report file from the spool and publishes the run. An outage of
/// the database loses no run: while the database does not answer, it is asked again every `retry`
/// until the server stops. A run is given up when the database answers and still gives an error
/// for it.
async fn take(db: &DatabaseConnection, server: &Server, quota_mb: u32, publisher: &MeasuresPublisher, ended: Ended, retry: std::time::Duration, shutdown: &CancellationToken) {
    let report = match &ended.end {
        End::Executed(Executed { report: Some(path), .. }) => Some(path.as_path()),
        _ => None,
    };
    // The run ended before it waited for the database.
    let ended_at = Utc::now();
    let mut refusals = 0;
    let error = 'stored: loop {
        let error = match stored(db, server, quota_mb, &ended, report, ended_at).await {
            Ok(run_id) => {
                if let Some(request) = &ended.run.request {
                    request.ended(request_status(&ended.end, run_id));
                }
                if let Some(path) = report
                    && let Err(error) = tokio::fs::remove_file(path).await
                {
                    tracing::error!("The report file {} of a stored run cannot be deleted: {error}", path.display());
                }
                if let Some(run_id) = run_id {
                    publisher.schedule_run(ended.run.tenant_id, run_id);
                }
                return;
            }
            Err(error) => error,
        };
        if db.ping().await.is_ok() {
            // Once more: the connection may have been cut in the middle of the run.
            refusals += 1;
            if refusals == REFUSALS_MAX {
                break error;
            }
            continue;
        }
        tracing::error!("The database does not answer, a run of the test case \"{}\" waits to be stored: {error}", ended.run.testcase_name);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break 'stored error,
                () = tokio::time::sleep(retry) => {}
            }
            if db.ping().await.is_ok() {
                break;
            }
        }
    };
    if let Some(request) = &ended.run.request {
        request.ended(RequestStatus { state: RequestState::NotStored, run_id: None, reason: Some(NOT_STORED.to_owned()) });
    }
    // shortcut: a report file that stays in the spool is not taken again, an editor can upload it
    // (`POST /alpha/v1/{tenant_name}/runs`); a job that takes them when files are found there.
    match report {
        Some(path) => tracing::error!("A run of the test case \"{}\" was not stored, its report stays in {}: {error}", ended.run.testcase_name, path.display()),
        None => tracing::error!("A run of the test case \"{}\" was not stored: {error}", ended.run.testcase_name),
    }
}

/// Where a "run now" is once its run is stored: `stored` is the run that got its row now. A run
/// that was stored already is the one of its report. A run that never had a place, was refused
/// before it had one, or whose process did not start, did not start; the failed run that says
/// why is stored all the same.
fn request_status(end: &End, stored: Option<Uuid>) -> RequestStatus {
    let run_id = stored.or(match end {
        End::Executed(executed) => Some(executed.finished.run_id),
        _ => None,
    });
    let not_started = match end {
        End::NoPlace(no_place) => Some(no_place.to_string()),
        End::Refused(refused) => Some(refused.to_string()),
        End::Failed(failure @ (Failure::Start(_) | Failure::Refused { .. })) => Some(failure.to_string()),
        End::Failed(_) | End::Executed(_) => None,
    };
    match (not_started, run_id) {
        (Some(reason), run_id) => RequestStatus { state: RequestState::NotStarted, run_id, reason: Some(reason) },
        (None, Some(run_id)) => RequestStatus { state: RequestState::Finished, run_id: Some(run_id), reason: None },
        (None, None) => RequestStatus { state: RequestState::NotStored, run_id: None, reason: Some(NOT_STORED.to_owned()) },
    }
}

/// `Ok`: the run has its row, or it must have none. The run that got its row now, if one did; a
/// run that was stored already is not one. An error is of the database only. The report of a
/// tenant that has no room left is not read: the run is stored as failed with
/// [`STORAGE_FULL`].
async fn stored(db: &DatabaseConnection, server: &Server, quota_mb: u32, ended: &Ended, report: Option<&Path>, ended_at: DateTime<Utc>) -> Result<Option<Uuid>, DbErr> {
    let run = &ended.run;
    // The schedule may be deleted while its run goes on: the run is stored without it.
    let schedule = match run.schedule_id {
        Some(id) => schedules::Entity::find_by_id(id).one(db).await?,
        None => None,
    };
    // The second look at the timeperiod: a run that ends outside it is not stored, as in Alyvix 4.
    if run.trigger == Trigger::Schedule
        && let Some(schedule) = &schedule
        && !in_timeperiod(db, schedule).await?
    {
        tracing::info!("A run of the test case \"{}\" is not stored: it ended outside the timeperiod of its schedule", run.testcase_name);
        return Ok(None);
    }
    let place = ended.place.as_ref();
    let runner_id = match place {
        Some(place) => runners::id_by_name(db, &place.runner).await?,
        None => None,
    };
    let origin = Origin {
        tenant_id: run.tenant_id,
        trigger: match run.trigger {
            Trigger::Schedule => RunTrigger::Schedule,
            Trigger::Manual => RunTrigger::Manual,
        },
        schedule_id: schedule.map(|schedule| schedule.id),
        server_id: &server.id,
        runner_id,
        location: place.map(|place| place.location.as_str()).or(run.location.as_deref()),
    };
    // A little more than the run when other runs were stored before this one.
    let since_start = (ended_at - ended.started_at).num_microseconds().unwrap_or(i64::MAX);
    let (code, message, duration_us) = match (&ended.end, report) {
        (End::Failed(failure), _) => {
            // The text can come from a runner: the log gets a bounded part of it.
            tracing::warn!("A run of the test case \"{}\" failed: {}", run.testcase_name, bounded(failure.code(), &format!("{failure:?}")).1);
            (failure.code(), failure.to_string(), since_start)
        }
        (End::NoPlace(no_place), _) => (no_place.code(), no_place.to_string(), 0),
        (End::Refused(refused), _) => (refused.code(), refused.to_string(), 0),
        (End::Executed(executed), None) => {
            let finished = &executed.finished;
            let message = finished.error_message.clone().unwrap_or_else(|| "The run ended without a report.".to_owned());
            (finished.error_code.as_deref().unwrap_or(REPORT_INVALID), message, i64::try_from(finished.duration_us).unwrap_or(i64::MAX))
        }
        (End::Executed(executed), Some(path)) => match storage::room(db, run.tenant_id, quota_mb).await? {
            Err(full) => {
                tracing::warn!("The report of a run of the test case \"{}\" was not stored: tenant {} has no room left ({})", run.testcase_name, run.tenant_id, full.numbers());
                (STORAGE_FULL, format!("The run ended, but its report was not stored: this tenant has no room left on the server ({}). The server removes its oldest runs to make room. If it happens again, an administrator of the server can raise the storage quota of the tenant.", full.numbers()), since_start)
            }
            Ok(()) => {
                let assigned = Assigned { testcase_id: run.testcase_id, revision_id: run.revision_id, run_id: executed.finished.run_id };
                let believed = ended.started_at - CLOCK_MARGIN..=ended_at + CLOCK_MARGIN;
                let refusal = match store_report(db, &origin, &assigned, path, believed).await? {
                    Ok(stored) => {
                        tracing::debug!("The run {} of the test case \"{}\" is stored", assigned.run_id, run.testcase_name);
                        return Ok(stored);
                    }
                    Err(refusal) => refusal,
                };
                tracing::warn!("The report of a run of the test case \"{}\" was refused: {refusal}", run.testcase_name);
                (REPORT_INVALID, refusal, since_start)
            }
        },
    };
    let (code, message) = bounded(code, &message);
    let failed = Failed { testcase_id: run.testcase_id, revision_id: run.revision_id, hostname: &server.hostname, started_at: ended.started_at, duration_us, code, message: &message, arguments: &run.arguments };
    store_failed(db, &origin, &failed).await.map(Some)
}

/// The starts that an uploaded report may name: from `hours` before `now` to the clock margin
/// after it. The retention of the runs derives from it what it deletes and drops.
pub fn within_retention(now: DateTime<Utc>, hours: i32) -> RangeInclusive<DateTime<Utc>> {
    now - Duration::hours(i64::from(hours.max(0)))..=now + CLOCK_MARGIN
}

/// The starts that an uploaded report may name: inside the retention of the runs, the longer of
/// the two periods of the settings (in hours, as the cleaner reads them), until a little after
/// now. So an uploader cannot make the partitions of any month it names.
pub async fn upload_believed(db: &impl ConnectionTrait, now: DateTime<Utc>) -> Result<RangeInclusive<DateTime<Utc>>, DbErr> {
    let row = settings::Entity::find_by_id(settings::SETTINGS_ROW_ID).one(db).await?.ok_or_else(|| DbErr::RecordNotFound("the settings row".to_owned()))?;
    Ok(within_retention(now, row.successful_retention_period.max(row.failed_retention_period)))
}

/// Reads a report file and stores its run. `Ok`: the run that got its row now, or `None` when it
/// was stored already. `Err`: the report was refused, and why, in words that a user may read.
async fn store_report(db: &DatabaseConnection, origin: &Origin<'_>, assigned: &Assigned, path: &Path, believed: RangeInclusive<DateTime<Utc>>) -> Result<Result<Option<Uuid>, String>, DbErr> {
    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::error!("The report file {} cannot be read: {error}", path.display());
            return Ok(Err("The report of the run cannot be read.".to_owned()));
        }
    };
    let limits = Limits { max_archive_bytes: REPORT_MAX_BYTES, ..Limits::default() };
    let report = match tokio::task::spawn_blocking(move || report::read(&bytes, &limits)).await {
        Ok(Ok(report)) => report,
        Ok(Err(invalid)) => return Ok(Err(invalid.to_string())),
        Err(error) => {
            tracing::error!("Reading the report file {} stopped: {error}", path.display());
            return Ok(Err("The report of the run cannot be read.".to_owned()));
        }
    };
    match store(db, origin, Some(assigned), report, believed).await {
        Ok(run_id) => Ok(Ok(Some(run_id))),
        Err(StoreError::Duplicate) => {
            tracing::warn!("The run {} was stored already", assigned.run_id);
            Ok(Ok(None))
        }
        Err(StoreError::Refused(message)) => Ok(Err(message)),
        Err(StoreError::Db(error)) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use alyvix_format::{Archive, ReportManifest};
    use sea_orm::sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use sea_orm::{ActiveModelTrait, ActiveValue, ConnectionTrait};
    use serde_json::{Map, json};
    use uuid::Uuid;

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::alpha::entities::enums::{RevisionOrigin, RunExit};
    use crate::alpha::entities::{testcase_revisions, testcases};
    use crate::alpha::packages::{Pin, Refused};
    use crate::alpha::repositories::runners::NewRunner;
    use crate::alpha::run_requests::RunRequests;
    use crate::alpha::runs::pool::NoPlace;
    use crate::alpha::scheduler::{Placed, Wanted};
    use crate::alpha::session::messages::RunFinished;
    use crate::db::statement;
    use crate::entities::{open_telemetry, tenants, timeperiods};
    use crate::integrations::nats::NatsPublisher;
    use crate::integrations::otel::OtelExporter;
    use crate::pki::InternalCa;
    use crate::secrets::testing::TempStore;
    use crate::secrets::{SecretKey, SecretString, Secrets};

    #[test]
    fn what_a_runner_says_of_a_failed_run_is_stored_as_a_short_code_and_a_message_with_an_end() {
        assert_eq!(bounded("packages_hash_mismatch", "No."), ("packages_hash_mismatch", "No.".to_owned()));
        assert_eq!(bounded("E-12.a", "").0, "E-12.a");
        let long = "x".repeat(CODE_MAX_BYTES + 1);
        for code in ["", "two words", "a\nb", "caf\u{e9}", long.as_str()] {
            assert_eq!(bounded(code, "").0, CODE_NOT_A_WORD, "{code:?}");
        }
        assert_eq!(bounded("x", &"\u{e9}".repeat(MESSAGE_MAX_CHARS + 5)).1, "\u{e9}".repeat(MESSAGE_MAX_CHARS));
        assert_eq!(bounded("x", "a\0b").1, "a\u{fffd}b");
    }

    #[test]
    fn an_upload_may_start_within_the_retention_and_a_little_after_now() {
        let now = Utc::now();
        assert_eq!(within_retention(now, 72), now - Duration::hours(72)..=now + Duration::minutes(10));
        assert_eq!(within_retention(now, -5), now..=now + Duration::minutes(10));
    }

    const SOON: std::time::Duration = std::time::Duration::from_millis(10);

    fn server() -> Server {
        Server { id: "server-1".to_owned(), hostname: "server-host".to_owned() }
    }

    /// A publisher with a secrets store of its own, and its OpenTelemetry exporter. A tenant
    /// without channels publishes nothing.
    fn publisher(db: &DatabaseConnection) -> (TempStore, Secrets, Arc<OtelExporter>, MeasuresPublisher) {
        let (folder, store) = TempStore::new();
        let (secrets, otel) = (Secrets::new(store), Arc::new(OtelExporter::new()));
        let publisher = MeasuresPublisher::new(db.clone(), secrets.clone(), Arc::new(NatsPublisher::new(secrets.clone())), Arc::clone(&otel));
        (folder, secrets, otel, publisher)
    }

    /// A run of a tenant that ended with a file in the spool, and the file. It is not a report.
    fn ended_with_file(tenant_id: i32) -> (Ended, PathBuf) {
        let path = std::env::temp_dir().join(format!("alyvix-ingest-test-{}.alyvix-report", Uuid::new_v4().simple()));
        std::fs::write(&path, b"not a report").unwrap();
        let run = Wanted {
            tenant_id,
            testcase_id: Uuid::new_v4(),
            testcase_name: "portal_login".to_owned(),
            revision_id: Uuid::new_v4(),
            required_capabilities: Vec::new(),
            schedule_id: None,
            trigger: Trigger::Manual,
            location: None,
            arguments: Map::new(),
            secrets: Vec::new(),
            packages: Vec::new(),
            files: Vec::new(),
            queued_at: Utc::now(),
            request: None,
        };
        let finished = RunFinished { run_id: Uuid::new_v4(), exit: RunExit::Failed, state: 3, duration_us: 7, error_code: None, error_message: None, report_path: None };
        let end = End::Executed(Executed { finished, report: Some(path.clone()) });
        (Ended { run, place: None, started_at: Utc::now(), end }, path)
    }

    #[tokio::test]
    async fn a_run_waits_while_the_database_does_not_answer_and_keeps_its_report_when_the_server_stops() {
        // Nothing listens on this port, and a connection is given up soon.
        let pool = PgPoolOptions::new().acquire_timeout(std::time::Duration::from_millis(100));
        let db = DatabaseConnection::from(pool.connect_lazy_with(PgConnectOptions::new().host("127.0.0.1").port(1)));
        let (ended, path) = ended_with_file(1);
        let (server, shutdown, (_store, _, _, publisher)) = (server(), CancellationToken::new(), publisher(&db));
        let take = take(&db, &server, 0, &publisher, ended, SOON, &shutdown);
        tokio::pin!(take);
        // It still waits after many times the time between two tries.
        assert!(tokio::time::timeout(std::time::Duration::from_millis(600), &mut take).await.is_err());
        shutdown.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(10), take).await.expect("the stop of the server ends the wait");
        assert!(path.exists());
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_run_that_the_database_refuses_while_it_answers_is_given_up_and_keeps_its_report() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        // No tenant has this id, so the row of the run breaks a rule of the database at every try.
        let (mut ended, path) = ended_with_file(i32::MAX);
        let requests = Arc::new(RunRequests::default());
        let request = requests.queued(i32::MAX);
        ended.run.request = Some(request.clone());
        let (server, shutdown, (_store, _, _, publisher)) = (server(), CancellationToken::new(), publisher(db));
        tokio::time::timeout(std::time::Duration::from_secs(30), take(db, &server, 0, &publisher, ended, SOON, &shutdown)).await.expect("a refused run does not wait");
        let runs: i64 = db.query_one_raw(statement("SELECT count(*) FROM alpha.runs", [])).await.unwrap().unwrap().try_get_by(0_usize).unwrap();
        assert_eq!((runs, path.exists()), (0, true));
        // Who asked for the run learns that it was not stored.
        assert_eq!(requests.status(request.id, i32::MAX).map(|status| status.state), Some(RequestState::NotStored));
        std::fs::remove_file(path).unwrap();
        database.drop().await;
    }

    /// The report of the fixtures of the runtime repository, and a tenant with the test case of the
    /// report and the revision that the report holds.
    struct Fixture {
        bytes: Vec<u8>,
        manifest: ReportManifest,
        /// The start that the report names: 2026-12-03.
        reported_start: DateTime<Utc>,
        tenant_id: i32,
        revision_id: Uuid,
    }

    async fn fixture(db: &DatabaseConnection) -> Fixture {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../alyvix-alpha/alyvix/spec/fixtures/archives/portal_login_timeout.report.alyvix");
        let bytes = std::fs::read(path).unwrap();
        let manifest = Archive::read(&bytes, &Limits::default()).unwrap().report_manifest().unwrap();
        let reported_start = report::read(&bytes, &Limits::default()).unwrap().run.started_at;
        let tenant_id = tenants::ActiveModel { name: ActiveValue::Set("ours".to_owned()), ..Default::default() }.insert(db).await.unwrap().id;
        testcases::ActiveModel { id: ActiveValue::Set(manifest.testcase_id), tenant_id: ActiveValue::Set(tenant_id), name: ActiveValue::Set("portal_login".to_owned()), ..Default::default() }.insert(db).await.unwrap();
        let revision_id = testcase_revisions::ActiveModel {
            id: ActiveValue::Set(Uuid::new_v4()),
            testcase_id: ActiveValue::Set(manifest.testcase_id),
            logic_sha256: ActiveValue::Set(manifest.logic_sha256.0.to_vec()),
            content_sha256: ActiveValue::Set(manifest.content_sha256.0.to_vec()),
            archive: ActiveValue::Set(Vec::new()),
            graph: ActiveValue::Set(json!({})),
            required_capabilities: ActiveValue::Set(Vec::new()),
            size_bytes: ActiveValue::Set(0),
            origin: ActiveValue::Set(RevisionOrigin::Editor),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
        .id;
        Fixture { bytes, manifest, reported_start, tenant_id, revision_id }
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn every_run_that_leaves_the_scheduler_gets_its_row_and_its_report_file_is_deleted() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let spool = std::env::temp_dir().join(format!("alyvix-ingest-test-{}", Uuid::new_v4().simple()));
        std::fs::create_dir(&spool).unwrap();
        let Fixture { bytes, manifest, reported_start, tenant_id, revision_id } = fixture(db).await;
        let testcase_id = manifest.testcase_id;

        // A runner and two schedules: one of them has a timeperiod with no moment inside.
        let (runner, _token) = runners::create(db, NewRunner { name: "rome-1", tenant_id, location: "rome", slots: 2, created_by: None }).await.unwrap();
        let never = timeperiods::ActiveModel {
            display_name: ActiveValue::Set("Never".to_owned()),
            object_name: ActiveValue::Set("never".to_owned()),
            ranges: ActiveValue::Set(json!({})),
            hash: ActiveValue::Set(String::new()),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
        .id;
        let schedule = |timeperiod_id| schedules::ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            testcase_id: ActiveValue::Set(testcase_id),
            interval_minutes: ActiveValue::Set(5),
            timeperiod_id: ActiveValue::Set(timeperiod_id),
            parameters: ActiveValue::Set(json!({})),
            ..Default::default()
        };
        let (always, outside) = (schedule(None).insert(db).await.unwrap().id, schedule(Some(never)).insert(db).await.unwrap().id);

        let wanted = |schedule_id: Option<i64>, location: Option<&str>| Wanted {
            tenant_id,
            testcase_id,
            testcase_name: "portal_login".to_owned(),
            revision_id,
            required_capabilities: Vec::new(),
            schedule_id,
            trigger: if schedule_id.is_some() { Trigger::Schedule } else { Trigger::Manual },
            location: location.map(str::to_owned),
            arguments: Map::from_iter([("city".to_owned(), json!("rome"))]),
            secrets: Vec::new(),
            packages: Vec::new(),
            files: Vec::new(),
            queued_at: reported_start,
            request: None,
        };
        let on_runner = || Some(Placed { runner: "rome-1".to_owned(), location: "rome".to_owned() });
        let executed = |run_id: Uuid, error_code: Option<&str>, report: Option<&str>| {
            let report = report.map(|name| {
                let path = spool.join(name);
                std::fs::write(&path, &bytes).unwrap();
                path
            });
            let finished = RunFinished { run_id, exit: RunExit::Failed, state: 3, duration_us: 7, error_code: error_code.map(str::to_owned), error_message: None, report_path: None };
            End::Executed(Executed { finished, report })
        };
        let ended = [
            // It never had a place.
            Ended { run: wanted(None, Some("oslo")), place: None, started_at: Utc::now(), end: End::NoPlace(NoPlace::NoRunnerAvailable { location: Some("oslo".to_owned()) }) },
            Ended { run: wanted(None, None), place: None, started_at: Utc::now(), end: End::Refused(Refused::PackageNotAllowed(vec![Pin { name: "numpy".to_owned(), version: "2.0.0".to_owned() }])) },
            Ended { run: wanted(Some(always), None), place: on_runner(), started_at: Utc::now(), end: End::Failed(Failure::RunnerLost) },
            // Outside the timeperiod of its schedule nothing is stored, a failure too.
            Ended { run: wanted(Some(outside), None), place: on_runner(), started_at: Utc::now(), end: End::Failed(Failure::RunnerLost) },
            Ended { run: wanted(Some(always), None), place: on_runner(), started_at: reported_start, end: executed(manifest.run_id, None, Some("a")) },
            // The report is of another run than the one that the session named.
            Ended { run: wanted(None, None), place: on_runner(), started_at: reported_start, end: executed(Uuid::new_v4(), None, Some("b")) },
            // The start that the report names is before the run got its place.
            Ended { run: wanted(None, None), place: on_runner(), started_at: Utc::now(), end: executed(manifest.run_id, None, Some("c")) },
            Ended { run: wanted(None, None), place: on_runner(), started_at: Utc::now(), end: executed(Uuid::new_v4(), Some("testcase_invalid"), None) },
        ];
        let (sender, receiver) = mpsc::channel(ended.len());
        for ended in ended {
            sender.send(ended).await.unwrap();
        }
        // With no sender left the job ends after the last run.
        drop(sender);
        let (_store, _, _, publisher) = publisher(db);
        run(db.clone(), server(), 0, publisher, receiver, CancellationToken::new()).await;

        let sql = "SELECT string_agg(concat_ws('|', trigger, error_code, runner_id, location, schedule_id, hostname, server_id, duration_us > 0, arguments->>'city'), ';' ORDER BY trigger, error_code, error_message) FROM alpha.runs";
        let rows: String = db.query_one_raw(statement(sql, [])).await.unwrap().unwrap().try_get_by(0_usize).unwrap();
        let (runner, always) = (runner.id, always);
        // The triggers are in the order of their type in the database.
        let expected = [
            format!("schedule|runner_lost|{runner}|rome|{always}|server-host|server-1|t|rome"),
            // What the report says of the run: the machine of the runner and its own arguments.
            format!("schedule|web_timeout|{runner}|rome|{always}|monitor01|server-1|t"),
            "manual|no_runner_available|oslo|server-host|server-1|f|rome".to_owned(),
            "manual|package_not_allowed|server-host|server-1|f|rome".to_owned(),
            format!("manual|report_invalid|{runner}|rome|server-host|server-1|t|rome"),
            format!("manual|report_invalid|{runner}|rome|server-host|server-1|t|rome"),
            format!("manual|testcase_invalid|{runner}|rome|server-host|server-1|t|rome"),
        ];
        assert_eq!(rows.split(';').collect::<Vec<&str>>(), expected);
        let refusals: String = db.query_one_raw(statement("SELECT string_agg(error_message, ';' ORDER BY error_message) FROM alpha.runs WHERE error_code = 'report_invalid'", [])).await.unwrap().unwrap().try_get_by(0_usize).unwrap();
        assert!(refusals.contains("a time that cannot be true") && refusals.contains("another run"), "{refusals}");
        let spans: i64 = db.query_one_raw(statement("SELECT count(*) FROM alpha.run_spans", [])).await.unwrap().unwrap().try_get_by(0_usize).unwrap();
        assert_eq!((spans, std::fs::read_dir(&spool).unwrap().count()), (7, 0));
        std::fs::remove_dir(&spool).unwrap();
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn the_run_of_a_tenant_without_room_is_stored_as_failed_and_its_report_file_is_deleted() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let Fixture { bytes, manifest, reported_start, tenant_id, revision_id } = fixture(db).await;
        // The tenant uses 2 MiB of its 1 MiB.
        let full = "UPDATE tenants SET storage_quota_mb = 1, storage_used_bytes = $1 WHERE id = $2";
        db.execute_raw(statement(full, [(2 * 1024 * 1024_i64).into(), tenant_id.into()])).await.unwrap();
        let report = std::env::temp_dir().join(format!("alyvix-ingest-test-{}.alyvix-report", Uuid::new_v4().simple()));
        std::fs::write(&report, &bytes).unwrap();
        let wanted = Wanted {
            tenant_id,
            testcase_id: manifest.testcase_id,
            testcase_name: "portal_login".to_owned(),
            revision_id,
            required_capabilities: Vec::new(),
            schedule_id: None,
            trigger: Trigger::Manual,
            location: None,
            arguments: Map::new(),
            secrets: Vec::new(),
            packages: Vec::new(),
            files: Vec::new(),
            queued_at: reported_start,
            request: None,
        };
        let finished = RunFinished { run_id: manifest.run_id, exit: RunExit::Failed, state: 3, duration_us: 7, error_code: None, error_message: None, report_path: None };
        let end = End::Executed(Executed { finished, report: Some(report.clone()) });
        let (sender, receiver) = mpsc::channel(1);
        sender.send(Ended { run: wanted, place: None, started_at: reported_start, end }).await.unwrap();
        drop(sender);
        let (_store, _, _, publisher) = publisher(db);
        run(db.clone(), server(), 51_200, publisher, receiver, CancellationToken::new()).await;

        let row: String = db.query_one_raw(statement("SELECT concat_ws('|', error_code, error_message) FROM alpha.runs", [])).await.unwrap().unwrap().try_get_by(0_usize).unwrap();
        assert!(row.starts_with("storage_full|The run ended, but its report was not stored") && row.contains("(2 of 1 MiB)"), "{row}");
        // Nothing of the report is stored, and its file is gone from the spool.
        let used: i64 = db.query_one_raw(statement("SELECT storage_used_bytes FROM tenants WHERE id = $1", [tenant_id.into()])).await.unwrap().unwrap().try_get_by(0_usize).unwrap();
        let spans: i64 = db.query_one_raw(statement("SELECT count(*) FROM alpha.run_spans", [])).await.unwrap().unwrap().try_get_by(0_usize).unwrap();
        assert_eq!((used, spans, report.exists()), (2 * 1024 * 1024, 0, false));
        database.drop().await;
    }

    /// What a collector that answers got: the path and the body of each request.
    type Received = Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>>;

    /// A collector of OTLP over HTTP on a port of the loopback address that answers every request.
    async fn collector() -> (std::net::SocketAddr, Received) {
        let received = Received::default();
        let kept = Arc::clone(&received);
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
            let kept = Arc::clone(&kept);
            async move {
                kept.lock().unwrap().push((uri.path().to_owned(), body.to_vec()));
                axum::http::StatusCode::OK
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, app).into_future());
        (address, received)
    }

    /// A collector that takes the connections and never answers.
    async fn silent_collector() -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        address
    }

    /// An OpenTelemetry channel of the tenant towards `address`, with its credentials.
    async fn otel_channel(db: &DatabaseConnection, secrets: &Secrets, tenant_id: i32, address: std::net::SocketAddr) -> i32 {
        let row = open_telemetry::ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            service_name: ActiveValue::Set("alyvix".to_owned()),
            deployment_environment: ActiveValue::Set("test".to_owned()),
            endpoint: ActiveValue::Set(format!("http://{address}")),
            ..Default::default()
        };
        let id = row.insert(db).await.unwrap().id;
        let ca = InternalCa::for_tests().certificate_pem().to_owned();
        let credentials = [
            (SecretKey::OtelEndpoint(id), format!("http://{address}")),
            (SecretKey::OtelAuthorization(id), "Bearer test".to_owned()),
            (SecretKey::OtelTenantSecret(id), "tenant-of-the-test".to_owned()),
            (SecretKey::OtelCaCertificate(id), ca),
        ];
        for (key, value) in credentials {
            secrets.put(key, SecretString::new(value)).await.unwrap();
        }
        id
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_stored_run_reaches_the_collector_as_a_trace_and_gauges_and_a_silent_collector_delays_no_run() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let Fixture { bytes, manifest, reported_start, tenant_id, revision_id } = fixture(db).await;
        let (_store, secrets, otel, publisher) = publisher(db);
        let (address, received) = collector().await;
        let answering = otel_channel(db, &secrets, tenant_id, address).await;
        otel_channel(db, &secrets, tenant_id, silent_collector().await).await;
        // A channel whose row was pointed to another collector after its credentials were stored,
        // as who is inside the web server could do.
        let (elsewhere, taken) = collector().await;
        let pointed = otel_channel(db, &secrets, tenant_id, address).await;
        db.execute_raw(statement("UPDATE open_telemetry SET endpoint = $1 WHERE id = $2", [format!("http://{elsewhere}").into(), pointed.into()])).await.unwrap();

        let report = std::env::temp_dir().join(format!("alyvix-ingest-test-{}.alyvix-report", Uuid::new_v4().simple()));
        std::fs::write(&report, &bytes).unwrap();
        let wanted = Wanted {
            tenant_id,
            testcase_id: manifest.testcase_id,
            testcase_name: "portal_login".to_owned(),
            revision_id,
            required_capabilities: Vec::new(),
            schedule_id: None,
            trigger: Trigger::Manual,
            location: Some("rome".to_owned()),
            arguments: Map::new(),
            secrets: Vec::new(),
            packages: Vec::new(),
            files: Vec::new(),
            queued_at: reported_start,
            request: None,
        };
        let finished = RunFinished { run_id: manifest.run_id, exit: RunExit::Failed, state: 3, duration_us: 7, error_code: None, error_message: None, report_path: None };
        let executed = End::Executed(Executed { finished, report: Some(report) });
        let no_place = End::NoPlace(NoPlace::NoRunnerAvailable { location: Some("rome".to_owned()) });
        let (sender, receiver) = mpsc::channel(2);
        // Both were asked with "run now".
        let requests = Arc::new(RunRequests::default());
        let (ran, never) = (requests.queued(tenant_id), requests.queued(tenant_id));
        sender.send(Ended { run: Wanted { request: Some(ran.clone()), ..wanted.clone() }, place: None, started_at: reported_start, end: executed }).await.unwrap();
        sender.send(Ended { run: Wanted { request: Some(never.clone()), ..wanted }, place: None, started_at: Utc::now(), end: no_place }).await.unwrap();
        drop(sender);

        // The job does not wait for the collectors: both runs are stored at once.
        let stored = run(db.clone(), server(), 0, publisher.clone(), receiver, CancellationToken::new());
        tokio::time::timeout(std::time::Duration::from_secs(10), stored).await.expect("the runs are stored without waiting for the publication");
        let ids: Vec<String> = db.query_all_raw(statement("SELECT id::text FROM alpha.runs ORDER BY error_code", [])).await.unwrap().iter().map(|row| row.try_get_by(0_usize).unwrap()).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&manifest.run_id.to_string()));
        // The requests say where each run went: the stored run, or why it never started and the
        // failed run that says it.
        assert_eq!(requests.status(ran.id, tenant_id), Some(RequestStatus { state: RequestState::Finished, run_id: Some(manifest.run_id), reason: None }));
        let not_started = requests.status(never.id, tenant_id).unwrap();
        assert_eq!((not_started.state, not_started.reason.as_deref()), (RequestState::NotStarted, Some("No place can run this test case at the location \"rome\".")));
        assert!(not_started.run_id.is_some_and(|run_id| run_id != manifest.run_id && ids.contains(&run_id.to_string())));

        // The publications end within their timeout; the traces of the collector that answers
        // leave when its provider stops.
        publisher.drain().await;
        otel.invalidate(answering).await;
        let received = received.lock().unwrap().clone();
        let has = |path: &str, text: &str| received.iter().any(|(at, body)| at == path && body.windows(text.len()).any(|window| window == text.as_bytes()));
        for id in &ids {
            assert!(has("/v1/traces", id), "no trace of the run {id}");
        }
        assert!(has("/v1/traces", "open_login") && has("/v1/traces", "/alpha/v1/ours/runs/"));
        assert!(has("/v1/metrics", "alyvix.measure.duration") && has("/v1/metrics", "open_login"));
        // The credentials of a channel go only to the endpoint that they were given for.
        assert!(taken.lock().unwrap().is_empty());
        // Neither the arguments nor the text attributes of a span leave.
        assert!(!has("/v1/traces", "https://example.com"));
        database.drop().await;
    }
}
