// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/{tenant_name}/parameters` and `/{tenant_name}/secrets`: the values that the runs of the new
//! test cases of a tenant get. Viewers read the parameters; editors write them and manage the
//! secrets.
//!
//! The secrets are in the secrets store, which only the orchestrator opens: these routes send them
//! there through its internal endpoint. A value is written only: no answer and no error gives it
//! back, and the body of a secret is never quoted.

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use serde::Deserialize;

use super::error::{ApiError, ApiResult};
use crate::alpha::repositories::parameters;
use crate::alpha::schemas::{ErrorBody, ParameterName, ParametersBody, ParametersInfo, SecretBody, SecretList};
use crate::alpha::tenant_secrets::COUNT_MAX;
use crate::api::extract::{Read, Tenant, ValidJson, ValidPath, Write};
use crate::internal_api::TenantSecret;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct SecretPath {
    name: ParameterName,
}

const SECRET_INVALID: &str = "The body must be {\"value\": \"...\"}, with a value of 1 to 8192 bytes.";

#[utoipa::path(
    get, path = "/{tenant_name}/parameters", tag = "parameters", summary = "The parameters of the tenant that are not secret",
    params(("tenant_name" = String, Path)),
    responses((status = 200, body = ParametersInfo), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody))
)]
pub async fn read_parameters(scope: Tenant<Read>, State(state): State<AppState>) -> ApiResult<Json<ParametersInfo>> {
    Ok(Json(ParametersInfo { parameters: parameters::of_tenant(&state.db, scope.tenant.id).await? }))
}

#[utoipa::path(
    put, path = "/{tenant_name}/parameters", tag = "parameters", summary = "Replace the parameters of the tenant that are not secret",
    params(("tenant_name" = String, Path)),
    request_body = ParametersBody,
    responses((status = 204), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 422, body = ErrorBody))
)]
pub async fn write_parameters(scope: Tenant<Write>, State(state): State<AppState>, ValidJson(body): ValidJson<ParametersBody>) -> ApiResult<StatusCode> {
    parameters::replace(&state.db, scope.tenant.id, body.parameters.into_inner()).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get, path = "/{tenant_name}/secrets", tag = "parameters", summary = "The names of the secrets of the tenant; never their values",
    params(("tenant_name" = String, Path)),
    responses((status = 200, body = SecretList), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody))
)]
pub async fn list_secrets(scope: Tenant<Write>, State(state): State<AppState>) -> ApiResult<Json<SecretList>> {
    Ok(Json(SecretList { names: state.orchestrator.tenant_secret_names(scope.tenant.id).await? }))
}

#[utoipa::path(
    put, path = "/{tenant_name}/secrets/{name}", tag = "parameters", summary = "Set the value of a secret of the tenant",
    params(("tenant_name" = String, Path), ("name" = String, Path)),
    request_body = SecretBody,
    responses(
        (status = 204), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody),
        (status = 422, description = "The name or the body is not valid, or the tenant has 100 secrets already (`too_many_secrets`)", body = ErrorBody)
    )
)]
pub async fn put_secret(scope: Tenant<Write>, ValidPath(path): ValidPath<SecretPath>, State(state): State<AppState>, bytes: Bytes) -> ApiResult<StatusCode> {
    let value = SecretBody::value(&bytes).ok_or_else(|| ApiError::invalid("invalid_request", SECRET_INVALID))?;
    let secret = TenantSecret { name: path.name.into_inner(), value };
    if state.orchestrator.put_tenant_secret(scope.tenant.id, &secret).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::invalid("too_many_secrets", format!("The tenant has {COUNT_MAX} secrets, the most it may have. Delete one that is not used, then try again.")))
    }
}

#[utoipa::path(
    delete, path = "/{tenant_name}/secrets/{name}", tag = "parameters", summary = "Delete a secret of the tenant",
    params(("tenant_name" = String, Path), ("name" = String, Path)),
    responses((status = 204), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 422, body = ErrorBody))
)]
pub async fn delete_secret(scope: Tenant<Write>, ValidPath(path): ValidPath<SecretPath>, State(state): State<AppState>) -> ApiResult<StatusCode> {
    if state.orchestrator.delete_tenant_secret(scope.tenant.id, &path.name.into_inner()).await? { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::not_found()) }
}
