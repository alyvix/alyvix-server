// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The rows of a run in the partitioned tables, written and read with plain SQL.
//!
//! A write has one bound parameter: a JSON list that PostgreSQL turns into rows of the table, with
//! the types of its columns. A read takes the tenant and filters on it in every statement, also
//! when it is given the start of a run that was found for the tenant before. An enum column is
//! read as text, which the Rust enum is made from.

use std::ops::Range;

use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult, Statement};
use serde::Serialize;
use serde_json::Value;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::alpha::entities::enums::{ArtifactKind, BlobCodec, BrowserEngine, Platform, RunExit, RunTrigger, ScreenshotRole, SpanKind, SpanStatus, TimingSource, ValueKind};
use crate::db::statement;

/// The rows of one statement, so that a long run is not one huge parameter.
const ROWS_PER_STATEMENT: usize = 2000;

/// A partitioned table whose rows are given as JSON.
#[derive(Debug, Clone, Copy)]
pub enum Table {
    Runs,
    Spans,
    Metrics,
    Values,
    Screenshots,
    Artifacts,
}

impl Table {
    const fn name(self) -> &'static str {
        match self {
            Self::Runs => "runs",
            Self::Spans => "run_spans",
            Self::Metrics => "run_span_metrics",
            Self::Values => "run_values",
            Self::Screenshots => "run_span_screenshots",
            Self::Artifacts => "run_artifacts",
        }
    }
}

/// Inserts rows given as JSON objects whose keys are the columns of the table. A column that an
/// object leaves out is null: the defaults of the table are not used.
pub async fn insert(db: &impl ConnectionTrait, table: Table, rows: &[Value]) -> Result<(), DbErr> {
    // The name is one of the six above, never a text of a caller.
    let name = table.name();
    let sql = format!("INSERT INTO alpha.{name} SELECT * FROM jsonb_populate_recordset(NULL::alpha.{name}, $1::jsonb)");
    for chunk in rows.chunks(ROWS_PER_STATEMENT) {
        db.execute_raw(statement(sql.as_str(), [Value::Array(chunk.to_vec()).into()])).await?;
    }
    Ok(())
}

/// One piece of an artifact. The pieces are bytes, so they do not travel as JSON.
pub async fn insert_chunk(db: &impl ConnectionTrait, artifact_id: Uuid, seq: i32, data: &[u8], started_at: DateTime<Utc>) -> Result<(), DbErr> {
    let sql = "INSERT INTO alpha.run_artifact_chunks (artifact_id, seq, data, started_at) VALUES ($1, $2, $3, $4)";
    db.execute_raw(statement(sql, [artifact_id.into(), seq.into(), data.to_vec().into(), started_at.into()])).await?;
    Ok(())
}

/// The columns of [`Run`].
const RUN_COLUMNS: &str = "id, testcase_id, revision_id, schedule_id, trigger::text AS trigger, server_id, hostname, runner_id, location, runner_identity, started_at, utc_offset_minutes, duration_us, \
     exit::text AS exit, state, error_code, error_message, arguments, runtime_version, platform::text AS platform, browser::text AS browser, browser_version, viewport_width, viewport_height, scale_factor";
/// The run `$1` that started at `$2` is of the tenant `$3`: the filter of the tables that have no
/// tenant of their own. With the start, PostgreSQL reads one partition of each table.
const OF_TENANT: &str = "EXISTS (SELECT 1 FROM alpha.runs r WHERE r.id = $1 AND r.started_at = $2 AND r.tenant_id = $3)";
/// The delta frames that a picture may have on top of its key frame, as a screenshot store allows.
pub const DELTAS_MAX: i32 = 16;

/// A run as the API shows it.
#[derive(Debug, Clone, PartialEq, FromQueryResult, Serialize, ToSchema)]
pub struct Run {
    pub id: Uuid,
    pub testcase_id: Uuid,
    pub revision_id: Uuid,
    /// The schedule that started it; `null` for "run now", an upload or a deleted schedule.
    pub schedule_id: Option<i64>,
    pub trigger: RunTrigger,
    pub server_id: String,
    pub hostname: String,
    /// `null`: a run on the machine of the server, or an upload.
    pub runner_id: Option<i64>,
    pub location: Option<String>,
    /// The account of the operating system that ran it.
    pub runner_identity: Option<String>,
    pub started_at: DateTime<Utc>,
    /// The offset of the clock of the machine that ran it.
    pub utc_offset_minutes: i16,
    pub duration_us: i64,
    pub exit: RunExit,
    /// The Nagios state: 0 to 3.
    pub state: i16,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    /// The parameters by name; the value of a secret is `***`.
    #[schema(value_type = Object)]
    pub arguments: Value,
    /// This and the next columns are `null` for a run that could not start.
    pub runtime_version: Option<String>,
    pub platform: Option<Platform>,
    pub browser: Option<BrowserEngine>,
    pub browser_version: Option<String>,
    pub viewport_width: Option<i32>,
    pub viewport_height: Option<i32>,
    pub scale_factor: Option<f32>,
}

/// A span of a run, with its metrics and the roles of its screenshots.
#[derive(Debug, Clone, PartialEq, FromQueryResult, Serialize, ToSchema)]
pub struct RunSpan {
    /// The number of the span in the run, from 1. A parent comes before its children.
    pub span_id: i32,
    /// `null` only for the span of the run.
    pub parent_span_id: Option<i32>,
    pub kind: SpanKind,
    pub graph_ref: Option<String>,
    /// The item of the definition, the same in every run: the graph, then `node/<id>` or
    /// `group/<id>`, then `detail/<name>`. Empty for the span of the run.
    #[schema(example = "main/node/n2")]
    pub item_ref: String,
    pub name: String,
    /// The keys of the loops around the span, the outermost first.
    pub iteration: Vec<String>,
    /// The four times are `null` for a span that was not executed.
    pub start_offset_us: Option<i64>,
    pub wall_us: Option<i64>,
    pub duration_us: Option<i64>,
    pub timing_source: Option<TimingSource>,
    pub status: SpanStatus,
    pub warning_ms: Option<f64>,
    pub critical_ms: Option<f64>,
    pub timeout_ms: Option<f64>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    /// The attributes that are not numbers.
    #[schema(value_type = Option<Object>)]
    pub attributes: Option<Value>,
    /// The numbers of the span by name, for example `{"ttfb": 12.5}`.
    #[schema(value_type = Object)]
    pub metrics: Value,
    /// The roles of its screenshots (`success`, `failure`, `annotation`), each one an address of
    /// `.../screenshots/{span_id}/{role}`.
    pub screenshots: Vec<String>,
}

/// A value of a run: a variable, an output, a text that was read or a line of the console.
#[derive(Debug, Clone, PartialEq, FromQueryResult, Serialize, ToSchema)]
pub struct RunValue {
    /// The order in the run, from 1.
    pub seq: i32,
    pub span_id: Option<i32>,
    pub kind: ValueKind,
    pub name: String,
    #[schema(example = "string")]
    pub data_type: String,
    #[schema(value_type = Object)]
    pub value: Value,
    pub offset_us: i64,
    /// The runtime cut the value because it was too long.
    pub truncated: bool,
}

/// An artifact of a run, without its bytes.
#[derive(Debug, Clone, PartialEq, FromQueryResult, Serialize, ToSchema)]
pub struct RunArtifact {
    pub kind: ArtifactKind,
    #[schema(example = "video/webm")]
    pub content_type: String,
    pub size_bytes: i64,
    /// SHA-256 of the bytes, 64 hexadecimal digits.
    pub sha256: String,
    /// When a video began, in microseconds from the start of the run on the clock of the
    /// machine. `null` for the other artifacts, and for a video whose report did not say it.
    pub start_offset_us: Option<i64>,
    /// The place of a video among the videos of the run, in the order their pages opened: 0 for
    /// the first one and for the other artifacts. `GET .../artifacts/video?number=<number>`.
    pub number: i16,
    /// The name of a video in the report, for example `video-2.webm`; `null` for the other
    /// artifacts.
    #[schema(example = "video.webm")]
    pub file_name: Option<String>,
}

/// An artifact whose bytes are about to be read, and its pieces in order.
#[derive(Debug, Clone, FromQueryResult)]
pub struct StoredArtifact {
    pub id: Uuid,
    pub started_at: DateTime<Utc>,
    pub content_type: String,
    pub size_bytes: i64,
    pub seqs: Vec<i32>,
    pub sizes: Vec<i32>,
}

/// One frame of the chain of a picture.
#[derive(Debug, Clone, FromQueryResult)]
pub struct FrameRow {
    pub id: i64,
    pub base_blob_id: Option<i64>,
    pub codec: BlobCodec,
    pub width: i32,
    pub height: i32,
    pub pixels_sha256: Vec<u8>,
    pub data: Vec<u8>,
}

/// The picture of a screenshot of a span.
#[derive(Debug, Clone, FromQueryResult)]
pub struct ScreenshotRow {
    pub span_id: i32,
    pub role: ScreenshotRole,
    pub blob_id: i64,
}

/// The loop keys of a span that its report wrote as texts although they read as whole numbers.
#[derive(Debug, Clone, FromQueryResult)]
pub struct TextKeys {
    pub span_id: i32,
    /// Places in `iteration`, from 0.
    pub text_keys: Vec<i16>,
}

/// What a report file of a run needs besides the rows that the API shows.
#[derive(Debug, Clone, FromQueryResult)]
pub struct ReportParts {
    /// The name that the report wrote; for a run stored before it was kept, the name of the test
    /// case now.
    pub testcase_name: String,
    /// `true`: the run was stored before the name, the trigger of the report, the headless flag
    /// and the whole log were kept.
    pub stored_before: bool,
    /// `manual`, `schedule` or `editor`, as the report said it.
    pub report_trigger: Option<String>,
    pub browser_headless: Option<bool>,
    /// The test case file of the revision of the run.
    pub archive: Vec<u8>,
}

/// The filters of a list of runs. `from` is included, `to` is not.
#[derive(Debug, Clone, Default)]
pub struct RunFilter {
    pub testcase_id: Option<Uuid>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub exit: Option<RunExit>,
}

/// An offset or a limit as PostgreSQL takes it.
fn number(value: u64) -> sea_orm::Value {
    i64::try_from(value).unwrap_or(i64::MAX).into()
}

/// The statement of [`list`]. The text holds a placeholder for each filter that is given, never a
/// value, so PostgreSQL reads only the partitions of the months between `from` and `to`.
fn list_statement(tenant_id: i32, filter: &RunFilter, offset: u64, limit: u64) -> Statement {
    let mut sql = format!("SELECT {RUN_COLUMNS} FROM alpha.runs WHERE tenant_id = $1");
    let mut values: Vec<sea_orm::Value> = vec![tenant_id.into()];
    // The `$` of a condition becomes the placeholder of its value.
    let mut add = |condition: &str, value: sea_orm::Value| {
        values.push(value);
        sql.push_str(&format!(" AND {}", condition.replace('$', &format!("${}", values.len()))));
    };
    if let Some(testcase_id) = filter.testcase_id {
        add("testcase_id = $", testcase_id.into());
    }
    if let Some(from) = filter.from {
        add("started_at >= $", from.into());
    }
    if let Some(to) = filter.to {
        add("started_at < $", to.into());
    }
    if let Some(exit) = filter.exit {
        // The enum type, not text, so the index of the runs that are not ok can be used.
        add("exit = CAST($ AS alpha.run_exit)", sea_orm::ActiveEnum::to_value(&exit).into());
    }
    let count = values.len();
    sql.push_str(&format!(" ORDER BY started_at DESC, id DESC OFFSET ${} LIMIT ${}", count + 1, count + 2));
    values.extend([number(offset), number(limit)]);
    statement(sql, values)
}

/// The runs of the tenant, the newest first.
pub async fn list(db: &impl ConnectionTrait, tenant_id: i32, filter: &RunFilter, offset: u64, limit: u64) -> Result<Vec<Run>, DbErr> {
    Run::find_by_statement(list_statement(tenant_id, filter, offset, limit)).all(db).await
}

/// A run of the tenant. The key of the table holds the start, so every partition is looked at.
pub async fn find(db: &impl ConnectionTrait, tenant_id: i32, run_id: Uuid) -> Result<Option<Run>, DbErr> {
    let sql = format!("SELECT {RUN_COLUMNS} FROM alpha.runs WHERE id = $1 AND tenant_id = $2");
    Run::find_by_statement(statement(sql, [run_id.into(), tenant_id.into()])).one(db).await
}

/// The spans of a run of the tenant, by number.
pub async fn spans(db: &impl ConnectionTrait, tenant_id: i32, run: &Run, offset: u64, limit: u64) -> Result<Vec<RunSpan>, DbErr> {
    let sql = format!(
        "SELECT s.span_id, s.parent_span_id, s.kind::text AS kind, s.graph_ref, s.item_ref, s.name, s.iteration, s.start_offset_us, s.wall_us, s.duration_us, \
         s.timing_source::text AS timing_source, s.status::text AS status, s.warning_ms, s.critical_ms, s.timeout_ms, s.error_code, s.error_message, s.attributes, \
         coalesce((SELECT jsonb_object_agg(m.name, m.value) FROM alpha.run_span_metrics m WHERE m.run_id = $1 AND m.started_at = $2 AND m.span_id = s.span_id), '{{}}') AS metrics, \
         ARRAY(SELECT c.role::text FROM alpha.run_span_screenshots c WHERE c.run_id = $1 AND c.started_at = $2 AND c.span_id = s.span_id ORDER BY c.role) AS screenshots \
         FROM alpha.run_spans s WHERE s.run_id = $1 AND s.started_at = $2 AND {OF_TENANT} ORDER BY s.span_id OFFSET $4 LIMIT $5"
    );
    let values = [run.id.into(), run.started_at.into(), tenant_id.into(), number(offset), number(limit)];
    RunSpan::find_by_statement(statement(sql, values)).all(db).await
}

/// The values of a run of the tenant, in order.
pub async fn values(db: &impl ConnectionTrait, tenant_id: i32, run: &Run, offset: u64, limit: u64) -> Result<Vec<RunValue>, DbErr> {
    let sql = format!(
        "SELECT seq, span_id, kind::text AS kind, name, data_type, value, offset_us, truncated FROM alpha.run_values \
         WHERE run_id = $1 AND started_at = $2 AND {OF_TENANT} ORDER BY seq OFFSET $4 LIMIT $5"
    );
    let values = [run.id.into(), run.started_at.into(), tenant_id.into(), number(offset), number(limit)];
    RunValue::find_by_statement(statement(sql, values)).all(db).await
}

/// The artifacts of a run of the tenant, without their bytes.
pub async fn artifacts(db: &impl ConnectionTrait, tenant_id: i32, run: &Run) -> Result<Vec<RunArtifact>, DbErr> {
    let sql = format!(
        "SELECT kind::text AS kind, content_type, size_bytes, encode(sha256, 'hex') AS sha256, start_offset_us, number, file_name FROM alpha.run_artifacts WHERE run_id = $1 AND started_at = $2 AND {OF_TENANT} ORDER BY kind, number"
    );
    RunArtifact::find_by_statement(statement(sql, [run.id.into(), run.started_at.into(), tenant_id.into()])).all(db).await
}

/// The pictures of the screenshots of a run of the tenant, by span and role.
pub async fn screenshots(db: &impl ConnectionTrait, tenant_id: i32, run: &Run) -> Result<Vec<ScreenshotRow>, DbErr> {
    let sql = format!("SELECT span_id, role::text AS role, blob_id FROM alpha.run_span_screenshots WHERE run_id = $1 AND started_at = $2 AND {OF_TENANT} ORDER BY span_id, role");
    ScreenshotRow::find_by_statement(statement(sql, [run.id.into(), run.started_at.into(), tenant_id.into()])).all(db).await
}

/// The spans of a run of the tenant that have loop keys that are texts of digits.
pub async fn text_keys(db: &impl ConnectionTrait, tenant_id: i32, run: &Run) -> Result<Vec<TextKeys>, DbErr> {
    let sql = format!("SELECT span_id, text_keys FROM alpha.run_spans WHERE run_id = $1 AND started_at = $2 AND text_keys IS NOT NULL AND {OF_TENANT}");
    TextKeys::find_by_statement(statement(sql, [run.id.into(), run.started_at.into(), tenant_id.into()])).all(db).await
}

/// The parts of the report file of a run of the tenant that the API does not show. The test case
/// may be deleted: its runs stay, and so does the revision of each.
pub async fn report_parts(db: &impl ConnectionTrait, tenant_id: i32, run: &Run) -> Result<Option<ReportParts>, DbErr> {
    let sql = "SELECT coalesce(r.testcase_name, t.name) AS testcase_name, r.testcase_name IS NULL AS stored_before, r.report_trigger, r.browser_headless, v.archive \
               FROM alpha.runs r JOIN alpha.testcases t ON t.id = r.testcase_id AND t.tenant_id = r.tenant_id \
               JOIN alpha.testcase_revisions v ON v.id = r.revision_id AND v.testcase_id = r.testcase_id \
               WHERE r.id = $1 AND r.started_at = $2 AND r.tenant_id = $3";
    ReportParts::find_by_statement(statement(sql, [run.id.into(), run.started_at.into(), tenant_id.into()])).one(db).await
}

/// The picture of a screenshot of a run of the tenant: its row in `blobs` and its identity
/// (`sha256`). The picture must be of the tenant too.
pub async fn screenshot(db: &impl ConnectionTrait, tenant_id: i32, run_id: Uuid, span_id: i32, role: ScreenshotRole) -> Result<Option<(i64, Vec<u8>)>, DbErr> {
    let sql = "SELECT b.id, b.sha256 FROM alpha.runs r \
               JOIN alpha.run_span_screenshots c ON c.run_id = r.id AND c.started_at = r.started_at \
               JOIN alpha.blobs b ON b.id = c.blob_id \
               WHERE r.id = $1 AND r.tenant_id = $2 AND b.tenant_id = $2 AND c.span_id = $3 AND c.role::text = $4";
    let role = sea_orm::ActiveEnum::to_value(&role);
    let row = db.query_one_raw(statement(sql, [run_id.into(), tenant_id.into(), span_id.into(), role.into()])).await?;
    row.map(|row| Ok((row.try_get_by_index(0)?, row.try_get_by_index(1)?))).transpose()
}

/// The frames that rebuild a picture of the tenant: its key frame first, then each delta frame up
/// to the picture. A chain that reaches no key frame among the pictures of the tenant within
/// [`DELTAS_MAX`] delta frames comes back without one, for the caller to refuse.
pub async fn chain(db: &impl ConnectionTrait, tenant_id: i32, blob_id: i64) -> Result<Vec<FrameRow>, DbErr> {
    let sql = "WITH RECURSIVE chain AS ( \
                   SELECT id, base_blob_id, 0 AS depth FROM alpha.blobs WHERE id = $1 AND tenant_id = $2 \
                   UNION ALL \
                   SELECT b.id, b.base_blob_id, chain.depth + 1 FROM alpha.blobs b JOIN chain ON b.id = chain.base_blob_id WHERE b.tenant_id = $2 AND chain.depth < $3) \
               SELECT b.id, b.base_blob_id, b.codec::text AS codec, b.width, b.height, b.pixels_sha256, b.data FROM chain JOIN alpha.blobs b ON b.id = chain.id ORDER BY chain.depth DESC";
    FrameRow::find_by_statement(statement(sql, [blob_id.into(), tenant_id.into(), DELTAS_MAX.into()])).all(db).await
}

/// Every frame that the pictures of a run of the tenant are made of, each once: the frames that
/// its spans name, and the frames that lead to them from their key frames within [`DELTAS_MAX`]
/// delta frames.
pub async fn frames(db: &impl ConnectionTrait, tenant_id: i32, run: &Run) -> Result<Vec<FrameRow>, DbErr> {
    let sql = format!(
        "WITH RECURSIVE chain AS ( \
             SELECT b.id, b.base_blob_id, 0 AS depth FROM alpha.blobs b \
             WHERE b.tenant_id = $3 AND b.id IN (SELECT s.blob_id FROM alpha.run_span_screenshots s WHERE s.run_id = $1 AND s.started_at = $2 AND {OF_TENANT}) \
             UNION ALL \
             SELECT b.id, b.base_blob_id, chain.depth + 1 FROM alpha.blobs b JOIN chain ON b.id = chain.base_blob_id WHERE b.tenant_id = $3 AND chain.depth < $4) \
         SELECT b.id, b.base_blob_id, b.codec::text AS codec, b.width, b.height, b.pixels_sha256, b.data FROM alpha.blobs b WHERE b.id IN (SELECT id FROM chain)"
    );
    FrameRow::find_by_statement(statement(sql, [run.id.into(), run.started_at.into(), tenant_id.into(), DELTAS_MAX.into()])).all(db).await
}

/// An artifact of a run of the tenant, with the number and the size of each of its pieces.
pub async fn artifact(db: &impl ConnectionTrait, tenant_id: i32, run_id: Uuid, kind: ArtifactKind, number: i16) -> Result<Option<StoredArtifact>, DbErr> {
    let sql = "SELECT a.id, a.started_at, a.content_type, a.size_bytes, \
               ARRAY(SELECT c.seq FROM alpha.run_artifact_chunks c WHERE c.artifact_id = a.id AND c.started_at = a.started_at ORDER BY c.seq) AS seqs, \
               ARRAY(SELECT octet_length(c.data) FROM alpha.run_artifact_chunks c WHERE c.artifact_id = a.id AND c.started_at = a.started_at ORDER BY c.seq) AS sizes \
               FROM alpha.runs r JOIN alpha.run_artifacts a ON a.run_id = r.id AND a.started_at = r.started_at \
               WHERE r.id = $1 AND r.tenant_id = $2 AND a.kind::text = $3 AND a.number = $4";
    let kind = sea_orm::ActiveEnum::to_value(&kind);
    StoredArtifact::find_by_statement(statement(sql, [run_id.into(), tenant_id.into(), kind.into(), number.into()])).one(db).await
}

/// One point of the trend of a measure: one span of one run. A span inside a loop has a point for
/// each time it ran.
#[derive(Debug, Clone, PartialEq, FromQueryResult, Serialize, ToSchema)]
pub struct MeasurePoint {
    pub run_id: Uuid,
    /// The start of the run.
    pub started_at: DateTime<Utc>,
    /// The number of the span in the run.
    pub span_id: i32,
    /// The keys of the loops around the span, the outermost first.
    pub iteration: Vec<String>,
    /// The name of the measure in this run.
    pub name: String,
    pub status: SpanStatus,
    /// `null` for a span that was not executed.
    pub duration_us: Option<i64>,
    pub warning_ms: Option<f64>,
    pub critical_ms: Option<f64>,
    pub timeout_ms: Option<f64>,
}

/// The numbers of one measure over a time range.
#[derive(Debug, Clone, PartialEq, FromQueryResult, Serialize, ToSchema)]
pub struct MeasureSummary {
    #[schema(example = "main/node/n2")]
    pub item_ref: String,
    /// The name of the measure in the newest run of the range.
    pub name: String,
    /// The spans of the item in the range; a span inside a loop counts once for each time it ran.
    pub points: i64,
    /// The points of each status.
    pub ok: i64,
    pub warning: i64,
    pub critical: i64,
    pub failed: i64,
    pub timed_out: i64,
    pub not_executed: i64,
    /// The durations of the points that were executed; all `null` when none was.
    pub min_us: Option<i64>,
    pub max_us: Option<i64>,
    pub avg_us: Option<f64>,
    /// Percentiles with linear interpolation between two durations (`percentile_cont`).
    pub p50_us: Option<f64>,
    pub p90_us: Option<f64>,
    pub p95_us: Option<f64>,
    pub p99_us: Option<f64>,
}

/// The spans of the runs of the test case `$2` of the tenant `$1` that started from `$3` to before
/// `$4`. The range is given for both tables, so PostgreSQL reads only the partitions of its months,
/// and the spans of one item through the index on (`item_ref`, `started_at`).
const SPANS_OF_TESTCASE: &str = "alpha.runs r JOIN alpha.run_spans s ON s.run_id = r.id AND s.started_at = r.started_at \
     WHERE r.tenant_id = $1 AND r.testcase_id = $2 AND r.started_at >= $3 AND r.started_at < $4 AND s.started_at >= $3 AND s.started_at < $4";
/// The spans that were executed: the others have no duration.
const EXECUTED: &str = "FILTER (WHERE s.status <> 'not_executed')";

/// The points of the item of a test case of the tenant in a range of starts, the oldest run first.
pub async fn trend(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid, item_ref: &str, range: &Range<DateTime<Utc>>, offset: u64, limit: u64) -> Result<Vec<MeasurePoint>, DbErr> {
    let sql = format!(
        "SELECT r.id AS run_id, r.started_at, s.span_id, s.iteration, s.name, s.status::text AS status, s.duration_us, s.warning_ms, s.critical_ms, s.timeout_ms \
         FROM {SPANS_OF_TESTCASE} AND s.item_ref = $5 ORDER BY r.started_at, r.id, s.span_id OFFSET $6 LIMIT $7"
    );
    let values = [tenant_id.into(), testcase_id.into(), range.start.into(), range.end.into(), item_ref.into(), number(offset), number(limit)];
    MeasurePoint::find_by_statement(statement(sql, values)).all(db).await
}

/// The numbers of every item of a test case of the tenant in a range of starts, by item. The span
/// of the run itself, whose item is empty, is not a measure: its numbers are the ones of the runs.
pub async fn summary(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid, range: &Range<DateTime<Utc>>, offset: u64, limit: u64) -> Result<Vec<MeasureSummary>, DbErr> {
    let percentile = |fraction: &str, name: &str| format!("percentile_cont({fraction}) WITHIN GROUP (ORDER BY s.duration_us::double precision) {EXECUTED} AS {name}");
    let sql = format!(
        "SELECT s.item_ref, (array_agg(s.name ORDER BY r.started_at DESC, r.id DESC, s.span_id DESC))[1] AS name, count(*) AS points, \
         count(*) FILTER (WHERE s.status = 'ok') AS ok, count(*) FILTER (WHERE s.status = 'warning') AS warning, \
         count(*) FILTER (WHERE s.status = 'critical') AS critical, count(*) FILTER (WHERE s.status = 'failed') AS failed, \
         count(*) FILTER (WHERE s.status = 'timed_out') AS timed_out, count(*) FILTER (WHERE s.status = 'not_executed') AS not_executed, \
         min(s.duration_us) {EXECUTED} AS min_us, max(s.duration_us) {EXECUTED} AS max_us, CAST(avg(s.duration_us) {EXECUTED} AS double precision) AS avg_us, {}, {}, {}, {} \
         FROM {SPANS_OF_TESTCASE} AND s.item_ref <> '' GROUP BY s.item_ref ORDER BY s.item_ref OFFSET $5 LIMIT $6",
        percentile("0.5", "p50_us"),
        percentile("0.9", "p90_us"),
        percentile("0.95", "p95_us"),
        percentile("0.99", "p99_us"),
    );
    let values = [tenant_id.into(), testcase_id.into(), range.start.into(), range.end.into(), number(offset), number(limit)];
    MeasureSummary::find_by_statement(statement(sql, values)).all(db).await
}

/// `length` bytes of the piece `seq` of an artifact of the tenant, from `offset`. `None`: the
/// piece is not there, or the artifact is not of the tenant.
pub async fn artifact_bytes(db: &impl ConnectionTrait, tenant_id: i32, artifact: (Uuid, DateTime<Utc>), seq: i32, offset: i32, length: i32) -> Result<Option<Vec<u8>>, DbErr> {
    let sql = "SELECT substring(c.data FROM $4 FOR $5) FROM alpha.run_artifact_chunks c \
               WHERE c.artifact_id = $1 AND c.started_at = $2 AND c.seq = $3 AND EXISTS ( \
                   SELECT 1 FROM alpha.run_artifacts a JOIN alpha.runs r ON r.id = a.run_id AND r.started_at = a.started_at \
                   WHERE a.id = $1 AND a.started_at = $2 AND r.tenant_id = $6)";
    let (id, started_at) = artifact;
    // `substring` counts from 1.
    let values = [id.into(), started_at.into(), seq.into(), offset.saturating_add(1).into(), length.into(), tenant_id.into()];
    let row = db.query_one_raw(statement(sql, values)).await?;
    row.map(|row| row.try_get_by_index(0)).transpose()
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::alpha::repositories::partitions::{Month, ensure_month};

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_list_with_a_time_range_reads_only_the_partitions_of_its_months() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (october, december) = (Utc.with_ymd_and_hms(2026, 10, 15, 0, 0, 0).unwrap(), Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap());
        for month in [october, december] {
            ensure_month(db, Month::of(month).unwrap()).await.unwrap();
        }
        let plan = |filter: RunFilter| async move {
            let mut explain = list_statement(1, &filter, 0, 10);
            explain.sql = format!("EXPLAIN {}", explain.sql);
            let lines: Vec<String> = db.query_all_raw(explain).await.unwrap().into_iter().map(|row| row.try_get_by_index::<String>(0).unwrap()).collect();
            lines.join("\n")
        };
        let range = plan(RunFilter { from: Some(december), to: Some(Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap()), exit: Some(RunExit::Failed), ..Default::default() }).await;
        assert!(range.contains("runs_y2026m12") && !range.contains("runs_y2026m10"), "{range}");
        let open = plan(RunFilter::default()).await;
        assert!(open.contains("runs_y2026m12") && open.contains("runs_y2026m10"), "{open}");
        database.drop().await;
    }
}
