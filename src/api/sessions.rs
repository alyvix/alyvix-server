// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/{tenant_name}/sessions`.

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::routing::get;
use serde::Deserialize;
use serde_json::{Map, Value};

use super::extract::{AdminTenant, Caller, CreateJson, Read, SessionUpdate, Tenant, ValidJson, ValidPath, ValidQuery};
use crate::error::AppResult;
use crate::schemas::common::{Success, SuccessId, Unauthorized};
use crate::schemas::sessions::{ScreenshotQuery, SessionCreate, SessionList, SessionUpdate as SessionUpdateBody};
use crate::services::agents as service;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct SessionPath {
    session_id: i32,
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/{tenant_name}/sessions", get(list_sessions).post(create_session))
        .route(
            "/{tenant_name}/sessions/{session_id}",
            get(read_session).put(update_session).delete(delete_session),
        )
}

pub fn screenshot_router() -> Router<AppState> {
    Router::new().route("/{tenant_name}/sessions/{session_id}/screenshot-grab", get(screenshot_grab))
}

#[utoipa::path(
    get, path = "/{tenant_name}/sessions", tag = "sessions", summary = "List the sessions of a tenant",
    params(("tenant_name" = String, Path)),
    responses((status = 200, body = SessionList), (status = 401, body = Unauthorized))
)]
pub async fn list_sessions(scope: Tenant<Read>, State(state): State<AppState>) -> AppResult<Json<SessionList>> {
    let sessions = service::list_for_tenant(&state.db, &scope.tenant, None).await?;
    Ok(Json(SessionList { sessions }))
}

#[utoipa::path(
    get, path = "/{tenant_name}/sessions/{session_id}", tag = "sessions", summary = "Read a session",
    params(("tenant_name" = String, Path), ("session_id" = i32, Path)),
    responses((status = 200, body = SessionList), (status = 401, body = Unauthorized))
)]
pub async fn read_session(
    scope: Tenant<Read>,
    ValidPath(path): ValidPath<SessionPath>,
    State(state): State<AppState>,
) -> AppResult<Json<SessionList>> {
    let sessions = service::list_for_tenant(&state.db, &scope.tenant, Some(path.session_id)).await?;
    Ok(Json(SessionList { sessions }))
}

#[utoipa::path(
    post, path = "/{tenant_name}/sessions", tag = "sessions", summary = "Create a session (admin)",
    params(("tenant_name" = String, Path)), request_body = SessionCreate,
    responses((status = 200, body = SuccessId), (status = 401, body = Unauthorized))
)]
pub async fn create_session(
    AdminTenant(tenant): AdminTenant,
    State(state): State<AppState>,
    CreateJson(payload): CreateJson<SessionCreate>,
) -> AppResult<Json<SuccessId>> {
    let session_id = service::create(&state.db, &state.orchestrator, &tenant, payload, state.settings.agents.allow_administrators).await?;
    Ok(Json(SuccessId::new(session_id)))
}

#[utoipa::path(
    delete, path = "/{tenant_name}/sessions/{session_id}", tag = "sessions", summary = "Delete a session (admin)",
    params(("tenant_name" = String, Path), ("session_id" = i32, Path)),
    responses((status = 200, body = Success), (status = 401, body = Unauthorized))
)]
pub async fn delete_session(
    AdminTenant(tenant): AdminTenant,
    ValidPath(path): ValidPath<SessionPath>,
    State(state): State<AppState>,
) -> AppResult<Json<Success>> {
    service::delete(&state.db, &state.orchestrator, &tenant, path.session_id).await?;
    Ok(Json(Success::ok()))
}

#[utoipa::path(
    put, path = "/{tenant_name}/sessions/{session_id}", tag = "sessions",
    summary = "Update a session, its test cases or its control",
    params(("tenant_name" = String, Path), ("session_id" = i32, Path)), request_body = SessionUpdateBody,
    responses((status = 200, body = Success), (status = 401, body = Unauthorized))
)]
pub async fn update_session(
    scope: Tenant<SessionUpdate>,
    Caller(principal): Caller,
    ValidPath(path): ValidPath<SessionPath>,
    State(state): State<AppState>,
    ValidJson(payload): ValidJson<SessionUpdateBody>,
) -> AppResult<Json<Success>> {
    service::update(
        &state.db,
        &state.orchestrator,
        &state.agents,
        &scope.tenant,
        path.session_id,
        payload,
        &principal,
    )
    .await?;
    Ok(Json(Success::ok()))
}

#[utoipa::path(
    get, path = "/{tenant_name}/sessions/{session_id}/screenshot-grab", tag = "screenshot-grab",
    summary = "Capture a screenshot of the session desktop",
    params(("tenant_name" = String, Path), ("session_id" = i32, Path), ScreenshotQuery),
    responses(
        (status = 200, description = "The base64 image and its size", body = Object),
        (status = 401, body = Unauthorized)
    )
)]
pub async fn screenshot_grab(
    scope: Tenant<Read>,
    ValidPath(path): ValidPath<SessionPath>,
    ValidQuery(query): ValidQuery<ScreenshotQuery>,
    State(state): State<AppState>,
) -> AppResult<Json<Map<String, Value>>> {
    let params = [
        ("width", query.width),
        ("height", query.height),
        ("quality", query.quality),
        ("format", query.format.to_lowercase()),
        ("autocontouring", query.autocontouring.to_lowercase()),
    ];
    let result = service::screenshot(&state.db, &state.agents, &scope.tenant, path.session_id, &params).await?;
    Ok(Json(result))
}
