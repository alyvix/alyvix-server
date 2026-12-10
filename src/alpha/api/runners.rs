// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/super-admin/runners`: the registry of the runners, for administrators only.
//!
//! The database is changed first. Then the orchestrator is told to close the open connections of
//! the runner, so a revoked runner stops at once and a changed one connects again with the new
//! values. When the orchestrator cannot be reached the change still holds, and the answer says so.

use anyhow::anyhow;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use sea_orm::{ConnectionTrait, EntityTrait, SqlErr};
use serde::Deserialize;

use super::error::{ApiError, ApiResult};
use crate::alpha::entities::runners::Model;
use crate::alpha::repositories::runners::{self, Change, NewRunner};
use crate::alpha::schemas::{EnrolmentToken, ErrorBody, RunnerChanged, RunnerCreate, RunnerCreated, RunnerListed, RunnerUpdate};
use crate::api::extract::{RequireAdmin, ValidJson, ValidPath};
use crate::entities::tenants;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct RunnerPath {
    runner_id: i64,
}

const REVOKED: &str = "The runner is revoked.";
const NOT_CLOSED: &str = "The change is stored, but the Alyvix Orchestrator could not be reached to close the open connections of the runner. Send the request again, or restart the Alyvix Orchestrator.";

fn revoked() -> ApiError {
    ApiError::conflict("runner_revoked", REVOKED)
}

/// A tenant id of a body must name a tenant; `None` is the shared pool.
pub(super) async fn check_tenant(db: &impl ConnectionTrait, tenant_id: Option<i32>) -> ApiResult<()> {
    let Some(id) = tenant_id else {
        return Ok(());
    };
    if tenants::Entity::find_by_id(id).one(db).await?.is_some() {
        return Ok(());
    }
    Err(ApiError::invalid("tenant_unknown", "No tenant has the id of tenant_id."))
}

/// The runner of the path, when it is not revoked.
async fn active(db: &impl ConnectionTrait, runner_id: i64) -> ApiResult<Model> {
    match runners::by_id(db, runner_id).await? {
        None => Err(ApiError::not_found()),
        Some(runner) if runner.revoked_at.is_some() => Err(revoked()),
        Some(runner) => Ok(runner),
    }
}

async fn create(db: &impl ConnectionTrait, body: RunnerCreate) -> ApiResult<RunnerCreated> {
    check_tenant(db, body.tenant_id).await?;
    let new = NewRunner { name: body.name.as_str(), tenant_id: body.tenant_id, location: body.location.as_str(), slots: body.slots.get(), created_by: None };
    let (runner, token) = runners::create(db, new).await.map_err(|error| match error.sql_err() {
        Some(SqlErr::UniqueConstraintViolation(_)) => ApiError::conflict("name_taken", "A runner with this name exists."),
        _ => error.into(),
    })?;
    let expires_at = runner.enrolment_expires_at.ok_or_else(|| anyhow!("the new runner {} has no enrolment expiry", runner.id))?;
    Ok(RunnerCreated { runner: runner.into(), enrolment: EnrolmentToken { token: token.expose().to_owned(), expires_at } })
}

async fn change(db: &impl ConnectionTrait, runner_id: i64, body: RunnerUpdate) -> ApiResult<Model> {
    active(db, runner_id).await?;
    check_tenant(db, body.tenant_id).await?;
    let change = Change { tenant_id: body.tenant_id, location: body.location.as_str(), slots: body.slots.get() };
    // Revoked in the meantime.
    runners::change(db, runner_id, change).await?.ok_or_else(revoked)
}

async fn enrolment_token(db: &impl ConnectionTrait, runner_id: i64) -> ApiResult<EnrolmentToken> {
    active(db, runner_id).await?;
    let (token, expires_at) = runners::new_enrolment_token(db, runner_id).await?.ok_or_else(revoked)?;
    Ok(EnrolmentToken { token: token.expose().to_owned(), expires_at })
}

/// A runner that was revoked before is revoked again without an error, so that a request whose
/// connections could not be closed can be sent again.
async fn revoke(db: &impl ConnectionTrait, runner_id: i64) -> ApiResult<Model> {
    runners::revoke(db, runner_id).await?;
    runners::by_id(db, runner_id).await?.ok_or_else(ApiError::not_found)
}

async fn close_connections(state: &AppState, runner: Model) -> RunnerChanged {
    let closed = state.orchestrator.disconnect_runner(runner.id).await;
    if let Err(error) = &closed {
        tracing::error!("The connections of the runner \"{}\" were not closed: {error:#}", runner.name);
    }
    RunnerChanged { runner: runner.into(), connections_closed: closed.is_ok(), warning: closed.is_err().then(|| NOT_CLOSED.to_owned()) }
}

#[utoipa::path(
    get, path = "/super-admin/runners", tag = "runners", summary = "List the runners, revoked ones too",
    responses((status = 200, body = Vec<RunnerListed>), (status = 401, body = ErrorBody))
)]
pub async fn list_runners(_: RequireAdmin, State(state): State<AppState>) -> ApiResult<Json<Vec<RunnerListed>>> {
    let registered = runners::list(&state.db).await?;
    let capacity = match state.orchestrator.alpha_capacity().await {
        Ok(capacity) => Some(capacity),
        Err(error) => {
            tracing::error!("The open connections of the runners are not known: {error:#}");
            None
        }
    };
    let listed = registered
        .into_iter()
        .map(|runner| {
            // The pool knows a runner by its name, which is unique in the registry.
            let open_connections = capacity.as_ref().map(|capacity| capacity.runners.iter().find(|connected| connected.name == runner.name).map_or(0, |connected| connected.free + connected.busy));
            RunnerListed { runner: runner.into(), open_connections }
        })
        .collect();
    Ok(Json(listed))
}

#[utoipa::path(
    post, path = "/super-admin/runners", tag = "runners", summary = "Create a runner and its one-time enrolment token",
    request_body = RunnerCreate,
    responses(
        (status = 201, body = RunnerCreated), (status = 401, body = ErrorBody),
        (status = 409, description = "A runner with this name exists", body = ErrorBody),
        (status = 422, description = "The body is not valid, or no tenant has the id", body = ErrorBody)
    )
)]
pub async fn create_runner(_: RequireAdmin, State(state): State<AppState>, ValidJson(body): ValidJson<RunnerCreate>) -> ApiResult<(StatusCode, Json<RunnerCreated>)> {
    Ok((StatusCode::CREATED, Json(create(&state.db, body).await?)))
}

#[utoipa::path(
    put, path = "/super-admin/runners/{runner_id}", tag = "runners", summary = "Change the tenant, the location and the slots of a runner",
    params(("runner_id" = i64, Path)),
    request_body = RunnerUpdate,
    responses(
        (status = 200, body = RunnerChanged), (status = 401, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "The runner is revoked", body = ErrorBody),
        (status = 422, description = "The body is not valid, or no tenant has the id", body = ErrorBody)
    )
)]
pub async fn update_runner(_: RequireAdmin, ValidPath(path): ValidPath<RunnerPath>, State(state): State<AppState>, ValidJson(body): ValidJson<RunnerUpdate>) -> ApiResult<Json<RunnerChanged>> {
    let runner = change(&state.db, path.runner_id, body).await?;
    Ok(Json(close_connections(&state, runner).await))
}

#[utoipa::path(
    post, path = "/super-admin/runners/{runner_id}/enrolment-token", tag = "runners", summary = "Make a new one-time enrolment token for a runner",
    params(("runner_id" = i64, Path)),
    responses(
        (status = 200, body = EnrolmentToken), (status = 401, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "The runner is revoked", body = ErrorBody)
    )
)]
pub async fn new_enrolment_token(_: RequireAdmin, ValidPath(path): ValidPath<RunnerPath>, State(state): State<AppState>) -> ApiResult<Json<EnrolmentToken>> {
    Ok(Json(enrolment_token(&state.db, path.runner_id).await?))
}

#[utoipa::path(
    delete, path = "/super-admin/runners/{runner_id}", tag = "runners", summary = "Revoke a runner and close its connections",
    params(("runner_id" = i64, Path)),
    responses((status = 200, body = RunnerChanged), (status = 401, body = ErrorBody), (status = 404, body = ErrorBody))
)]
pub async fn revoke_runner(_: RequireAdmin, ValidPath(path): ValidPath<RunnerPath>, State(state): State<AppState>) -> ApiResult<Json<RunnerChanged>> {
    let runner = revoke(&state.db, path.runner_id).await?;
    Ok(Json(close_connections(&state, runner).await))
}

#[cfg(test)]
mod tests {
    use sea_orm::{ActiveModelTrait, ActiveValue};
    use serde_json::{Value, json};

    use super::*;
    use crate::alpha::db::testing::TestDatabase;

    fn status<T>(result: ApiResult<T>) -> StatusCode {
        match result {
            Err(error) => error.status,
            Ok(_) => panic!("no error"),
        }
    }

    fn body<T: serde::de::DeserializeOwned>(value: Value) -> T {
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn the_registry_refuses_unknown_tenants_used_names_and_changes_of_revoked_runners() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let tenant = tenants::ActiveModel { name: ActiveValue::Set("ours".to_owned()), ..Default::default() }.insert(db).await.unwrap().id;

        let created = create(db, body(json!({"name": "rome-1", "tenant_id": tenant, "slots": 2}))).await.unwrap();
        assert_eq!((created.runner.tenant_id, created.runner.location.as_str(), created.runner.enrolled), (Some(tenant), "default", false));
        assert_eq!(created.enrolment.token.len(), 64);
        // The answer holds no hash; the token is in the enrolment part only.
        let shown = serde_json::to_value(&created.runner).unwrap();
        assert!(shown.get("enrolment_token_sha256").is_none() && !shown.to_string().contains(&created.enrolment.token));

        assert_eq!(status(create(db, body(json!({"name": "rome-1", "tenant_id": null, "slots": 1}))).await), StatusCode::CONFLICT);
        assert_eq!(status(create(db, body(json!({"name": "rome-2", "tenant_id": tenant + 1, "slots": 1}))).await), StatusCode::UNPROCESSABLE_ENTITY);

        let id = created.runner.id;
        let changed = change(db, id, body(json!({"tenant_id": null, "location": "rome", "slots": 3}))).await.unwrap();
        assert_eq!((changed.tenant_id, changed.location.as_str(), changed.slots), (None, "rome", 3));
        assert_eq!(status(change(db, id, body(json!({"tenant_id": tenant + 1, "location": "rome", "slots": 3}))).await), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(status(change(db, i64::MAX, body(json!({"tenant_id": null, "location": "rome", "slots": 3}))).await), StatusCode::NOT_FOUND);

        let token = enrolment_token(db, id).await.unwrap();
        assert!(token.token != created.enrolment.token && token.token.len() == 64);
        assert_eq!(status(enrolment_token(db, i64::MAX).await), StatusCode::NOT_FOUND);

        let revoked = revoke(db, id).await.unwrap();
        assert!(revoked.revoked_at.is_some());
        // Sent again, it changes nothing and is no error.
        assert_eq!(revoke(db, id).await.unwrap().revoked_at, revoked.revoked_at);
        assert_eq!(status(revoke(db, i64::MAX).await), StatusCode::NOT_FOUND);
        assert_eq!(status(enrolment_token(db, id).await), StatusCode::CONFLICT);
        assert_eq!(status(change(db, id, body(json!({"tenant_id": null, "location": "oslo", "slots": 1}))).await), StatusCode::CONFLICT);
        database.drop().await;
    }
}
