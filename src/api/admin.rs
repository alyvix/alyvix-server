// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/super-admin`: endpoints reserved to the admin role.

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use serde::Deserialize;
use serde_json::json;

use super::extract::{CreateJson, RequireAdmin, ValidJson, ValidPath, ValidQuery};
use crate::alpha;
use crate::error::{AppError, AppResult, legacy_error_body};
use crate::schemas::admin::{
    GlobalSettings, LicenseRequest, LicenseStatus, LicenseUpload, LogCreate, LogOut, LogQuery, NatsInfluxCreate,
    NatsInfluxList, NatsInfluxUpdate, OtelCreate, OtelList, OtelUpdate, SettingsUpdate,
};
use crate::schemas::catalog::{TenantCreate, TenantUpdate};
use crate::schemas::common::{DeleteResult, LegacyError, Success, SuccessId, Unauthorized};
use crate::schemas::sessions::SessionList;
use crate::services::{admin as service, agents, catalog};
use crate::state::AppState;

const TENANT_KEPT: &str = "The tenant has test cases, runs or runners of the new test cases, which keep it: it cannot be deleted.";

#[derive(Deserialize)]
pub struct TenantPath {
    tenant_id: i32,
}

#[derive(Deserialize)]
pub struct SessionPath {
    session_id: i32,
}

#[derive(Deserialize)]
pub struct RowPath {
    row_id: i32,
}

/// Settings, tenants, license, NATS/InfluxDB channels and log.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/super-admin/settings", get(global_settings).put(update_settings))
        .route("/super-admin/tenants", get(list_tenants).post(create_tenant))
        .route(
            "/super-admin/tenants/{tenant_id}",
            get(read_tenant).put(update_tenant).delete(delete_tenant),
        )
        .route("/super-admin/license", get(license_request).post(upload_license))
        .route("/super-admin/license_status", get(license_status))
        .route("/super-admin/nats-influxdb", get(list_nats).post(create_nats))
        .route(
            "/super-admin/nats-influxdb/{row_id}",
            get(read_nats).put(update_nats).delete(delete_nats),
        )
        .route("/super-admin/log", get(read_log).post(write_log))
}

pub fn otel_router() -> Router<AppState> {
    Router::new()
        .route("/super-admin/otel", get(list_otel).post(create_otel))
        .route(
            "/super-admin/otel/{row_id}",
            get(read_otel).put(update_otel).delete(delete_otel),
        )
}

pub fn sessions_with_password_router() -> Router<AppState> {
    Router::new()
        .route("/super-admin/sessions", get(sessions_with_password))
        .route("/super-admin/sessions/{session_id}", get(session_with_password))
}

pub async fn apply_settings_update(state: &AppState, payload: SettingsUpdate) -> AppResult<Json<Success>> {
    if service::update_settings(&state.db, &state.orchestrator, payload).await? {
        state.orchestrator.retention_changed().await?;
    }
    Ok(Json(Success::ok()))
}

// --- settings -----------------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/super-admin/settings", tag = "settings", summary = "Global settings",
    responses((status = 200, body = GlobalSettings), (status = 401, body = Unauthorized))
)]
pub async fn global_settings(_: RequireAdmin, State(state): State<AppState>) -> AppResult<Json<GlobalSettings>> {
    Ok(Json(service::global_settings(&state.db, &state.orchestrator).await?))
}

#[utoipa::path(
    put, path = "/super-admin/settings", tag = "settings", summary = "Update the global settings",
    request_body = SettingsUpdate,
    responses((status = 200, body = Success), (status = 401, body = Unauthorized))
)]
pub async fn update_settings(
    _: RequireAdmin,
    State(state): State<AppState>,
    ValidJson(payload): ValidJson<SettingsUpdate>,
) -> AppResult<Json<Success>> {
    apply_settings_update(&state, payload).await
}

// --- tenants ------------------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/super-admin/tenants", tag = "tenants", summary = "List the tenants",
    responses((status = 200, body = Vec<crate::entities::tenants::Model>), (status = 401, body = Unauthorized))
)]
pub async fn list_tenants(
    _: RequireAdmin,
    State(state): State<AppState>,
) -> AppResult<Json<Vec<crate::entities::tenants::Model>>> {
    Ok(Json(catalog::list_tenants(&state.db, None).await?))
}

#[utoipa::path(
    get, path = "/super-admin/tenants/{tenant_id}", tag = "tenants", summary = "Read a tenant",
    params(("tenant_id" = i32, Path)),
    responses((status = 200, body = Vec<crate::entities::tenants::Model>), (status = 401, body = Unauthorized))
)]
pub async fn read_tenant(
    _: RequireAdmin,
    ValidPath(path): ValidPath<TenantPath>,
    State(state): State<AppState>,
) -> AppResult<Json<Vec<crate::entities::tenants::Model>>> {
    Ok(Json(catalog::list_tenants(&state.db, Some(path.tenant_id)).await?))
}

#[utoipa::path(
    post, path = "/super-admin/tenants", tag = "tenants", summary = "Create a tenant and its folder",
    request_body = TenantCreate,
    responses((status = 200, body = SuccessId), (status = 401, body = Unauthorized))
)]
pub async fn create_tenant(
    _: RequireAdmin,
    State(state): State<AppState>,
    CreateJson(payload): CreateJson<TenantCreate>,
) -> AppResult<Json<SuccessId>> {
    let tenant_id = catalog::create_tenant(&state.db, payload).await?;
    // The orchestrator creates and protects the tenant folder.
    state.orchestrator.agents_changed(None).await;
    Ok(Json(SuccessId::new(tenant_id)))
}

#[utoipa::path(
    put, path = "/super-admin/tenants/{tenant_id}", tag = "tenants", summary = "Update a tenant",
    params(("tenant_id" = i32, Path)), request_body = TenantUpdate,
    responses((status = 200, body = Success), (status = 401, body = Unauthorized))
)]
pub async fn update_tenant(
    _: RequireAdmin,
    ValidPath(path): ValidPath<TenantPath>,
    State(state): State<AppState>,
    ValidJson(payload): ValidJson<TenantUpdate>,
) -> AppResult<Json<Success>> {
    catalog::update_tenant(&state.db, path.tenant_id, payload).await?;
    // A renamed tenant gets its folder renamed.
    state.orchestrator.agents_changed(None).await;
    Ok(Json(Success::ok()))
}

#[utoipa::path(
    delete, path = "/super-admin/tenants/{tenant_id}", tag = "tenants", summary = "Delete a tenant",
    params(("tenant_id" = i32, Path)),
    responses(
        (status = 200, body = DeleteResult),
        (status = 401, body = Unauthorized),
        (status = 409, description = "The tenant has test cases, runs or runners of the new test cases", body = LegacyError)
    )
)]
pub async fn delete_tenant(
    _: RequireAdmin,
    ValidPath(path): ValidPath<TenantPath>,
    State(state): State<AppState>,
) -> AppResult<Json<DeleteResult>> {
    // Checked before the folder goes: the delete of the row would fail after it.
    if alpha::db::keeps_tenant(&state.db, path.tenant_id).await? {
        let mut body = legacy_error_body("Conflict", StatusCode::CONFLICT.as_u16());
        body["message"] = json!(TENANT_KEPT);
        return Err(AppError::api(StatusCode::CONFLICT, body));
    }
    // The folder goes first: the orchestrator finds it through the tenant row.
    state.orchestrator.delete_tenant_folder(path.tenant_id).await?;
    let deleted = catalog::delete_tenant(&state.db, path.tenant_id).await?;
    state.orchestrator.agents_changed(None).await;
    Ok(Json(DeleteResult::new(deleted)))
}

// --- sessions with password ---------------------------------------------------------------------

#[utoipa::path(
    get, path = "/super-admin/sessions", tag = "sessions-password", summary = "Sessions with password",
    responses((status = 200, body = SessionList), (status = 401, body = Unauthorized))
)]
pub async fn sessions_with_password(_: RequireAdmin, State(state): State<AppState>) -> AppResult<Json<SessionList>> {
    let sessions = agents::list_with_password(&state.db, &state.orchestrator, None).await?;
    Ok(Json(SessionList { sessions }))
}

#[utoipa::path(
    get, path = "/super-admin/sessions/{session_id}", tag = "sessions-password",
    summary = "Session with password",
    params(("session_id" = i32, Path)),
    responses((status = 200, body = SessionList), (status = 401, body = Unauthorized))
)]
pub async fn session_with_password(
    _: RequireAdmin,
    ValidPath(path): ValidPath<SessionPath>,
    State(state): State<AppState>,
) -> AppResult<Json<SessionList>> {
    let sessions = agents::list_with_password(&state.db, &state.orchestrator, Some(path.session_id)).await?;
    Ok(Json(SessionList { sessions }))
}

// --- license ------------------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/super-admin/license", tag = "license", summary = "Generate the license request",
    responses((status = 200, body = LicenseRequest), (status = 401, body = Unauthorized))
)]
pub async fn license_request(_: RequireAdmin, State(state): State<AppState>) -> AppResult<Json<LicenseRequest>> {
    let license_request = state.orchestrator.license_request().await?;
    Ok(Json(LicenseRequest { license_request }))
}

#[utoipa::path(
    post, path = "/super-admin/license", tag = "license", summary = "Upload and activate a license",
    request_body = LicenseUpload,
    responses((status = 200, body = Success), (status = 401, body = Unauthorized))
)]
pub async fn upload_license(
    _: RequireAdmin,
    State(state): State<AppState>,
    ValidJson(payload): ValidJson<LicenseUpload>,
) -> AppResult<Json<Success>> {
    if !state.orchestrator.upload_license(payload.license).await? {
        return Err(AppError::api(
            StatusCode::INTERNAL_SERVER_ERROR,
            legacy_error_body("InvalidLicense", 500),
        ));
    }
    Ok(Json(Success::ok()))
}

#[utoipa::path(
    get, path = "/super-admin/license_status", tag = "license_status", summary = "License status",
    responses((status = 200, body = LicenseStatus), (status = 401, body = Unauthorized))
)]
pub async fn license_status(_: RequireAdmin, State(state): State<AppState>) -> AppResult<Json<LicenseStatus>> {
    let status = state.orchestrator.license_status().await?;
    Ok(Json(LicenseStatus {
        service_status: status.service_status,
        license_instance_code: status.license_instance_code,
        server_instance_code: status.server_instance_code,
        subscription_plan: status.subscription_plan,
        expiration_date: status.expiration_date,
        licensed_sessions: status.licensed_sessions,
    }))
}

// --- NATS / InfluxDB ----------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/super-admin/nats-influxdb", tag = "nats-influxdb", summary = "List the channels",
    responses((status = 200, body = NatsInfluxList), (status = 401, body = Unauthorized))
)]
pub async fn list_nats(_: RequireAdmin, State(state): State<AppState>) -> AppResult<Json<NatsInfluxList>> {
    let nats_influxdb = service::list_nats(&state.db, None).await?;
    Ok(Json(NatsInfluxList { nats_influxdb }))
}

#[utoipa::path(
    get, path = "/super-admin/nats-influxdb/{row_id}", tag = "nats-influxdb", summary = "Read a channel",
    params(("row_id" = i32, Path)),
    responses((status = 200, body = NatsInfluxList), (status = 401, body = Unauthorized))
)]
pub async fn read_nats(
    _: RequireAdmin,
    ValidPath(path): ValidPath<RowPath>,
    State(state): State<AppState>,
) -> AppResult<Json<NatsInfluxList>> {
    let nats_influxdb = service::list_nats(&state.db, Some(path.row_id)).await?;
    Ok(Json(NatsInfluxList { nats_influxdb }))
}

#[utoipa::path(
    post, path = "/super-admin/nats-influxdb", tag = "nats-influxdb", summary = "Create a channel",
    request_body = NatsInfluxCreate,
    responses((status = 200, body = SuccessId), (status = 401, body = Unauthorized))
)]
pub async fn create_nats(
    _: RequireAdmin,
    State(state): State<AppState>,
    CreateJson(payload): CreateJson<NatsInfluxCreate>,
) -> AppResult<Json<SuccessId>> {
    let row_id = service::create_nats(&state.db, &state.orchestrator, payload).await?;
    Ok(Json(SuccessId::new(row_id)))
}

#[utoipa::path(
    put, path = "/super-admin/nats-influxdb/{row_id}", tag = "nats-influxdb", summary = "Update a channel",
    params(("row_id" = i32, Path)), request_body = NatsInfluxUpdate,
    responses((status = 200, body = SuccessId), (status = 401, body = Unauthorized))
)]
pub async fn update_nats(
    _: RequireAdmin,
    ValidPath(path): ValidPath<RowPath>,
    State(state): State<AppState>,
    ValidJson(payload): ValidJson<NatsInfluxUpdate>,
) -> AppResult<Json<SuccessId>> {
    let row_id = service::update_nats(&state.db, &state.orchestrator, path.row_id, payload).await?;
    Ok(Json(SuccessId::new(row_id)))
}

#[utoipa::path(
    delete, path = "/super-admin/nats-influxdb/{row_id}", tag = "nats-influxdb", summary = "Delete a channel",
    params(("row_id" = i32, Path)),
    responses((status = 200, body = DeleteResult), (status = 401, body = Unauthorized))
)]
pub async fn delete_nats(
    _: RequireAdmin,
    ValidPath(path): ValidPath<RowPath>,
    State(state): State<AppState>,
) -> AppResult<Json<DeleteResult>> {
    let deleted = service::delete_nats(&state.db, &state.orchestrator, path.row_id).await?;
    Ok(Json(DeleteResult::new(deleted)))
}

// --- OpenTelemetry ------------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/super-admin/otel", tag = "otel", summary = "List the OpenTelemetry channels",
    responses((status = 200, body = OtelList), (status = 401, body = Unauthorized))
)]
pub async fn list_otel(_: RequireAdmin, State(state): State<AppState>) -> AppResult<Json<OtelList>> {
    let otel = service::list_otel(&state.db, &state.orchestrator, None).await?;
    Ok(Json(OtelList { otel }))
}

#[utoipa::path(
    get, path = "/super-admin/otel/{row_id}", tag = "otel", summary = "Read an OpenTelemetry channel",
    params(("row_id" = i32, Path)),
    responses((status = 200, body = OtelList), (status = 401, body = Unauthorized))
)]
pub async fn read_otel(
    _: RequireAdmin,
    ValidPath(path): ValidPath<RowPath>,
    State(state): State<AppState>,
) -> AppResult<Json<OtelList>> {
    let otel = service::list_otel(&state.db, &state.orchestrator, Some(path.row_id)).await?;
    Ok(Json(OtelList { otel }))
}

#[utoipa::path(
    post, path = "/super-admin/otel", tag = "otel", summary = "Create an OpenTelemetry channel",
    request_body = OtelCreate,
    responses((status = 200, body = SuccessId), (status = 401, body = Unauthorized))
)]
pub async fn create_otel(
    _: RequireAdmin,
    State(state): State<AppState>,
    CreateJson(payload): CreateJson<OtelCreate>,
) -> AppResult<Json<SuccessId>> {
    let row_id = service::create_otel(&state.db, &state.orchestrator, payload).await?;
    Ok(Json(SuccessId::new(row_id)))
}

#[utoipa::path(
    put, path = "/super-admin/otel/{row_id}", tag = "otel", summary = "Update an OpenTelemetry channel",
    params(("row_id" = i32, Path)), request_body = OtelUpdate,
    responses((status = 200, body = SuccessId), (status = 401, body = Unauthorized))
)]
pub async fn update_otel(
    _: RequireAdmin,
    ValidPath(path): ValidPath<RowPath>,
    State(state): State<AppState>,
    ValidJson(payload): ValidJson<OtelUpdate>,
) -> AppResult<Json<SuccessId>> {
    let row_id = service::update_otel(&state.db, &state.orchestrator, path.row_id, payload).await?;
    Ok(Json(SuccessId::new(row_id)))
}

#[utoipa::path(
    delete, path = "/super-admin/otel/{row_id}", tag = "otel", summary = "Delete an OpenTelemetry channel",
    params(("row_id" = i32, Path)),
    responses((status = 200, body = DeleteResult), (status = 401, body = Unauthorized))
)]
pub async fn delete_otel(
    _: RequireAdmin,
    ValidPath(path): ValidPath<RowPath>,
    State(state): State<AppState>,
) -> AppResult<Json<DeleteResult>> {
    let deleted = service::delete_otel(&state.db, &state.orchestrator, path.row_id).await?;
    Ok(Json(DeleteResult::new(deleted)))
}

// --- log ----------------------------------------------------------------------------------------

#[utoipa::path(
    get, path = "/super-admin/log", tag = "log", summary = "Server logs of a date range",
    params(LogQuery),
    responses((status = 200, body = Vec<LogOut>), (status = 401, body = Unauthorized))
)]
pub async fn read_log(
    _: RequireAdmin,
    ValidQuery(query): ValidQuery<LogQuery>,
    State(state): State<AppState>,
) -> AppResult<Json<Vec<LogOut>>> {
    let rows = service::logs_in_range(&state.db, query.log_from.as_deref(), query.log_to.as_deref()).await?;
    Ok(Json(rows))
}

#[utoipa::path(
    post, path = "/super-admin/log", tag = "log", summary = "Write a log row",
    request_body = LogCreate,
    responses((status = 200, body = Success), (status = 401, body = Unauthorized))
)]
pub async fn write_log(
    _: RequireAdmin,
    State(state): State<AppState>,
    CreateJson(payload): CreateJson<LogCreate>,
) -> AppResult<Json<Success>> {
    service::add_log(&state.db, payload).await?;
    Ok(Json(Success::ok()))
}
