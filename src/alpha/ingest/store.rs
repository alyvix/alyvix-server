// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Writing a run to the database: every row of it in one transaction, or none.

use std::ops::RangeInclusive;

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{LockType, OnConflict};
use sea_orm::{ActiveEnum, ActiveModelTrait, ActiveValue, ColumnTrait, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait, SqlErr, TransactionTrait};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::report::{Frame, Report, Span};
use crate::alpha::entities::enums::{RevisionOrigin, RunExit, RunTrigger, ScreenshotRole};
use crate::alpha::entities::{blobs, testcase_revisions, testcases};
use crate::alpha::repositories::partitions::{Month, ensure_month};
use crate::alpha::repositories::runs::{self, Table};
use crate::db::statement;
use crate::platform::identity::hex;
use crate::repositories::storage;

/// The largest piece of an artifact, as the table of the pieces allows.
const CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// The Nagios state of a failed run.
const STATE_FAILED: i16 = 3;

/// What the server knows of a run, whatever its report says.
pub struct Origin<'a> {
    pub tenant_id: i32,
    pub trigger: RunTrigger,
    pub schedule_id: Option<i64>,
    pub server_id: &'a str,
    /// `None`: a run on the machine of the server, or an upload.
    pub runner_id: Option<i64>,
    pub location: Option<&'a str>,
}

/// What the report of a run that this server started must agree with.
pub struct Assigned {
    pub testcase_id: Uuid,
    pub revision_id: Uuid,
    /// The run that the session with the runtime named.
    pub run_id: Uuid,
}

/// A run that ended without a report.
pub struct Failed<'a> {
    pub testcase_id: Uuid,
    pub revision_id: Uuid,
    /// The machine that knows of the failure: the one of the server.
    pub hostname: &'a str,
    pub started_at: DateTime<Utc>,
    pub duration_us: i64,
    pub code: &'a str,
    /// A message that a user may read.
    pub message: &'a str,
    pub arguments: &'a Map<String, Value>,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The report is not the one of what was asked, or its time cannot be true. The message
    /// names the report, so a user may read it.
    #[error("{0}")]
    Refused(String),
    #[error("the run is stored already")]
    Duplicate,
    #[error(transparent)]
    Db(#[from] DbErr),
}

fn refused<T>(message: impl Into<String>) -> Result<T, StoreError> {
    Err(StoreError::Refused(message.into()))
}

/// The keys of a JSON object written with `json!`.
fn columns(row: Value) -> Map<String, Value> {
    match row {
        Value::Object(columns) => columns,
        _ => Map::new(),
    }
}

/// A hash as PostgreSQL reads a `bytea` from a text.
fn bytea(hash: &[u8]) -> String {
    format!("\\x{}", hex(hash))
}

/// The revision that the run points to. For a run of this server it is the one that was given,
/// and the report must hold exactly it. For another run it is the newest revision of the test
/// case with the same logic, or the test case of the report stored as a new revision. With the
/// revision, the bytes of its archive when it is new.
async fn revision(db: &impl ConnectionTrait, assigned: Option<&Assigned>, report: &mut Report) -> Result<(Uuid, i64), StoreError> {
    let (testcase_id, content) = (report.manifest.testcase_id, report.manifest.content_sha256.0);
    if let Some(assigned) = assigned {
        let stored: Option<Vec<u8>> = testcase_revisions::Entity::find_by_id(assigned.revision_id)
            .filter(testcase_revisions::Column::TestcaseId.eq(testcase_id))
            .select_only()
            .column(testcase_revisions::Column::ContentSha256)
            .into_tuple()
            .one(db)
            .await?;
        return if stored.as_deref() == Some(content.as_slice()) { Ok((assigned.revision_id, 0)) } else { refused("the report holds another test case than the one that was given to the run") };
    }
    let known: Option<Uuid> = testcase_revisions::Entity::find()
        .filter(testcase_revisions::Column::TestcaseId.eq(testcase_id))
        .filter(testcase_revisions::Column::LogicSha256.eq(report.manifest.logic_sha256.0.to_vec()))
        .order_by_desc(testcase_revisions::Column::CreatedAt)
        .select_only()
        .column(testcase_revisions::Column::Id)
        .into_tuple()
        .one(db)
        .await?;
    if let Some(id) = known {
        return Ok((id, 0));
    }
    let archive = std::mem::take(&mut report.definition.archive);
    let size_bytes = i64::try_from(archive.len()).unwrap_or(i64::MAX);
    let new = testcase_revisions::ActiveModel {
        id: ActiveValue::Set(Uuid::new_v4()),
        testcase_id: ActiveValue::Set(testcase_id),
        logic_sha256: ActiveValue::Set(report.manifest.logic_sha256.0.to_vec()),
        content_sha256: ActiveValue::Set(content.to_vec()),
        size_bytes: ActiveValue::Set(size_bytes),
        archive: ActiveValue::Set(archive),
        graph: ActiveValue::Set(report.definition.graph.take()),
        required_capabilities: ActiveValue::Set(std::mem::take(&mut report.definition.required_capabilities)),
        requirements: ActiveValue::Set(report.definition.requirements.take()),
        origin: ActiveValue::Set(RevisionOrigin::Run),
        ..Default::default()
    };
    Ok((new.insert(db).await?.id, size_bytes))
}

/// Stores the frames that the tenant does not have yet. The answer has the row of each frame of
/// the report, in the order of the report, and the bytes of the frames that were new.
async fn pictures(db: &impl ConnectionTrait, tenant_id: i32, frames: Vec<Frame>) -> Result<(Vec<i64>, i64), DbErr> {
    let mut ids: Vec<i64> = Vec::with_capacity(frames.len());
    let mut stored_bytes = 0_i64;
    for frame in frames {
        let sha256 = frame.sha256.to_vec();
        let size_bytes = i64::try_from(frame.data.len()).unwrap_or(i64::MAX);
        let new = blobs::ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            sha256: ActiveValue::Set(sha256.clone()),
            kind: ActiveValue::Set(frame.kind),
            // The reader checked that the base of a frame comes before it.
            base_blob_id: ActiveValue::Set(frame.base.and_then(|base| ids.get(base).copied())),
            width: ActiveValue::Set(frame.width),
            height: ActiveValue::Set(frame.height),
            codec: ActiveValue::Set(frame.codec),
            pixels_sha256: ActiveValue::Set(frame.pixels_sha256.to_vec()),
            data: ActiveValue::Set(frame.data),
            ..Default::default()
        };
        // Another run of the tenant may store the same picture at the same moment: one of the
        // two rows wins and both runs point to it.
        let same = OnConflict::columns([blobs::Column::TenantId, blobs::Column::Sha256]).do_nothing().to_owned();
        // A picture that the tenant has already may be one that no run shows any more, and the
        // retention may delete it between the two statements: then it is stored again. The shared
        // lock keeps it until the commit, so the retention passes over it (`alpha::retention`).
        let insert = blobs::Entity::insert(new).on_conflict(same).into_query();
        let mut id: Option<i64> = None;
        for _ in 0..2 {
            if db.execute(&insert).await?.rows_affected() > 0 {
                stored_bytes += size_bytes;
            }
            id = blobs::Entity::find()
                .filter(blobs::Column::TenantId.eq(tenant_id))
                .filter(blobs::Column::Sha256.eq(sha256.clone()))
                .select_only()
                .column(blobs::Column::Id)
                .lock(LockType::KeyShare)
                .into_tuple()
                .one(db)
                .await?;
            if id.is_some() {
                break;
            }
        }
        ids.push(id.ok_or_else(|| DbErr::RecordNotFound("a picture that was just stored".to_owned()))?);
    }
    Ok((ids, stored_bytes))
}

fn span_row(run_id: &str, started_at: DateTime<Utc>, span: Span) -> Value {
    // The column keeps texts: remember which keys were texts that read as whole numbers.
    let text_keys: Vec<usize> = span.iteration.iter().enumerate().filter(|(_, key)| key.is_numeric_text()).map(|(place, _)| place).collect();
    json!({
        "text_keys": (!text_keys.is_empty()).then_some(text_keys),
        "run_id": run_id,
        "span_id": span.span_id,
        "parent_span_id": span.parent_span_id,
        "kind": span.kind.to_value(),
        "item_ref": span.reference.item_ref(),
        "graph_ref": span.reference.graph,
        "name": span.name,
        "iteration": span.iteration.into_iter().map(|key| key.into_text()).collect::<Vec<String>>(),
        "start_offset_us": span.start_offset_us,
        "wall_us": span.wall_us,
        "duration_us": span.duration_us,
        "timing_source": span.timing_source.map(|source| source.to_value()),
        "status": span.status.to_value(),
        "warning_ms": span.warning_ms,
        "critical_ms": span.critical_ms,
        "timeout_ms": span.timeout_ms,
        "error_code": span.error_code,
        "error_message": span.error_message,
        "attributes": (!span.attributes.is_empty()).then_some(span.attributes),
        "started_at": started_at,
    })
}

/// The rows of the run row itself that every run has, with or without a report.
fn run_row(origin: &Origin<'_>, run_id: &str, testcase_id: Uuid, revision_id: Uuid) -> Map<String, Value> {
    columns(json!({
        "id": run_id,
        "tenant_id": origin.tenant_id,
        "testcase_id": testcase_id.to_string(),
        "revision_id": revision_id.to_string(),
        "schedule_id": origin.schedule_id,
        "trigger": origin.trigger.to_value(),
        "server_id": origin.server_id,
        "runner_id": origin.runner_id,
        "location": origin.location,
    }))
}

/// Stores a run and everything of its report. `believed` is the oldest and the newest start
/// that can be true: the report says when the run started, and a month of partitions is made for
/// what it says.
pub async fn store(db: &DatabaseConnection, origin: &Origin<'_>, assigned: Option<&Assigned>, mut report: Report, believed: RangeInclusive<DateTime<Utc>>) -> Result<Uuid, StoreError> {
    let started_at = report.run.started_at;
    let month = Month::of(started_at).filter(|_| believed.contains(&started_at));
    let Some(month) = month else {
        return refused("the report says that the run started at a time that cannot be true");
    };
    let (run_id, testcase_id) = (report.manifest.run_id, report.manifest.testcase_id);
    if assigned.is_some_and(|assigned| (assigned.run_id, assigned.testcase_id) != (run_id, testcase_id)) {
        return refused("the report is of another run or of another test case than the one that was started");
    }
    // Making a partition that exists does nothing, so this needs no transaction.
    ensure_month(db, month).await?;

    let transaction = db.begin().await?;
    // The test case must be of the tenant of the run: a report cannot write into another tenant.
    let owned = testcases::Entity::find_by_id(testcase_id).filter(testcases::Column::TenantId.eq(origin.tenant_id)).one(&transaction).await?;
    if owned.is_none() {
        return refused("the tenant has no test case with the identifier of the report");
    }
    let (revision_id, revision_bytes) = revision(&transaction, assigned, &mut report).await?;

    let id = run_id.to_string();
    let run = report.run;
    let mut row = run_row(origin, &id, testcase_id, revision_id);
    let browser = run.browser.as_ref();
    row.extend(columns(json!({
            "hostname": run.hostname,
            "runner_identity": run.user,
            "started_at": started_at,
            "utc_offset_minutes": run.utc_offset_minutes,
            "duration_us": run.duration_us,
            "exit": run.exit.to_value(),
            "state": run.state,
            "error_code": run.error_code,
            "error_message": run.error_message,
            "arguments": run.arguments,
            "runtime_version": run.runtime_version,
            "platform": run.platform.to_value(),
            "browser": browser.map(|browser| browser.engine.to_value()),
            "browser_version": browser.map(|browser| browser.version.as_str()),
            "viewport_width": browser.map(|browser| browser.viewport.width),
            "viewport_height": browser.map(|browser| browser.viewport.height),
            "scale_factor": browser.map(|browser| browser.device_scale_factor),
            "browser_headless": browser.map(|browser| browser.headless),
            "testcase_name": run.testcase_name,
            "report_trigger": run.trigger,
    })));
    // Two reports of one run that arrive at the same moment are stored one after the other, so
    // the second finds the first. The lock ends with the transaction.
    transaction.query_one_raw(statement("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))", [run_id.into()])).await?;
    // The key of the table holds the start too, so the run is looked for by its id alone.
    if transaction.query_one_raw(statement("SELECT 1 FROM alpha.runs WHERE id = $1 LIMIT 1", [run_id.into()])).await?.is_some() {
        return Err(StoreError::Duplicate);
    }
    match runs::insert(&transaction, Table::Runs, &[Value::Object(row)]).await {
        Err(error) if matches!(error.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) => return Err(StoreError::Duplicate),
        other => other?,
    }

    let (frames, picture_bytes) = pictures(&transaction, origin.tenant_id, std::mem::take(&mut report.frames)).await?;
    let mut stored_bytes = revision_bytes + picture_bytes;
    let (mut metrics, mut screenshots) = (Vec::new(), Vec::new());
    for span in &report.spans {
        metrics.extend(span.metrics.iter().map(|(name, value)| json!({"run_id": id, "span_id": span.span_id, "name": name, "value": value, "started_at": started_at})));
        let shots = [(ScreenshotRole::Success, span.screenshots.on_success), (ScreenshotRole::Failure, span.screenshots.on_failure), (ScreenshotRole::Annotation, span.screenshots.annotation)];
        for (role, frame) in shots {
            // The reader checked that the report has the frame.
            if let Some(blob_id) = frame.and_then(|frame| frames.get(frame)) {
                screenshots.push(json!({"run_id": id, "span_id": span.span_id, "role": role.to_value(), "blob_id": blob_id, "started_at": started_at}));
            }
        }
    }
    let spans: Vec<Value> = report.spans.into_iter().map(|span| span_row(&id, started_at, span)).collect();
    let values: Vec<Value> = report
        .values
        .into_iter()
        .zip(1_i32..)
        .map(|(value, seq)| {
            json!({
                "run_id": id, "seq": seq, "span_id": value.span_id, "kind": value.kind.to_value(), "name": value.name, "data_type": value.data_type,
                "value": value.value, "offset_us": value.offset_us, "truncated": value.truncated, "started_at": started_at,
            })
        })
        .collect();
    runs::insert(&transaction, Table::Spans, &spans).await?;
    runs::insert(&transaction, Table::Metrics, &metrics).await?;
    runs::insert(&transaction, Table::Values, &values).await?;
    runs::insert(&transaction, Table::Screenshots, &screenshots).await?;
    for artifact in report.artifacts {
        let artifact_id = Uuid::new_v4();
        let row = json!({
            "id": artifact_id.to_string(), "run_id": id, "kind": artifact.kind.to_value(), "content_type": artifact.content_type,
            "start_offset_us": artifact.start_offset_us, "number": artifact.number, "file_name": artifact.file_name, "size_bytes": artifact.data.len(), "sha256": bytea(&artifact.sha256), "started_at": started_at,
        });
        runs::insert(&transaction, Table::Artifacts, &[row]).await?;
        for (piece, seq) in artifact.data.chunks(CHUNK_BYTES).zip(0_i32..) {
            runs::insert_chunk(&transaction, artifact_id, seq, piece, started_at).await?;
        }
        stored_bytes += i64::try_from(artifact.data.len()).unwrap_or(i64::MAX);
    }
    storage::add(&transaction, origin.tenant_id, stored_bytes).await?;
    transaction.commit().await?;
    Ok(run_id)
}

/// Stores a run that has no report: it could not start, its place was lost, or its report was
/// refused. The row says why with a stable code and a message for the user.
pub async fn store_failed(db: &DatabaseConnection, origin: &Origin<'_>, failed: &Failed<'_>) -> Result<Uuid, DbErr> {
    let month = Month::of(failed.started_at).ok_or_else(|| DbErr::Custom("the start of a failed run is out of the calendar".to_owned()))?;
    ensure_month(db, month).await?;
    let run_id = Uuid::new_v4();
    let mut row = run_row(origin, &run_id.to_string(), failed.testcase_id, failed.revision_id);
    row.extend(columns(json!({
            "hostname": failed.hostname,
            "started_at": failed.started_at,
            "utc_offset_minutes": 0,
            "duration_us": failed.duration_us.max(0),
            "exit": RunExit::Failed.to_value(),
            "state": STATE_FAILED,
            "error_code": failed.code,
            "error_message": failed.message,
            "arguments": failed.arguments,
    })));
    runs::insert(db, Table::Runs, &[Value::Object(row)]).await?;
    Ok(run_id)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use alyvix_format::{Archive, Limits};
    use chrono::{Duration, TimeZone};
    use sea_orm::TryGetable;

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::alpha::ingest::report::read;
    use crate::entities::tenants;

    /// The report of the fixtures of the runtime repository, with another run when one is given.
    fn archive(run_id: Option<Uuid>) -> Archive {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../alyvix-alpha/alyvix/spec/fixtures/archives/portal_login_timeout.report.alyvix");
        let mut archive = Archive::read(&std::fs::read(path).unwrap(), &Limits::default()).unwrap();
        if let Some(run_id) = run_id {
            let mut manifest = archive.report_manifest().unwrap();
            manifest.run_id = run_id;
            archive.set_report_manifest(&manifest).unwrap();
        }
        archive
    }

    fn fixture(run_id: Option<Uuid>) -> Report {
        read(&archive(run_id).to_bytes().unwrap(), &Limits::default()).unwrap()
    }

    fn any_time() -> RangeInclusive<DateTime<Utc>> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()..=Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap()
    }

    fn origin(tenant_id: i32) -> Origin<'static> {
        Origin { tenant_id, trigger: RunTrigger::Schedule, schedule_id: None, server_id: "server-1", runner_id: None, location: Some("rome") }
    }

    async fn one<T: TryGetable>(db: &DatabaseConnection, sql: &str) -> T {
        db.query_one_raw(statement(sql, [])).await.unwrap().unwrap().try_get_by(0_usize).unwrap()
    }

    async fn count(db: &DatabaseConnection, table: &str) -> i64 {
        one(db, &format!("SELECT count(*) FROM alpha.{table}")).await
    }

    /// A tenant with the test case of the fixture, which has no revision yet.
    async fn tenant_with_testcase(db: &DatabaseConnection, name: &str, testcase_id: Uuid) -> i32 {
        let tenant = tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db).await.unwrap().id;
        testcases::ActiveModel { id: ActiveValue::Set(testcase_id), tenant_id: ActiveValue::Set(tenant), name: ActiveValue::Set("portal_login".to_owned()), ..Default::default() }.insert(db).await.unwrap();
        tenant
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_report_is_stored_whole_once_and_its_pictures_and_its_revision_are_shared() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let report = fixture(None);
        let (run_id, testcase_id, frames) = (report.manifest.run_id, report.manifest.testcase_id, i64::try_from(report.frames.len()).unwrap());
        let ours = tenant_with_testcase(db, "ours", testcase_id).await;

        assert_eq!(store(db, &origin(ours), None, report, any_time()).await.unwrap(), run_id);
        async fn counts(db: &DatabaseConnection) -> (i64, i64, i64, i64, i64, i64) {
            (count(db, "runs").await, count(db, "run_spans").await, count(db, "run_values").await, count(db, "run_span_screenshots").await, count(db, "blobs").await, count(db, "testcase_revisions").await)
        }
        assert_eq!(counts(db).await, (1, 7, 1, 1, frames, 1));
        // The whole log of the report is an artifact.
        let log: String = one(db, "SELECT concat_ws('|', kind, content_type) FROM alpha.run_artifacts").await;
        assert_eq!(log, "log|application/x-ndjson");
        let row: String = one(db, "SELECT concat_ws('|', exit, state, error_code, trigger, location, hostname, runner_identity, platform, browser, viewport_width, duration_us, arguments->>'password', testcase_name, report_trigger, browser_headless) FROM alpha.runs").await;
        assert_eq!(row, "failed|3|web_timeout|schedule|rome|monitor01|alyvix|linux|chromium|1280|10412000|***|portal_login|manual|t");
        let span: String = one(db, "SELECT concat_ws('|', kind, item_ref, graph_ref, status, duration_us, timeout_ms, attributes->>'url') FROM alpha.run_spans WHERE span_id = 4").await;
        assert_eq!(span, "node|main/node/n2|main|timed_out|10000000|10000|https://example.com/login");
        let not_executed: bool = one(db, "SELECT duration_us IS NULL AND timing_source IS NULL AND attributes IS NULL FROM alpha.run_spans WHERE span_id = 5").await;
        assert!(not_executed);
        // The test case of the report became a revision, and the picture of the failure is linked.
        let revision: String = one(db, "SELECT concat_ws('|', origin, encode(content_sha256, 'hex'), required_capabilities[1]) FROM alpha.testcase_revisions").await;
        assert_eq!(revision, "run|04e00939299dada3fe4eac57c8515f27e4325d99b7c912fa69e94769675137ec|browser");
        let shot: String = one(db, "SELECT concat_ws('|', s.span_id, s.role, b.kind, b.tenant_id = r.tenant_id) FROM alpha.run_span_screenshots s JOIN alpha.blobs b ON b.id = s.blob_id JOIN alpha.runs r ON r.id = s.run_id").await;
        assert_eq!(shot, "4|failure|key_frame|t");

        // The same report again changes nothing.
        assert!(matches!(store(db, &origin(ours), None, fixture(None), any_time()).await, Err(StoreError::Duplicate)));
        assert_eq!(counts(db).await, (1, 7, 1, 1, frames, 1));

        // Another run of the same test case: its pictures and its revision are the ones stored.
        store(db, &origin(ours), None, fixture(Some(Uuid::new_v4())), any_time()).await.unwrap();
        assert_eq!(counts(db).await, (2, 14, 2, 2, frames, 1));
        let revisions: i64 = one(db, "SELECT count(DISTINCT revision_id) FROM alpha.runs").await;
        assert_eq!(revisions, 1);

        // A run with a number among its attributes and an artifact of two pieces.
        let mut richer = archive(Some(Uuid::new_v4()));
        let spans = String::from_utf8(richer.get("spans.jsonl").unwrap().to_vec()).unwrap().replacen(r#""attributes":{"#, r#""attributes":{"ttfb":12.5,"#, 1);
        richer.insert("spans.jsonl", spans.into_bytes()).unwrap();
        richer.insert("artifacts/network.har", vec![7; CHUNK_BYTES + 10]).unwrap();
        store(db, &origin(ours), None, read(&richer.to_bytes().unwrap(), &Limits::default()).unwrap(), any_time()).await.unwrap();
        let metric: String = one(db, "SELECT concat_ws('|', span_id, name, value) FROM alpha.run_span_metrics").await;
        assert_eq!(metric, "4|ttfb|12.5");
        let pieces = "SELECT concat_ws('|', a.kind, a.content_type, a.size_bytes, count(c.seq), sum(octet_length(c.data)), a.sha256 = sha256(string_agg(c.data, ''::bytea ORDER BY c.seq)))             FROM alpha.run_artifacts a JOIN alpha.run_artifact_chunks c ON c.artifact_id = a.id WHERE a.kind = 'network_log' GROUP BY a.kind, a.content_type, a.size_bytes, a.sha256";
        let artifact: String = one(db, pieces).await;
        assert_eq!(artifact, format!("network_log|application/json|{0}|2|{0}|t", CHUNK_BYTES + 10));

        // A run whose report says when its video began: the start is stored with the video.
        let mut filmed = archive(Some(Uuid::new_v4()));
        let mut run: serde_json::Value = serde_json::from_slice(filmed.get("run.json").unwrap()).unwrap();
        run["videos"] = serde_json::json!([{"file": "video.webm", "start_us": 1_500_000}]);
        filmed.insert("run.json", run.to_string().into_bytes()).unwrap();
        filmed.insert("artifacts/video.webm", vec![1, 2, 3]).unwrap();
        store(db, &origin(ours), None, read(&filmed.to_bytes().unwrap(), &Limits::default()).unwrap(), any_time()).await.unwrap();
        let start: i64 = one(db, "SELECT start_offset_us FROM alpha.run_artifacts WHERE kind = 'video'").await;
        assert_eq!(start, 1_500_000);
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_report_that_does_not_belong_is_refused_whole_and_a_failed_run_has_its_row() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let report = fixture(None);
        let (run_id, testcase_id, started_at) = (report.manifest.run_id, report.manifest.testcase_id, report.run.started_at);
        let ours = tenant_with_testcase(db, "ours", testcase_id).await;
        let others = tenants::ActiveModel { name: ActiveValue::Set("others".to_owned()), ..Default::default() }.insert(db).await.unwrap().id;
        // A revision of the test case that is not the one of the report.
        let other_revision = testcase_revisions::ActiveModel {
            id: ActiveValue::Set(Uuid::new_v4()),
            testcase_id: ActiveValue::Set(testcase_id),
            logic_sha256: ActiveValue::Set(vec![1; 32]),
            content_sha256: ActiveValue::Set(vec![2; 32]),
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

        let refusal = |result: Result<Uuid, StoreError>| match result {
            Err(StoreError::Refused(message)) => message,
            other => panic!("not refused: {other:?}"),
        };
        // The test case is of another tenant.
        assert!(refusal(store(db, &origin(others), None, fixture(None), any_time()).await).contains("the tenant has no test case"));
        // The run or the revision is not the one that was started.
        let given = |run_id, revision_id| Assigned { testcase_id, revision_id, run_id };
        assert!(refusal(store(db, &origin(ours), Some(&given(Uuid::new_v4(), other_revision)), fixture(None), any_time()).await).contains("another run"));
        assert!(refusal(store(db, &origin(ours), Some(&given(run_id, other_revision)), fixture(None), any_time()).await).contains("another test case than the one that was given"));
        // The start is outside what can be true: no partition is made for it.
        let after = started_at + Duration::hours(1)..=started_at + Duration::hours(2);
        assert!(refusal(store(db, &origin(ours), None, fixture(None), after).await).contains("a time that cannot be true"));
        let partitions: i64 = one(db, "SELECT count(*) FROM pg_inherits WHERE inhparent = 'alpha.runs'::regclass").await;
        assert_eq!((count(db, "runs").await, count(db, "run_spans").await, count(db, "blobs").await, count(db, "testcase_revisions").await), (0, 0, 0, 1));
        // Only the month of the refusals that came after the check of the time.
        assert_eq!(partitions, 1);

        let arguments = Map::from_iter([("city".to_owned(), json!("rome"))]);
        let failed = Failed { testcase_id, revision_id: other_revision, hostname: "server-host", started_at, duration_us: 1500, code: "runner_lost", message: "The connection with the runner was lost during the run.", arguments: &arguments };
        store_failed(db, &origin(ours), &failed).await.unwrap();
        let row: String = one(db, "SELECT concat_ws('|', exit, state, error_code, hostname, duration_us, arguments->>'city', platform IS NULL, runtime_version IS NULL) FROM alpha.runs").await;
        assert_eq!(row, "failed|3|runner_lost|server-host|1500|rome|t|t");
        database.drop().await;
    }
}
