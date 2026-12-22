// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/super-admin/tenants/{tenant_id}/storage`: the storage quota of a tenant and what it uses,
//! for administrators only. And [`room`], which the routes that store something for a tenant ask
//! first: a tenant that uses all of its quota stores nothing more.

use axum::Json;
use axum::extract::State;
use sea_orm::{DatabaseConnection, EntityTrait};
use serde::Deserialize;

use super::error::{ApiError, ApiResult};
use crate::alpha::schemas::{ErrorBody, StorageBody, TenantStorage};
use crate::api::extract::{RequireAdmin, ValidJson, ValidPath};
use crate::entities::tenants;
use crate::repositories::storage::{self, STORAGE_FULL, effective_quota_mb};
use crate::state::AppState;

#[derive(Deserialize)]
pub struct TenantPath {
    tenant_id: i32,
}

/// Refuses a write of the tenant when it uses all of its storage quota.
pub(super) async fn room(state: &AppState, tenant_id: i32) -> ApiResult<()> {
    storage::room(&state.db, tenant_id, state.settings.server.tenant_storage_quota_mb).await?.map_err(|full| {
        ApiError::invalid(
            STORAGE_FULL,
            format!(
                "This tenant has no room left on the server ({}). The server removes its oldest runs to make room: try again in some minutes. If it happens again, an administrator of the server can raise the storage quota of the tenant.",
                full.numbers()
            ),
        )
    })
}

async fn read(db: &DatabaseConnection, tenant_id: i32, default_mb: u32) -> ApiResult<TenantStorage> {
    let tenant = tenants::Entity::find_by_id(tenant_id).one(db).await?.ok_or_else(ApiError::not_found)?;
    Ok(TenantStorage { quota_mb: tenant.storage_quota_mb, effective_quota_mb: effective_quota_mb(tenant.storage_quota_mb, default_mb), used_bytes: tenant.storage_used_bytes })
}

async fn write(db: &DatabaseConnection, tenant_id: i32, default_mb: u32, body: StorageBody) -> ApiResult<TenantStorage> {
    if !storage::set_quota(db, tenant_id, body.quota_mb.map(|quota| quota.get())).await? {
        return Err(ApiError::not_found());
    }
    read(db, tenant_id, default_mb).await
}

#[utoipa::path(
    get, path = "/super-admin/tenants/{tenant_id}/storage", tag = "storage", summary = "The storage quota of a tenant and what it uses",
    params(("tenant_id" = i32, Path)),
    responses((status = 200, body = TenantStorage), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody))
)]
pub async fn read_storage(_: RequireAdmin, ValidPath(path): ValidPath<TenantPath>, State(state): State<AppState>) -> ApiResult<Json<TenantStorage>> {
    Ok(Json(read(&state.db, path.tenant_id, state.settings.server.tenant_storage_quota_mb).await?))
}

#[utoipa::path(
    put, path = "/super-admin/tenants/{tenant_id}/storage", tag = "storage", summary = "Set the storage quota of a tenant",
    description = "A tenant that uses all of its quota cannot create test cases, save revisions, store files or upload runs (`storage_full`), its runs are stored as failed with `storage_full`, and the measures of its agents of Alyvix 4 are refused. Above 90 % of its quota the cleaner removes its oldest runs; its test cases and files are never removed.",
    params(("tenant_id" = i32, Path)),
    request_body = StorageBody,
    responses((status = 200, body = TenantStorage), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 422, body = ErrorBody))
)]
pub async fn replace_storage(_: RequireAdmin, ValidPath(path): ValidPath<TenantPath>, State(state): State<AppState>, ValidJson(body): ValidJson<StorageBody>) -> ApiResult<Json<TenantStorage>> {
    Ok(Json(write(&state.db, path.tenant_id, state.settings.server.tenant_storage_quota_mb, body).await?))
}
