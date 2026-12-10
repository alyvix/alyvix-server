// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Tags, timeperiods and tenant settings.

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::routing::get;
use serde::Deserialize;

use super::admin::apply_settings_update;
use super::extract::{CreateJson, Read, RequireAdmin, TagsRead, Tenant, ValidJson, ValidPath, Write};
use crate::error::AppResult;
use crate::schemas::admin::{SettingsUpdate, TenantSettings};
use crate::schemas::catalog::{TagCreate, TagList, TagUpdate, TimeperiodBody, TimeperiodList};
use crate::schemas::common::{DeleteResult, Success, SuccessId, Unauthorized};
use crate::services::{admin, catalog as service};
use crate::state::AppState;

#[derive(Deserialize)]
pub struct TagPath {
    tag_id: i32,
}

#[derive(Deserialize)]
pub struct TimeperiodPath {
    timeperiod_id: i32,
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/{tenant_name}/tags", get(list_tags).post(create_tag))
        .route(
            "/{tenant_name}/tags/{tag_id}",
            get(read_tag).put(update_tag).delete(delete_tag),
        )
        .route("/{tenant_name}/timeperiods", get(list_timeperiods).post(create_timeperiod))
        .route(
            "/{tenant_name}/timeperiods/{timeperiod_id}",
            get(read_timeperiod).put(update_timeperiod).delete(delete_timeperiod),
        )
        .route("/{tenant_name}/settings", get(tenant_settings).put(update_settings))
}

#[utoipa::path(
    get, path = "/{tenant_name}/tags", tag = "tags", summary = "List the tags",
    params(("tenant_name" = String, Path)),
    responses((status = 200, body = TagList), (status = 401, body = Unauthorized))
)]
pub async fn list_tags(scope: Tenant<TagsRead>, State(state): State<AppState>) -> AppResult<Json<TagList>> {
    let tags = service::list_tags(&state.db, &scope.tenant, None).await?;
    Ok(Json(TagList { tags }))
}

#[utoipa::path(
    get, path = "/{tenant_name}/tags/{tag_id}", tag = "tags", summary = "Read a tag",
    params(("tenant_name" = String, Path), ("tag_id" = i32, Path)),
    responses((status = 200, body = TagList), (status = 401, body = Unauthorized))
)]
pub async fn read_tag(
    scope: Tenant<TagsRead>,
    ValidPath(path): ValidPath<TagPath>,
    State(state): State<AppState>,
) -> AppResult<Json<TagList>> {
    let tags = service::list_tags(&state.db, &scope.tenant, Some(path.tag_id)).await?;
    Ok(Json(TagList { tags }))
}

#[utoipa::path(
    post, path = "/{tenant_name}/tags", tag = "tags", summary = "Create a tag (name: 1-32 of [a-zA-Z0-9_-])",
    params(("tenant_name" = String, Path)), request_body = TagCreate,
    responses((status = 200, body = SuccessId), (status = 401, body = Unauthorized))
)]
pub async fn create_tag(
    scope: Tenant<Write>,
    State(state): State<AppState>,
    CreateJson(payload): CreateJson<TagCreate>,
) -> AppResult<Json<SuccessId>> {
    let tag_id = service::create_tag(&state.db, &scope.tenant, payload).await?;
    Ok(Json(SuccessId::new(tag_id)))
}

#[utoipa::path(
    put, path = "/{tenant_name}/tags/{tag_id}", tag = "tags", summary = "Update a tag",
    params(("tenant_name" = String, Path), ("tag_id" = i32, Path)), request_body = TagUpdate,
    responses((status = 200, body = Success), (status = 401, body = Unauthorized))
)]
pub async fn update_tag(
    scope: Tenant<Write>,
    ValidPath(path): ValidPath<TagPath>,
    State(state): State<AppState>,
    ValidJson(payload): ValidJson<TagUpdate>,
) -> AppResult<Json<Success>> {
    service::update_tag(&state.db, &scope.tenant, path.tag_id, payload).await?;
    Ok(Json(Success::ok()))
}

#[utoipa::path(
    delete, path = "/{tenant_name}/tags/{tag_id}", tag = "tags", summary = "Delete a tag",
    params(("tenant_name" = String, Path), ("tag_id" = i32, Path)),
    responses((status = 200, body = DeleteResult), (status = 401, body = Unauthorized))
)]
pub async fn delete_tag(
    scope: Tenant<Write>,
    ValidPath(path): ValidPath<TagPath>,
    State(state): State<AppState>,
) -> AppResult<Json<DeleteResult>> {
    let deleted = service::delete_tag(&state.db, &scope.tenant, path.tag_id).await?;
    Ok(Json(DeleteResult::new(deleted)))
}

#[utoipa::path(
    get, path = "/{tenant_name}/timeperiods", tag = "timeperiods", summary = "List the timeperiods",
    params(("tenant_name" = String, Path)),
    responses((status = 200, body = TimeperiodList), (status = 401, body = Unauthorized))
)]
pub async fn list_timeperiods(scope: Tenant<Read>, State(state): State<AppState>) -> AppResult<Json<TimeperiodList>> {
    let timeperiods = service::list_timeperiods(&state.db, &scope.tenant, None).await?;
    Ok(Json(TimeperiodList { timeperiods }))
}

#[utoipa::path(
    get, path = "/{tenant_name}/timeperiods/{timeperiod_id}", tag = "timeperiods", summary = "Read a timeperiod",
    params(("tenant_name" = String, Path), ("timeperiod_id" = i32, Path)),
    responses((status = 200, body = TimeperiodList), (status = 401, body = Unauthorized))
)]
pub async fn read_timeperiod(
    scope: Tenant<Read>,
    ValidPath(path): ValidPath<TimeperiodPath>,
    State(state): State<AppState>,
) -> AppResult<Json<TimeperiodList>> {
    let timeperiods = service::list_timeperiods(&state.db, &scope.tenant, Some(path.timeperiod_id)).await?;
    Ok(Json(TimeperiodList { timeperiods }))
}

#[utoipa::path(
    post, path = "/{tenant_name}/timeperiods", tag = "timeperiods", summary = "Create a timeperiod",
    params(("tenant_name" = String, Path)), request_body = TimeperiodBody,
    responses((status = 200, body = SuccessId), (status = 401, body = Unauthorized))
)]
pub async fn create_timeperiod(
    scope: Tenant<Write>,
    State(state): State<AppState>,
    ValidJson(payload): ValidJson<TimeperiodBody>,
) -> AppResult<Json<SuccessId>> {
    let timeperiod_id = service::create_timeperiod(&state.db, &scope.tenant, payload).await?;
    Ok(Json(SuccessId::new(timeperiod_id)))
}

#[utoipa::path(
    put, path = "/{tenant_name}/timeperiods/{timeperiod_id}", tag = "timeperiods", summary = "Update a timeperiod",
    params(("tenant_name" = String, Path), ("timeperiod_id" = i32, Path)), request_body = TimeperiodBody,
    responses((status = 200, body = Success), (status = 401, body = Unauthorized))
)]
pub async fn update_timeperiod(
    scope: Tenant<Write>,
    ValidPath(path): ValidPath<TimeperiodPath>,
    State(state): State<AppState>,
    ValidJson(payload): ValidJson<TimeperiodBody>,
) -> AppResult<Json<Success>> {
    service::update_timeperiod(&state.db, &scope.tenant, path.timeperiod_id, payload).await?;
    Ok(Json(Success::ok()))
}

#[utoipa::path(
    delete, path = "/{tenant_name}/timeperiods/{timeperiod_id}", tag = "timeperiods",
    summary = "Delete a timeperiod",
    params(("tenant_name" = String, Path), ("timeperiod_id" = i32, Path)),
    responses((status = 200, body = DeleteResult), (status = 401, body = Unauthorized))
)]
pub async fn delete_timeperiod(
    scope: Tenant<Write>,
    ValidPath(path): ValidPath<TimeperiodPath>,
    State(state): State<AppState>,
) -> AppResult<Json<DeleteResult>> {
    let deleted = service::delete_timeperiod(&state.db, &scope.tenant, path.timeperiod_id).await?;
    Ok(Json(DeleteResult::new(deleted)))
}

#[utoipa::path(
    get, path = "/{tenant_name}/settings", tag = "settings", summary = "Settings of the tenant",
    params(("tenant_name" = String, Path)),
    responses((status = 200, body = TenantSettings), (status = 401, body = Unauthorized))
)]
pub async fn tenant_settings(scope: Tenant<Read>, State(state): State<AppState>) -> AppResult<Json<TenantSettings>> {
    Ok(Json(admin::tenant_settings(&state.db, &scope.tenant).await?))
}

#[utoipa::path(
    put, path = "/{tenant_name}/settings", tag = "settings", summary = "Update the global settings (admin)",
    operation_id = "update_settings_of_tenant",
    params(("tenant_name" = String, Path)), request_body = SettingsUpdate,
    responses((status = 200, body = Success), (status = 401, body = Unauthorized))
)]
pub async fn update_settings(
    _: RequireAdmin,
    State(state): State<AppState>,
    ValidJson(payload): ValidJson<SettingsUpdate>,
) -> AppResult<Json<Success>> {
    apply_settings_update(&state, payload).await
}
