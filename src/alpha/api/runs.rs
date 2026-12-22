// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/{tenant_name}/runs`: the runs of a tenant, their spans, values, screenshots and artifacts.
//! Viewers read; editors and uploaders send the report file of a run made outside the server.
//!
//! A run is found by its id among the runs of the tenant; everything of it is read with its start,
//! so PostgreSQL reads one partition of each table. A screenshot is rebuilt from its frames on the
//! blocking pool and sent as one image file, with an entity tag. An artifact is sent piece by piece,
//! and a part of it when the request asks for a range.
//!
//! An uploaded report file is untrusted: it is read on the blocking pool within the limit of a
//! report, and stored as a run of the test case of the tenant that it names, with the trigger
//! `upload`. Its start is believed only within the retention of the runs.

use alyvix_format::Limits;
use alyvix_imgstore::Codec;
use anyhow::Context;
use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use futures_util::{StreamExt, TryStreamExt};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr};
use serde::Deserialize;
use uuid::Uuid;

use super::error::{ApiError, ApiResult};
use crate::alpha::entities::enums::{ArtifactKind, RunTrigger, ScreenshotRole};
use crate::alpha::ingest::store::{Origin, StoreError, store};
use crate::alpha::ingest::{REPORT_INVALID, report, upload_believed};
use crate::alpha::report_file::{self, Unavailable};
use crate::alpha::repositories::runs::{self, FrameRow};
use crate::alpha::repositories::testcases;
use crate::alpha::runs::run::REPORT_MAX_BYTES;
use crate::alpha::schemas::{ArtifactQuery, ErrorBody, ImageFormat, Paging, RunInfo, RunPage, RunQuery, RunUploaded, ScreenshotQuery, ValuePage};
use crate::api::extract::{Read, Tenant, Upload, ValidPath, ValidQuery};
use crate::platform::identity::hex;
use crate::state::AppState;

/// The longest side of a WebP file.
const WEBP_MAX_SIDE: u32 = 16_383;
/// A browser keeps a picture and asks with its tag whether it changed.
const REVALIDATE: HeaderValue = HeaderValue::from_static("private, no-cache");
const NOSNIFF: HeaderValue = HeaderValue::from_static("nosniff");
const RANGE_REFUSED: &str = "The range of the request is outside the artifact.";
const TESTCASE_UNKNOWN: &str = "The tenant has no test case with the identifier of the report. Create the test case from its file first, then upload its runs.";
const RUN_EXISTS: &str = "A run with the identifier of the report is stored already. Each run must have its own identifier.";
const REPORT_MISSING: &str = "This run ended before the runtime wrote a report, so there is no report file to open. The error of the run says why it ended.";
const REPORT_TOO_LARGE: &str = "This run holds more than a report file may hold (64 MiB). Its steps, screenshots and artifacts can still be read one by one.";
const REPORT_TIMEOUT: &str = "The server could not write the report file in time. Try again in a few minutes.";
/// The longest time to read a run and write its report file.
const REPORT_TIME_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);

#[derive(Deserialize)]
pub struct RunPath {
    run_id: Uuid,
}

#[derive(Deserialize)]
pub struct ScreenshotPath {
    run_id: Uuid,
    span_id: i32,
    role: ScreenshotRole,
}

#[derive(Deserialize)]
pub struct ArtifactPath {
    run_id: Uuid,
    kind: ArtifactKind,
}

async fn read(db: &impl ConnectionTrait, tenant_id: i32, run_id: Uuid, paging: &Paging) -> ApiResult<RunInfo> {
    let run = runs::find(db, tenant_id, run_id).await?.ok_or_else(ApiError::not_found)?;
    let artifacts = runs::artifacts(db, tenant_id, &run).await?;
    let (spans, next_offset) = paging.cut(runs::spans(db, tenant_id, &run, paging.offset(), paging.rows()).await?);
    Ok(RunInfo { run, artifacts, spans, next_offset })
}

async fn read_values(db: &impl ConnectionTrait, tenant_id: i32, run_id: Uuid, paging: &Paging) -> ApiResult<ValuePage> {
    let run = runs::find(db, tenant_id, run_id).await?.ok_or_else(ApiError::not_found)?;
    let (values, next_offset) = paging.cut(runs::values(db, tenant_id, &run, paging.offset(), paging.rows()).await?);
    Ok(ValuePage { values, next_offset })
}

/// The tag of a picture: its identity in the tenant. Weak, because another version of the
/// encoder may write the same pixels as other bytes.
fn entity_tag(sha256: &[u8]) -> String {
    format!("W/\"{}\"", hex(sha256))
}

/// `If-None-Match` holds the tag, or `*`.
fn holds_tag(headers: &HeaderMap, tag: &str) -> bool {
    let opaque = tag.trim_start_matches("W/");
    let candidates = headers.get_all(header::IF_NONE_MATCH).iter().filter_map(|value| value.to_str().ok()).flat_map(|value| value.split(','));
    candidates.map(str::trim).any(|candidate| candidate == "*" || candidate.trim_start_matches("W/") == opaque)
}

/// The image file of the picture that `chain` ends with, and its media type.
fn rebuild(chain: &[FrameRow], format: ImageFormat) -> anyhow::Result<(Vec<u8>, &'static str)> {
    let picture = report_file::picture(chain)?;
    if format == ImageFormat::Png || picture.width().max(picture.height()) > WEBP_MAX_SIDE {
        Ok((picture.to_file(Codec::Png)?, "image/png"))
    } else {
        Ok((picture.to_file(Codec::WebpLossless)?, "image/webp"))
    }
}

async fn screenshot(db: &impl ConnectionTrait, tenant_id: i32, path: &ScreenshotPath, format: ImageFormat, headers: &HeaderMap) -> ApiResult<Response> {
    let (blob_id, sha256) = runs::screenshot(db, tenant_id, path.run_id, path.span_id, path.role).await?.ok_or_else(ApiError::not_found)?;
    let tag = entity_tag(&sha256);
    let cache = [(header::ETAG, HeaderValue::try_from(&tag).context("the tag of a picture")?), (header::CACHE_CONTROL, REVALIDATE)];
    if holds_tag(headers, &tag) {
        return Ok((StatusCode::NOT_MODIFIED, cache).into_response());
    }
    let chain = runs::chain(db, tenant_id, blob_id).await?;
    let turn = super::rebuilding_turn().await?;
    let (rebuilt, _turn) = tokio::task::spawn_blocking(move || (rebuild(&chain, format), turn)).await?;
    let (file, media_type) = rebuilt.with_context(|| format!("rebuilding the picture {blob_id}"))?;
    Ok((cache, [(header::CONTENT_TYPE, HeaderValue::from_static(media_type)), (header::X_CONTENT_TYPE_OPTIONS, NOSNIFF)], file).into_response())
}

/// The bytes of an artifact that a request asks for.
#[derive(Debug, PartialEq, Eq)]
enum Wanted {
    Whole,
    /// From `first` to `last`, both included.
    Part {
        first: u64,
        last: u64,
    },
    Unsatisfiable,
}

/// What `Range` asks of an artifact of `size` bytes: one range of bytes. Several ranges, another
/// unit or a header that cannot be read are ignored, as RFC 9110 lets a server do, and the whole
/// artifact is sent.
fn wanted(headers: &HeaderMap, size: u64) -> Wanted {
    let spec = headers.get(header::RANGE).and_then(|value| value.to_str().ok()).and_then(|value| value.trim().strip_prefix("bytes="));
    let Some((first, last)) = spec.and_then(|spec| spec.split_once('-')) else {
        return Wanted::Whole;
    };
    let (first, last) = (first.trim(), last.trim());
    let range = if first.is_empty() {
        // The last bytes, `-500`. `-0` asks for none: it starts at the end, which cannot be served.
        last.parse::<u64>().ok().map(|suffix| (size - suffix.min(size), u64::MAX))
    } else {
        let last = if last.is_empty() { Some(u64::MAX) } else { last.parse().ok() };
        first.parse::<u64>().ok().zip(last).filter(|(first, last)| first <= last)
    };
    match range {
        None => Wanted::Whole,
        Some((first, _)) if first >= size => Wanted::Unsatisfiable,
        Some((first, last)) => Wanted::Part { first, last: last.min(size - 1) },
    }
}

/// The pieces to read for the bytes `first..=last`: the number of each piece, the offset in it
/// and the length.
fn pieces(seqs: &[i32], sizes: &[i32], first: u64, last: u64) -> Vec<(i32, i32, i32)> {
    let mut start = 0_u64;
    let mut read = Vec::new();
    for (&seq, &size) in seqs.iter().zip(sizes) {
        let end = start + u64::try_from(size).unwrap_or(0);
        if end > first && start <= last {
            // Both are within the piece, whose size is an i32.
            let (from, to) = (first.max(start) - start, (last + 1).min(end) - start);
            read.push((seq, i32::try_from(from).unwrap_or(0), i32::try_from(to - from).unwrap_or(size)));
        }
        start = end;
    }
    read
}

async fn artifact(db: &DatabaseConnection, tenant_id: i32, path: &ArtifactPath, number: u8, headers: &HeaderMap) -> ApiResult<Response> {
    let stored = runs::artifact(db, tenant_id, path.run_id, path.kind, number.into()).await?.ok_or_else(ApiError::not_found)?;
    let total: i64 = stored.sizes.iter().map(|&size| i64::from(size)).sum();
    if total != stored.size_bytes || stored.seqs.len() != stored.sizes.len() {
        return Err(anyhow::anyhow!("the pieces of the artifact {} have {total} bytes, not {}", stored.id, stored.size_bytes).into());
    }
    let size = u64::try_from(stored.size_bytes).context("the size of an artifact")?;
    let (status, first, last) = match wanted(headers, size) {
        Wanted::Unsatisfiable => {
            let refused = ApiError::new(StatusCode::RANGE_NOT_SATISFIABLE, "range_not_satisfiable", RANGE_REFUSED);
            return Ok(([(header::CONTENT_RANGE, format!("bytes */{size}"))], refused).into_response());
        }
        Wanted::Part { first, last } => (StatusCode::PARTIAL_CONTENT, first, last),
        Wanted::Whole => (StatusCode::OK, 0, size.saturating_sub(1)),
    };
    let read = if size == 0 { Vec::new() } else { pieces(&stored.seqs, &stored.sizes, first, last) };
    let length = if size == 0 { 0 } else { last - first + 1 };
    let content_type = HeaderValue::try_from(stored.content_type).context("the media type of an artifact")?;

    let (db, key) = (db.clone(), (stored.id, stored.started_at));
    let body = futures_util::stream::iter(read)
        .then(move |(seq, offset, length)| {
            let db = db.clone();
            async move {
                let bytes = runs::artifact_bytes(&db, tenant_id, key, seq, offset, length).await?;
                bytes.map(Bytes::from).ok_or_else(|| DbErr::RecordNotFound(format!("the piece {seq} of the artifact {}", key.0)))
            }
        })
        .inspect_err(|error| tracing::error!("An artifact was cut while it was sent: {error}"));

    let mut response = (status, [(header::CONTENT_TYPE, content_type), (header::ACCEPT_RANGES, HeaderValue::from_static("bytes")), (header::X_CONTENT_TYPE_OPTIONS, NOSNIFF)], Body::from_stream(body)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    if status == StatusCode::PARTIAL_CONTENT {
        headers.insert(header::CONTENT_RANGE, HeaderValue::try_from(format!("bytes {first}-{last}/{size}")).context("a content range")?);
    }
    Ok(response)
}

/// The report file of a run of the tenant, with the name it is saved with.
async fn report_of(db: &DatabaseConnection, tenant_id: i32, run_id: Uuid) -> ApiResult<(String, Vec<u8>)> {
    let gathered = match report_file::gather(db, tenant_id, run_id).await {
        Ok(gathered) => gathered,
        Err(Unavailable::NotFound) => return Err(ApiError::not_found()),
        Err(Unavailable::NoReport) => return Err(ApiError::conflict("report_missing", REPORT_MISSING)),
        Err(Unavailable::TooLarge) => return Err(ApiError::conflict("report_too_large", REPORT_TOO_LARGE)),
        Err(Unavailable::Db(error)) => return Err(error.into()),
    };
    let file_name = gathered.file_name();
    let turn = super::rebuilding_turn().await?;
    let (written, _turn) = tokio::task::spawn_blocking(move || (report_file::write(&gathered), turn)).await?;
    let bytes = written.with_context(|| format!("writing the report file of the run {run_id}"))?;
    Ok((file_name, bytes))
}

/// Stores an uploaded report file as a run of the tenant. The answer is 201 for a new run and 200
/// for a run that the tenant has already, so that a pipeline may send a report again.
async fn upload(db: &DatabaseConnection, tenant_id: i32, server_id: &str, bytes: Bytes, now: DateTime<Utc>) -> ApiResult<(StatusCode, RunUploaded)> {
    let limits = Limits { max_archive_bytes: REPORT_MAX_BYTES, ..Limits::default() };
    // The turn goes with the reading, so a caller that leaves does not free it while the work
    // goes on. Then it is kept to the end: the pictures stay in memory until they are stored.
    let turn = super::unpacking_turn().await?;
    let (read, _turn) = tokio::task::spawn_blocking(move || (report::read(&bytes, &limits), turn)).await?;
    let report = read.map_err(|invalid| ApiError::invalid(REPORT_INVALID, invalid.to_string()))?;
    let run_id = report.manifest.run_id;
    // An upload never makes a test case. One code for a test case of another tenant and for one
    // that does not exist, so the answer says nothing of other tenants.
    if !testcases::owned(db, tenant_id, report.manifest.testcase_id).await? {
        return Err(ApiError::invalid("testcase_unknown", TESTCASE_UNKNOWN));
    }
    let origin = Origin { tenant_id, trigger: RunTrigger::Upload, schedule_id: None, server_id, runner_id: None, location: None };
    let believed = upload_believed(db, now).await?;
    match store(db, &origin, None, report, believed).await {
        Ok(run_id) => Ok((StatusCode::CREATED, RunUploaded { run_id })),
        // `store` looks for the id among the runs of every tenant.
        Err(StoreError::Duplicate) if runs::find(db, tenant_id, run_id).await?.is_some() => Ok((StatusCode::OK, RunUploaded { run_id })),
        Err(StoreError::Duplicate) => Err(ApiError::conflict("run_exists", RUN_EXISTS)),
        Err(StoreError::Refused(message)) => Err(ApiError::invalid(REPORT_INVALID, message)),
        Err(StoreError::Db(error)) => Err(error.into()),
    }
}

#[utoipa::path(
    get, path = "/{tenant_name}/runs", tag = "runs", summary = "List the runs of the tenant, the newest first",
    params(("tenant_name" = String, Path), RunQuery),
    responses((status = 200, body = RunPage), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 422, body = ErrorBody))
)]
pub async fn list_runs(scope: Tenant<Read>, ValidQuery(query): ValidQuery<RunQuery>, State(state): State<AppState>) -> ApiResult<Json<RunPage>> {
    let (filter, paging) = query.split();
    let rows = runs::list(&state.db, scope.tenant.id, &filter, paging.offset(), paging.rows()).await?;
    let (runs, next_offset) = paging.cut(rows);
    Ok(Json(RunPage { runs, next_offset }))
}

#[utoipa::path(
    post, path = "/{tenant_name}/runs", tag = "runs", summary = "Upload the report file of a run made outside the server",
    description = "The test case of the report must exist in the tenant: an upload never creates one. The run must have started within the retention of the runs (the longer of the two retention periods of the settings) and at most 10 minutes after now.",
    params(("tenant_name" = String, Path)),
    request_body(content = Vec<u8>, content_type = "application/vnd.alyvix.report+zip", description = "The report file, at most 64 MiB"),
    responses(
        (status = 201, description = "The run is stored", body = RunUploaded),
        (status = 200, description = "The tenant has the run already: nothing changed", body = RunUploaded),
        (status = 401, body = ErrorBody), (status = 403, body = ErrorBody),
        (status = 409, description = "A run with the identifier of the report is stored already, not in this tenant (`run_exists`)", body = ErrorBody),
        (status = 413, body = ErrorBody),
        (status = 422, description = "The report is not valid or cannot be true (`report_invalid`), the tenant has no test case with its identifier (`testcase_unknown`), or the tenant uses all of its storage quota (`storage_full`)", body = ErrorBody)
    )
)]
pub async fn upload_run(scope: Tenant<Upload>, State(state): State<AppState>, bytes: Bytes) -> ApiResult<(StatusCode, Json<RunUploaded>)> {
    let server_id = state.server_id.as_deref().context("the id of this server was not read when the web server started")?;
    super::storage::room(&state, scope.tenant.id).await?;
    let (status, uploaded) = upload(&state.db, scope.tenant.id, server_id, bytes, Utc::now()).await?;
    Ok((status, Json(uploaded)))
}

#[utoipa::path(
    get, path = "/{tenant_name}/runs/{run_id}", tag = "runs", summary = "A run, its artifacts and a page of its spans",
    params(("tenant_name" = String, Path), ("run_id" = Uuid, Path), Paging),
    responses((status = 200, body = RunInfo), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 422, body = ErrorBody))
)]
pub async fn read_run(scope: Tenant<Read>, ValidPath(path): ValidPath<RunPath>, ValidQuery(paging): ValidQuery<Paging>, State(state): State<AppState>) -> ApiResult<Json<RunInfo>> {
    Ok(Json(read(&state.db, scope.tenant.id, path.run_id, &paging).await?))
}

#[utoipa::path(
    get, path = "/{tenant_name}/runs/{run_id}/report", tag = "runs", summary = "The run as one report file, as the runtime writes it",
    description = "The file opens in the runtime and in the report viewer of Studio as the file of the run. The test case is the revision of the run, the pictures that the spans show come back as they were stored. Every video of the run is there, as the report had it.",
    params(("tenant_name" = String, Path), ("run_id" = Uuid, Path)),
    responses(
        (status = 200, description = "The report file, with Content-Disposition and a name that ends with `.report.alyvix`", body = Vec<u8>, content_type = "application/vnd.alyvix.report+zip"),
        (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "The run ended before the runtime wrote a report (`report_missing`), or its parts are larger than a report file (`report_too_large`)", body = ErrorBody),
        (status = 422, body = ErrorBody),
        (status = 503, description = "The file was not written within 2 minutes (`report_timeout`)", body = ErrorBody)
    )
)]
pub async fn read_report(scope: Tenant<Read>, ValidPath(path): ValidPath<RunPath>, State(state): State<AppState>) -> ApiResult<Response> {
    let written = tokio::time::timeout(REPORT_TIME_LIMIT, report_of(&state.db, scope.tenant.id, path.run_id)).await;
    let (file_name, bytes) = written.map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "report_timeout", REPORT_TIMEOUT))??;
    let disposition = HeaderValue::try_from(format!("attachment; filename=\"{file_name}\"")).context("the name of a report file")?;
    let headers = [(header::CONTENT_TYPE, HeaderValue::from_static(report_file::MEDIA_TYPE)), (header::CONTENT_DISPOSITION, disposition), (header::X_CONTENT_TYPE_OPTIONS, NOSNIFF)];
    Ok((headers, bytes).into_response())
}

#[utoipa::path(
    get, path = "/{tenant_name}/runs/{run_id}/values", tag = "runs", summary = "The values of a run, in its order",
    params(("tenant_name" = String, Path), ("run_id" = Uuid, Path), Paging),
    responses((status = 200, body = ValuePage), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 422, body = ErrorBody))
)]
pub async fn list_values(scope: Tenant<Read>, ValidPath(path): ValidPath<RunPath>, ValidQuery(paging): ValidQuery<Paging>, State(state): State<AppState>) -> ApiResult<Json<ValuePage>> {
    Ok(Json(read_values(&state.db, scope.tenant.id, path.run_id, &paging).await?))
}

#[utoipa::path(
    get, path = "/{tenant_name}/runs/{run_id}/screenshots/{span_id}/{role}", tag = "runs", summary = "A screenshot of a span, rebuilt as one image file",
    params(
        ("tenant_name" = String, Path), ("run_id" = Uuid, Path), ("span_id" = i32, Path), ("role" = ScreenshotRole, Path), ScreenshotQuery,
        ("If-None-Match" = Option<String>, Header, description = "The ETag of an earlier answer")
    ),
    responses(
        (status = 200, description = "The picture; ETag is its identity", content((Vec<u8> = "image/webp"), (Vec<u8> = "image/png"))),
        (status = 304, description = "The picture has the tag of If-None-Match"),
        (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 422, body = ErrorBody)
    )
)]
pub async fn read_screenshot(
    scope: Tenant<Read>,
    ValidPath(path): ValidPath<ScreenshotPath>,
    ValidQuery(query): ValidQuery<ScreenshotQuery>,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    screenshot(&state.db, scope.tenant.id, &path, query.format, &headers).await
}

#[utoipa::path(
    get, path = "/{tenant_name}/runs/{run_id}/artifacts/{kind}", tag = "runs", summary = "An artifact of a run, whole or one range of its bytes",
    params(
        ("tenant_name" = String, Path), ("run_id" = Uuid, Path), ("kind" = ArtifactKind, Path), ArtifactQuery,
        ("Range" = Option<String>, Header, description = "One range of bytes, for example `bytes=0-1048575`")
    ),
    responses(
        (status = 200, description = "The artifact, with its media type", body = Vec<u8>, content_type = "application/octet-stream"),
        (status = 206, description = "The range of Range, with Content-Range", body = Vec<u8>, content_type = "application/octet-stream"),
        (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 416, description = "The range is outside the artifact (`range_not_satisfiable`)", body = ErrorBody),
        (status = 422, body = ErrorBody)
    )
)]
pub async fn read_artifact(scope: Tenant<Read>, ValidPath(path): ValidPath<ArtifactPath>, ValidQuery(query): ValidQuery<ArtifactQuery>, State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    artifact(&state.db, scope.tenant.id, &path, query.number, &headers).await
}

#[cfg(test)]
mod tests {
    use std::ops::RangeInclusive;
    use std::path::PathBuf;

    use alyvix_format::Archive;
    use alyvix_imgstore::{Picture, Store, StoreWriter};
    use axum::body::to_bytes;
    use chrono::{Duration, SecondsFormat, TimeZone};
    use sea_orm::{ActiveModelTrait, ActiveValue};
    use serde_json::{Map, Value, json};

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::alpha::entities::enums::{BlobCodec, BlobKind, RevisionOrigin, RunExit};
    use crate::alpha::entities::{blobs, testcase_revisions, testcases};
    use crate::alpha::ingest::report::read as read_report;
    use crate::alpha::ingest::store::{Failed, store_failed};
    use crate::alpha::repositories::runs::{RunFilter, Table};
    use crate::db::statement;
    use crate::entities::tenants;

    /// The report of the fixtures of the runtime repository, as another run, maybe with a video.
    fn report(run_id: Uuid, video: Option<Vec<u8>>) -> crate::alpha::ingest::report::Report {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../alyvix-alpha/alyvix/spec/fixtures/archives/portal_login_timeout.report.alyvix");
        let mut archive = Archive::read(&std::fs::read(path).unwrap(), &Limits::default()).unwrap();
        let mut manifest = archive.report_manifest().unwrap();
        manifest.run_id = run_id;
        archive.set_report_manifest(&manifest).unwrap();
        if let Some(video) = video {
            archive.insert("artifacts/video.webm", video).unwrap();
        }
        read_report(&archive.to_bytes().unwrap(), &Limits::default()).unwrap()
    }

    fn any_time() -> RangeInclusive<DateTime<Utc>> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()..=Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap()
    }

    fn origin(tenant_id: i32) -> Origin<'static> {
        Origin { tenant_id, trigger: RunTrigger::Schedule, schedule_id: None, server_id: "server-1", runner_id: None, location: Some("rome") }
    }

    fn page(limit: u64, offset: u64) -> Paging {
        serde_json::from_value(json!({"limit": limit, "offset": offset})).unwrap()
    }

    fn refused<T: std::fmt::Debug>(result: ApiResult<T>) -> (StatusCode, &'static str) {
        let error = result.expect_err("refused");
        (error.status, error.code)
    }

    fn with(name: header::HeaderName, value: &str) -> HeaderMap {
        HeaderMap::from_iter([(name, HeaderValue::from_str(value).unwrap())])
    }

    async fn body(response: Response) -> Vec<u8> {
        to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec()
    }

    /// Two tenants; the first one has the test case of the fixture and one run of it stored.
    async fn tenants_and_run(db: &DatabaseConnection, video: Option<Vec<u8>>) -> (i32, i32, Uuid) {
        let mut ids = Vec::new();
        for name in ["ours", "others"] {
            ids.push(tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db).await.unwrap().id);
        }
        let report = report(Uuid::new_v4(), video);
        let testcase = testcases::ActiveModel { id: ActiveValue::Set(report.manifest.testcase_id), tenant_id: ActiveValue::Set(ids[0]), name: ActiveValue::Set("portal_login".to_owned()), ..Default::default() };
        testcase.insert(db).await.unwrap();
        let run_id = store(db, &origin(ids[0]), None, report, any_time()).await.unwrap();
        (ids[0], ids[1], run_id)
    }

    /// The file of the report of the fixtures as another run that started at `started_at`, maybe
    /// of another test case.
    fn report_file(run_id: Uuid, started_at: DateTime<Utc>, testcase_id: Option<Uuid>) -> Bytes {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../alyvix-alpha/alyvix/spec/fixtures/archives/portal_login_timeout.report.alyvix");
        let mut archive = Archive::read(&std::fs::read(path).unwrap(), &Limits::default()).unwrap();
        if let Some(testcase_id) = testcase_id {
            let mut testcase = archive.testcase_manifest().unwrap();
            testcase.testcase_id = testcase_id;
            archive.set_testcase_manifest(&testcase).unwrap();
            archive.seal().unwrap();
        }
        let mut manifest = archive.report_manifest().unwrap();
        manifest.run_id = run_id;
        archive.set_report_manifest(&manifest).unwrap();
        let start = started_at.to_rfc3339_opts(SecondsFormat::Millis, true);
        let run = String::from_utf8(archive.get("run.json").unwrap().to_vec()).unwrap().replace("2026-12-03T08:20:00.000Z", &start);
        archive.insert("run.json", run.into_bytes()).unwrap();
        Bytes::from(archive.to_bytes().unwrap())
    }

    #[test]
    fn a_range_is_one_range_of_bytes_inside_the_artifact() {
        let range = |value: &str, size: u64| wanted(&with(header::RANGE, value), size);
        assert_eq!(wanted(&HeaderMap::new(), 10), Wanted::Whole);
        assert_eq!(range("bytes=2-5", 10), Wanted::Part { first: 2, last: 5 });
        assert_eq!(range("bytes=2-", 10), Wanted::Part { first: 2, last: 9 });
        assert_eq!(range("bytes=8-100", 10), Wanted::Part { first: 8, last: 9 });
        assert_eq!(range("bytes=-3", 10), Wanted::Part { first: 7, last: 9 });
        assert_eq!(range("bytes=-30", 10), Wanted::Part { first: 0, last: 9 });
        for unsatisfiable in ["bytes=10-", "bytes=10-20", "bytes=-0"] {
            assert_eq!(range(unsatisfiable, 10), Wanted::Unsatisfiable, "{unsatisfiable}");
        }
        assert_eq!(range("bytes=0-", 0), Wanted::Unsatisfiable);
        // What cannot be read, several ranges and other units are ignored.
        for ignored in ["bytes=5-2", "bytes=0-1,4-5", "bytes=a-b", "bytes=-", "items=0-1", "bytes 0-1"] {
            assert_eq!(range(ignored, 10), Wanted::Whole, "{ignored}");
        }
    }

    #[test]
    fn a_range_reads_only_the_parts_of_the_pieces_that_hold_it() {
        let (seqs, sizes) = ([0, 1, 2], [4, 4, 2]);
        assert_eq!(pieces(&seqs, &sizes, 0, 9), [(0, 0, 4), (1, 0, 4), (2, 0, 2)]);
        assert_eq!(pieces(&seqs, &sizes, 3, 4), [(0, 3, 1), (1, 0, 1)]);
        assert_eq!(pieces(&seqs, &sizes, 5, 6), [(1, 1, 2)]);
        assert_eq!(pieces(&seqs, &sizes, 9, 9), [(2, 1, 1)]);
    }

    #[test]
    fn if_none_match_holds_the_tag_weak_or_strong_or_a_star() {
        let tag = entity_tag(&[0xab; 32]);
        assert!(tag.starts_with("W/\"abab") && tag.ends_with('"'));
        let opaque = tag.trim_start_matches("W/").to_owned();
        for held in [tag.clone(), opaque.clone(), format!("\"other\", {tag}"), "*".to_owned()] {
            assert!(holds_tag(&with(header::IF_NONE_MATCH, &held), &tag), "{held}");
        }
        assert!(!holds_tag(&HeaderMap::new(), &tag));
        assert!(!holds_tag(&with(header::IF_NONE_MATCH, "W/\"abab\""), &tag));
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn runs_are_listed_filtered_and_read_with_their_spans_only_in_their_tenant() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (ours, others, first) = tenants_and_run(db, None).await;
        let second = store(db, &origin(ours), None, report(Uuid::new_v4(), None), any_time()).await.unwrap();
        let run = runs::find(db, ours, first).await.unwrap().unwrap();
        assert_eq!((run.exit, run.trigger, run.hostname.as_str(), run.arguments["password"].as_str()), (RunExit::Failed, RunTrigger::Schedule, "monitor01", Some("***")));
        // A run that failed in October, so two months have partitions.
        let october = Utc.with_ymd_and_hms(2026, 10, 15, 0, 0, 0).unwrap();
        let failed = Failed { testcase_id: run.testcase_id, revision_id: run.revision_id, hostname: "server-host", started_at: october, duration_us: 0, code: "runner_lost", message: "lost", arguments: &Map::new() };
        let old = store_failed(db, &origin(ours), &failed).await.unwrap();
        db.execute_raw(statement("UPDATE alpha.runs SET exit = 'ok' WHERE id = $1", [second.into()])).await.unwrap();

        let ids = |rows: Vec<runs::Run>| rows.into_iter().map(|run| run.id).collect::<Vec<Uuid>>();
        let listed = |filter: RunFilter| async move { ids(runs::list(db, ours, &filter, 0, 10).await.unwrap()) };
        let mut newest = vec![first, second];
        newest.sort_unstable_by(|a, b| b.cmp(a));
        assert_eq!(listed(RunFilter::default()).await, [newest.clone(), vec![old]].concat());
        let december = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        assert_eq!(listed(RunFilter { from: Some(december), ..Default::default() }).await, newest);
        assert_eq!(listed(RunFilter { to: Some(december), ..Default::default() }).await, [old]);
        assert_eq!(listed(RunFilter { exit: Some(RunExit::Ok), ..Default::default() }).await, [second]);
        assert_eq!(listed(RunFilter { exit: Some(RunExit::Failed), to: Some(december), ..Default::default() }).await, [old]);
        assert!(listed(RunFilter { testcase_id: Some(Uuid::new_v4()), ..Default::default() }).await.is_empty());
        assert_eq!(listed(RunFilter { testcase_id: Some(run.testcase_id), ..Default::default() }).await.len(), 3);
        assert_eq!(ids(runs::list(db, ours, &RunFilter::default(), 2, 10).await.unwrap()), [old]);

        // The run, its artifacts and its spans by pages; a parent comes before its children.
        let info = read(db, ours, first, &page(500, 0)).await.unwrap();
        assert_eq!((info.run.id, info.spans.len(), info.next_offset, info.artifacts.len()), (first, 7, None, 1));
        assert_eq!((info.spans[0].span_id, info.spans[0].parent_span_id), (1, None));
        assert!(info.spans.iter().skip(1).all(|span| span.parent_span_id.is_some_and(|parent| parent < span.span_id)));
        let failure = &info.spans[3];
        assert_eq!((failure.span_id, failure.item_ref.as_str(), failure.screenshots.clone(), failure.metrics.clone()), (4, "main/node/n2", vec!["failure".to_owned()], json!({})));
        assert_eq!(failure.attributes.as_ref().and_then(|attributes| attributes["url"].as_str()), Some("https://example.com/login"));
        let second_page = read(db, ours, first, &page(2, 2)).await.unwrap();
        assert_eq!((second_page.spans.iter().map(|span| span.span_id).collect::<Vec<i32>>(), second_page.next_offset), (vec![3, 4], Some(4)));
        let values = read_values(db, ours, first, &page(100, 0)).await.unwrap();
        assert_eq!((values.values.len(), values.values[0].name.as_str(), values.values[0].seq, values.next_offset), (1, "order_total", 1, None));
        // A run without spans.
        assert!(read(db, ours, old, &page(100, 0)).await.unwrap().spans.is_empty());

        // Another tenant sees none of it, also when it gives the start of the run.
        assert!(runs::list(db, others, &RunFilter::default(), 0, 10).await.unwrap().is_empty());
        assert!(runs::find(db, others, first).await.unwrap().is_none());
        assert_eq!(refused(read(db, others, first, &page(100, 0)).await), (StatusCode::NOT_FOUND, "not_found"));
        assert_eq!(refused(read_values(db, others, first, &page(100, 0)).await), (StatusCode::NOT_FOUND, "not_found"));
        assert!(runs::spans(db, others, &run, 0, 10).await.unwrap().is_empty());
        assert!(runs::values(db, others, &run, 0, 10).await.unwrap().is_empty());
        assert!(runs::artifacts(db, others, &run).await.unwrap().is_empty());
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn an_uploaded_report_is_stored_once_for_a_test_case_of_the_tenant_within_the_retention() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let mut ids = Vec::new();
        for name in ["ours", "others"] {
            ids.push(tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db).await.unwrap().id);
        }
        let (ours, others) = (ids[0], ids[1]);
        let now = Utc::now();
        let testcase_id = report(Uuid::new_v4(), None).manifest.testcase_id;
        let first = Uuid::new_v4();
        let file = report_file(first, now - Duration::hours(1), None);
        let sent = |tenant_id: i32, bytes: Bytes| upload(db, tenant_id, "server-1", bytes, now);

        // No tenant has the test case yet: an upload does not make it.
        assert_eq!(refused(sent(ours, file.clone()).await), (StatusCode::UNPROCESSABLE_ENTITY, "testcase_unknown"));
        let testcase = testcases::ActiveModel { id: ActiveValue::Set(testcase_id), tenant_id: ActiveValue::Set(ours), name: ActiveValue::Set("portal_login".to_owned()), ..Default::default() };
        testcase.insert(db).await.unwrap();
        // A revision saved in the editor, with another logic than the one of the report.
        let edited = testcase_revisions::ActiveModel {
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
        };
        let edited = edited.insert(db).await.unwrap().id;
        // The test case is of another tenant: the same answer.
        assert_eq!(refused(sent(others, file.clone()).await), (StatusCode::UNPROCESSABLE_ENTITY, "testcase_unknown"));

        let (status, uploaded) = sent(ours, file.clone()).await.unwrap();
        assert_eq!((status, uploaded.run_id), (StatusCode::CREATED, first));
        let run = runs::find(db, ours, first).await.unwrap().unwrap();
        assert_eq!((run.trigger, run.schedule_id, run.runner_id, run.location.as_deref(), run.server_id.as_str()), (RunTrigger::Upload, None, None, None, "server-1"));
        // The logic of the report was new: its test case became a revision with origin `run`.
        let revision = crate::alpha::repositories::testcases::revision(db, ours, testcase_id, run.revision_id).await.unwrap().unwrap();
        assert!(revision.origin == RevisionOrigin::Run && revision.id != edited);
        // The same report again is stored already; another run of the same logic shares the revision.
        let (status, again) = sent(ours, file.clone()).await.unwrap();
        assert_eq!((status, again.run_id), (StatusCode::OK, first));
        let second = sent(ours, report_file(Uuid::new_v4(), now - Duration::hours(2), None)).await.unwrap().1.run_id;
        assert_eq!(runs::find(db, ours, second).await.unwrap().unwrap().revision_id, run.revision_id);
        assert!(crate::alpha::repositories::testcases::revisions(db, ours, testcase_id, 0, 10).await.unwrap().unwrap().len() == 2);

        // A start older than the retention of the settings (72 hours), or later than 10 minutes
        // from now, cannot be true; a longer retention lets the old one in.
        for start in [now - Duration::hours(73), now + Duration::minutes(11)] {
            assert_eq!(refused(sent(ours, report_file(Uuid::new_v4(), start, None)).await), (StatusCode::UNPROCESSABLE_ENTITY, "report_invalid"));
        }
        db.execute_raw(statement("UPDATE settings SET failed_retention_period = 1000", [])).await.unwrap();
        assert_eq!(sent(ours, report_file(Uuid::new_v4(), now - Duration::hours(73), None)).await.unwrap().0, StatusCode::CREATED);

        // A cut file, no file and a test case file are not reports.
        let testcase_file = std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../alyvix-alpha/alyvix/spec/fixtures/archives/portal_login.alyvix")).unwrap();
        for bytes in [file.slice(..200), Bytes::new(), Bytes::from(testcase_file)] {
            assert_eq!(refused(sent(ours, bytes).await), (StatusCode::UNPROCESSABLE_ENTITY, "report_invalid"));
        }

        // The other tenant sends a report of its own test case with the id of our run: refused,
        // and nothing of our run is shown.
        let theirs = Uuid::new_v4();
        let testcase = testcases::ActiveModel { id: ActiveValue::Set(theirs), tenant_id: ActiveValue::Set(others), name: ActiveValue::Set("portal_login".to_owned()), ..Default::default() };
        testcase.insert(db).await.unwrap();
        assert_eq!(refused(sent(others, report_file(first, now - Duration::hours(1), Some(theirs))).await), (StatusCode::CONFLICT, "run_exists"));
        assert!(runs::find(db, others, first).await.unwrap().is_none());
        assert_eq!(sent(others, report_file(Uuid::new_v4(), now - Duration::hours(1), Some(theirs))).await.unwrap().0, StatusCode::CREATED);
        database.drop().await;
    }

    /// Stores a frame of a screenshot store as a picture of the tenant.
    async fn picture(db: &DatabaseConnection, tenant_id: i32, store: &Store<'_>, index: usize, base_blob_id: Option<i64>, identity: u8) -> i64 {
        let info = &store.frames()[index];
        let codec = match info.codec {
            Codec::WebpLossless => BlobCodec::WebpLossless,
            Codec::Png => BlobCodec::Png,
            Codec::WebpLossy => BlobCodec::WebpLossy,
        };
        let row = blobs::ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            sha256: ActiveValue::Set(vec![identity; 32]),
            kind: ActiveValue::Set(if base_blob_id.is_some() { BlobKind::DeltaFrame } else { BlobKind::KeyFrame }),
            base_blob_id: ActiveValue::Set(base_blob_id),
            width: ActiveValue::Set(i32::try_from(info.width).unwrap()),
            height: ActiveValue::Set(i32::try_from(info.height).unwrap()),
            codec: ActiveValue::Set(codec),
            pixels_sha256: ActiveValue::Set(info.pixels_sha256.to_vec()),
            data: ActiveValue::Set(store.payload(index).unwrap().to_vec()),
            ..Default::default()
        };
        row.insert(db).await.unwrap().id
    }

    async fn link(db: &DatabaseConnection, run: &runs::Run, span_id: i32, role: &str, blob_id: i64) {
        let row = json!({"run_id": run.id.to_string(), "span_id": span_id, "role": role, "blob_id": blob_id, "started_at": run.started_at});
        runs::insert(db, Table::Screenshots, &[row]).await.unwrap();
    }

    fn path(run_id: Uuid, span_id: i32, role: ScreenshotRole) -> ScreenshotPath {
        ScreenshotPath { run_id, span_id, role }
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_screenshot_is_rebuilt_from_its_frames_of_the_tenant_and_tagged() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (ours, others, run_id) = tenants_and_run(db, None).await;
        let run = runs::find(db, ours, run_id).await.unwrap().unwrap();

        // The picture of the failure of the fixture, a key frame.
        let failure = path(run_id, 4, ScreenshotRole::Failure);
        let sent = screenshot(db, ours, &failure, ImageFormat::Webp, &HeaderMap::new()).await.unwrap();
        assert_eq!((sent.status(), sent.headers()[header::CONTENT_TYPE].to_str().unwrap(), sent.headers()[header::CACHE_CONTROL].to_str().unwrap()), (StatusCode::OK, "image/webp", "private, no-cache"));
        let tag = sent.headers()[header::ETAG].to_str().unwrap().to_owned();
        let file = body(sent).await;
        assert!(file.starts_with(b"RIFF") && &file[8..12] == b"WEBP");
        let again = screenshot(db, ours, &failure, ImageFormat::Webp, &with(header::IF_NONE_MATCH, &tag)).await.unwrap();
        assert_eq!((again.status(), again.headers()[header::ETAG].to_str().unwrap()), (StatusCode::NOT_MODIFIED, tag.as_str()));
        assert!(body(again).await.is_empty());
        let png = screenshot(db, ours, &failure, ImageFormat::Png, &HeaderMap::new()).await.unwrap();
        assert_eq!(png.headers()[header::CONTENT_TYPE], "image/png");
        assert!(Picture::from_png(&body(png).await).is_ok());

        // A picture that is a delta frame on top of a key frame.
        let base = Picture::new(64, 48, vec![200; 64 * 48 * 3]).unwrap();
        let mut pixels = base.pixels().to_vec();
        pixels[..30].fill(10);
        let changed = Picture::new(64, 48, pixels).unwrap();
        let mut writer = StoreWriter::new(Codec::WebpLossless).unwrap();
        writer.push(&base).unwrap();
        writer.push(&changed).unwrap();
        let bytes = writer.finish().unwrap();
        let frames = Store::open(&bytes).unwrap();
        assert_eq!(frames.frames()[1].base, Some(0));
        let key = picture(db, ours, &frames, 0, None, 1).await;
        let delta = picture(db, ours, &frames, 1, Some(key), 2).await;
        link(db, &run, 4, "success", delta).await;
        let rebuilt = screenshot(db, ours, &path(run_id, 4, ScreenshotRole::Success), ImageFormat::Png, &HeaderMap::new()).await.unwrap();
        assert_eq!(rebuilt.headers()[header::ETAG].to_str().unwrap(), entity_tag(&[2; 32]));
        assert_eq!(Picture::from_png(&body(rebuilt).await).unwrap(), changed);

        // A delta frame whose base is a picture of another tenant is not rebuilt.
        let theirs = picture(db, others, &frames, 0, None, 3).await;
        let borrowed = picture(db, ours, &frames, 1, Some(theirs), 4).await;
        link(db, &run, 4, "annotation", borrowed).await;
        assert_eq!(refused(screenshot(db, ours, &path(run_id, 4, ScreenshotRole::Annotation), ImageFormat::Png, &HeaderMap::new()).await), (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"));
        // A frame whose pixels are not the ones of its hash is not sent.
        db.execute_raw(statement("UPDATE alpha.blobs SET pixels_sha256 = $1 WHERE id = $2", [vec![0_u8; 32].into(), key.into()])).await.unwrap();
        assert_eq!(refused(screenshot(db, ours, &path(run_id, 4, ScreenshotRole::Success), ImageFormat::Png, &HeaderMap::new()).await).0, StatusCode::INTERNAL_SERVER_ERROR);

        // A link to a picture of another tenant, another tenant, another span or role: not found.
        link(db, &run, 1, "annotation", theirs).await;
        assert_eq!(refused(screenshot(db, ours, &path(run_id, 1, ScreenshotRole::Annotation), ImageFormat::Webp, &HeaderMap::new()).await), (StatusCode::NOT_FOUND, "not_found"));
        assert_eq!(refused(screenshot(db, others, &failure, ImageFormat::Webp, &HeaderMap::new()).await), (StatusCode::NOT_FOUND, "not_found"));
        assert!(runs::chain(db, others, delta).await.unwrap().is_empty());
        assert_eq!(refused(screenshot(db, ours, &path(run_id, 3, ScreenshotRole::Failure), ImageFormat::Webp, &HeaderMap::new()).await), (StatusCode::NOT_FOUND, "not_found"));
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn an_artifact_is_streamed_whole_or_by_range_only_in_its_tenant() {
        const PIECE: usize = 4 * 1024 * 1024;
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        // A video of two pieces.
        let video: Vec<u8> = (0..PIECE + 10).map(|index| u8::try_from(index % 251).unwrap()).collect();
        let (ours, others, run_id) = tenants_and_run(db, Some(video.clone())).await;
        let size = video.len();
        let kind = ArtifactPath { run_id, kind: ArtifactKind::Video };

        let listed = read(db, ours, run_id, &page(1, 0)).await.unwrap().artifacts;
        // Listed by the name of their kind: the log, then the video.
        assert_eq!((listed.len(), listed[0].kind, listed[1].kind, listed[1].content_type.as_str(), listed[1].size_bytes), (2, ArtifactKind::Log, ArtifactKind::Video, "video/webm", i64::try_from(size).unwrap()));

        let whole = artifact(db, ours, &kind, 0, &HeaderMap::new()).await.unwrap();
        let headers = whole.headers().clone();
        assert_eq!((whole.status(), &headers[header::CONTENT_TYPE], &headers[header::ACCEPT_RANGES]), (StatusCode::OK, &HeaderValue::from_static("video/webm"), &HeaderValue::from_static("bytes")));
        assert_eq!(headers[header::CONTENT_LENGTH], HeaderValue::from(size));
        assert!(body(whole).await == video);

        // A range across the two pieces, and the last bytes.
        let across = artifact(db, ours, &kind, 0, &with(header::RANGE, &format!("bytes={}-{}", PIECE - 5, PIECE + 4))).await.unwrap();
        assert_eq!((across.status(), across.headers()[header::CONTENT_RANGE].to_str().unwrap()), (StatusCode::PARTIAL_CONTENT, format!("bytes {}-{}/{size}", PIECE - 5, PIECE + 4).as_str()));
        assert_eq!(across.headers()[header::CONTENT_LENGTH], HeaderValue::from(10));
        assert_eq!(body(across).await, video[PIECE - 5..PIECE + 5]);
        let tail = artifact(db, ours, &kind, 0, &with(header::RANGE, "bytes=-3")).await.unwrap();
        assert_eq!(body(tail).await, video[size - 3..]);

        let outside = artifact(db, ours, &kind, 0, &with(header::RANGE, &format!("bytes={size}-"))).await.unwrap();
        assert_eq!((outside.status(), outside.headers()[header::CONTENT_RANGE].to_str().unwrap()), (StatusCode::RANGE_NOT_SATISFIABLE, format!("bytes */{size}").as_str()));
        assert_eq!(outside.extensions().get::<ApiError>().map(|error| error.code), Some("range_not_satisfiable"));

        // Another kind, another tenant, or the key of the artifact given to another tenant.
        assert_eq!(refused(artifact(db, ours, &ArtifactPath { run_id, kind: ArtifactKind::NetworkLog }, 0, &HeaderMap::new()).await), (StatusCode::NOT_FOUND, "not_found"));
        assert_eq!(refused(artifact(db, others, &kind, 0, &HeaderMap::new()).await), (StatusCode::NOT_FOUND, "not_found"));
        let stored = runs::artifact(db, ours, run_id, ArtifactKind::Video, 0).await.unwrap().unwrap();
        assert_eq!((stored.seqs.clone(), stored.sizes.clone()), (vec![0, 1], vec![i32::try_from(PIECE).unwrap(), 10]));
        assert!(runs::artifact_bytes(db, others, (stored.id, stored.started_at), 0, 0, 10).await.unwrap().is_none());
        assert_eq!(runs::artifact_bytes(db, ours, (stored.id, stored.started_at), 1, 2, 3).await.unwrap().unwrap(), video[PIECE + 2..PIECE + 5]);
        database.drop().await;
    }

    /// JSON with every number as a float: the rows keep `2000` of a report as `2000.0`.
    fn as_floats(value: Value) -> Value {
        match value {
            Value::Number(number) => json!(number.as_f64()),
            Value::Array(items) => Value::Array(items.into_iter().map(as_floats).collect()),
            Value::Object(members) => Value::Object(members.into_iter().map(|(name, item)| (name, as_floats(item))).collect()),
            other => other,
        }
    }

    /// The lines of a JSON Lines entry, without the members named.
    fn json_lines(bytes: &[u8], without: &str) -> Vec<Value> {
        let lines = bytes.split(|byte| *byte == b'\n').filter(|line| !line.is_empty());
        lines.map(|line| serde_json::from_slice::<Value>(line).unwrap()).map(|mut line| {
            line.as_object_mut().unwrap().remove(without);
            as_floats(line)
        })
        .collect()
    }

    /// The pixels of each screenshot of a report, by span and member of `screenshots`.
    fn pictures(archive: &Archive) -> Vec<(i64, String, Vec<u8>)> {
        let store = Store::open(archive.get("screenshots/run.axs").unwrap()).unwrap();
        let mut found = Vec::new();
        for span in json_lines(archive.get("spans.jsonl").unwrap(), "") {
            for (role, frame) in span["screenshots"].as_object().cloned().unwrap_or_default() {
                let frame = usize::try_from(frame.as_f64().unwrap() as u64).unwrap();
                found.push((span["span_id"].as_f64().unwrap() as i64, role, store.rebuild(frame).unwrap().into_pixels()));
            }
        }
        found
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn an_uploaded_report_comes_back_as_its_file_member_by_member() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let mut ids = Vec::new();
        for name in ["ours", "others"] {
            ids.push(tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db).await.unwrap().id);
        }
        let (ours, others) = (ids[0], ids[1]);
        let (now, run_id) = (Utc::now(), Uuid::new_v4());
        // The report of the fixtures with what a runtime writes besides: the way of the run, the
        // videos of two pages with their starts, a network log, a metric, a line of the browser
        // console, and loop keys that are a number, a text of digits and a text.
        let mut sent = Archive::read(&report_file(run_id, now - Duration::hours(1), None), &Limits::default()).unwrap();
        let mut run: Value = serde_json::from_slice(sent.get("run.json").unwrap()).unwrap();
        run["videos"] = json!([{"file": "video.webm", "start_us": 1_500_000}, {"file": "video-2.webm", "start_us": 4_250_000}]);
        sent.insert("run.json", serde_json::to_vec_pretty(&run).unwrap()).unwrap();
        sent.insert("artifacts/video.webm", (0..=255_u8).cycle().take(5000).collect()).unwrap();
        let second: Vec<u8> = (0..=255_u8).rev().cycle().take(3000).collect();
        sent.insert("artifacts/video-2.webm", second.clone()).unwrap();
        sent.insert("artifacts/network.har", br#"{"log":{"entries":[]}}"#.to_vec()).unwrap();
        sent.insert("flow.jsonl", br#"{"ref":{"graph":"main","node":"n2"},"iteration":[],"start_offset_us":312000,"unmeasured_us":1500000,"status":"timed_out","span_id":4}"#.to_vec()).unwrap();
        let spans = String::from_utf8(sent.get("spans.jsonl").unwrap().to_vec()).unwrap().replacen(r#""attributes":{"#, r#""attributes":{"ttfb":12.5,"score":0.92,"threshold":0.8,"score.c1":0.95,"#, 1).replacen(r#""iteration":[]"#, r#""iteration":[2,"2","b"]"#, 1);
        sent.insert("spans.jsonl", spans.into_bytes()).unwrap();
        let mut log = sent.get("log.jsonl").unwrap().to_vec();
        log.extend_from_slice(b"{\"offset_us\":10313000,\"source\":\"browser_console\",\"level\":\"error\",\"message\":\"Failed to load resource\",\"span_id\":4}\n");
        sent.insert("log.jsonl", log).unwrap();
        let uploaded = Bytes::from(sent.to_bytes().unwrap());

        // The test case has another name on the server than in the report.
        let testcase_id = sent.report_manifest().unwrap().testcase_id;
        let testcase = testcases::ActiveModel { id: ActiveValue::Set(testcase_id), tenant_id: ActiveValue::Set(ours), name: ActiveValue::Set("Portal login".to_owned()), ..Default::default() };
        testcase.insert(db).await.unwrap();
        assert_eq!(upload(db, ours, "server-1", uploaded, now).await.unwrap().0, StatusCode::CREATED);

        let (file_name, bytes) = report_of(db, ours, run_id).await.unwrap();
        assert!(file_name.starts_with("portal_login_") && file_name.ends_with("_UTC+0100.report.alyvix"), "{file_name}");
        if let Ok(path) = std::env::var("ALYVIX_TEST_REPORT_OUT") {
            std::fs::write(path, &bytes).unwrap();
        }
        // The reader of the server takes it as a report whose hashes are true.
        read_report(&bytes, &Limits::default()).unwrap();
        let back = Archive::read(&bytes, &Limits::default()).unwrap();
        back.verify().unwrap();
        assert_eq!(back.paths().collect::<Vec<&str>>(), sent.paths().collect::<Vec<&str>>());
        let mut same_bytes = Vec::new();
        for path in sent.paths() {
            let (theirs, ours_back) = (sent.get(path).unwrap(), back.get(path).unwrap());
            match path {
                "run.json" => assert_eq!(as_floats(serde_json::from_slice(ours_back).unwrap()), as_floats(serde_json::from_slice(theirs).unwrap())),
                // The frames of the store are numbered again; the pictures are compared below.
                "spans.jsonl" => assert_eq!(json_lines(ours_back, "screenshots"), json_lines(theirs, "screenshots")),
                "values.jsonl" => assert_eq!(json_lines(ours_back, ""), json_lines(theirs, "")),
                "screenshots/run.axs" => {
                    assert_eq!(pictures(&back), pictures(&sent));
                    // No picture is encoded again: the frames are the ones that were sent.
                    let (stored, given) = (Store::open(theirs).unwrap(), Store::open(ours_back).unwrap());
                    let payloads = |store: &Store<'_>| (0..store.frames().len()).map(|index| store.payload(index).unwrap().to_vec()).collect::<Vec<Vec<u8>>>();
                    assert!(payloads(&given).iter().all(|payload| payloads(&stored).contains(payload)));
                    assert!(given.frames().len() <= stored.frames().len());
                }
                _ => {
                    assert!(ours_back == theirs, "{path} is not the same");
                    same_bytes.push(path);
                }
            }
        }
        let expected = ["artifacts/network.har", "artifacts/video-2.webm", "artifacts/video.webm", "flow.jsonl", "log.jsonl", "manifest.json", "testcase/assets/screenshots/definition.axs", "testcase/assets/screenshots/index.json", "testcase/layout.json", "testcase/manifest.json", "testcase/testcase.json"];
        assert_eq!(same_bytes, expected);
        let keys = |archive: &Archive| json_lines(archive.get("spans.jsonl").unwrap(), "")[0]["iteration"].clone();
        assert_eq!(keys(&back), json!([2.0, "2", "b"]));

        // The scores of a step of vision are metrics whose names may have a dot.
        let info = read(db, ours, run_id, &page(100, 0)).await.unwrap();
        let measured = info.spans.iter().find(|span| span.metrics.get("ttfb").is_some()).unwrap();
        assert_eq!(measured.metrics, json!({"ttfb": 12.5, "score": 0.92, "threshold": 0.8, "score.c1": 0.95}));

        // Each video has its address: the run lists them in their order, with their names.
        let listed: Vec<_> = info.artifacts.into_iter().filter(|listed| listed.kind == ArtifactKind::Video).map(|listed| (listed.number, listed.file_name, listed.start_offset_us)).collect();
        assert_eq!(listed, [(0, Some("video.webm".to_owned()), Some(1_500_000)), (1, Some("video-2.webm".to_owned()), Some(4_250_000))]);
        let video = ArtifactPath { run_id, kind: ArtifactKind::Video };
        assert!(body(artifact(db, ours, &video, 1, &HeaderMap::new()).await.unwrap()).await == second);
        assert_eq!(refused(artifact(db, ours, &video, 2, &HeaderMap::new()).await), (StatusCode::NOT_FOUND, "not_found"));

        // A run stored before the whole report was kept: its log says so and has the lines of
        // the console, and the name is the one of the test case on the server.
        db.execute_raw(statement("UPDATE alpha.runs SET testcase_name = NULL, report_trigger = NULL, browser_headless = NULL WHERE id = $1", [run_id.into()])).await.unwrap();
        db.execute_raw(statement("UPDATE alpha.run_spans SET text_keys = NULL WHERE run_id = $1", [run_id.into()])).await.unwrap();
        db.execute_raw(statement("DELETE FROM alpha.run_artifacts WHERE run_id = $1 AND kind = 'log'", [run_id.into()])).await.unwrap();
        let (file_name, bytes) = report_of(db, ours, run_id).await.unwrap();
        assert!(file_name.starts_with("Portal_login_"), "{file_name}");
        let old = read_report(&bytes, &Limits::default()).unwrap();
        assert_eq!((old.run.testcase_name.as_str(), old.run.trigger, old.run.browser.map(|browser| browser.headless)), ("Portal login", crate::alpha::ingest::report::ReportTrigger::Manual, Some(true)));
        let log = json_lines(Archive::read(&bytes, &Limits::default()).unwrap().get("log.jsonl").unwrap(), "");
        assert_eq!((log.len(), log[0]["level"].as_str(), log[1]["message"].as_str()), (2, Some("warning"), Some("Failed to load resource")));
        assert!(log[0]["message"].as_str().unwrap().contains("only the lines of the browser console"));
        // Its loop keys are read as before: a text of digits is a number.
        assert_eq!(keys(&Archive::read(&bytes, &Limits::default()).unwrap()), json!([2.0, 2.0, "b"]));

        // A run without a report, a run of another tenant, a run that does not exist.
        let revision_id = runs::find(db, ours, run_id).await.unwrap().unwrap().revision_id;
        let failed = Failed { testcase_id, revision_id, hostname: "server-host", started_at: now, duration_us: 0, code: "runner_lost", message: "lost", arguments: &Map::new() };
        let without = store_failed(db, &origin(ours), &failed).await.unwrap();
        assert_eq!(refused(report_of(db, ours, without).await), (StatusCode::CONFLICT, "report_missing"));
        assert_eq!(refused(report_of(db, others, run_id).await), (StatusCode::NOT_FOUND, "not_found"));
        assert_eq!(refused(report_of(db, ours, Uuid::new_v4()).await), (StatusCode::NOT_FOUND, "not_found"));
        database.drop().await;
    }
}
