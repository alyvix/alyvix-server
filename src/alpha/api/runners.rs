// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/super-admin/runners`: the registry of the runners, for administrators only.
//!
//! The runners are declared in `runners.json` of the server, which the orchestrator reads by
//! itself: the API lists them and revokes one, and creates or changes none. A revocation changes
//! the database first. Then the orchestrator is told to close the open connections of the runner,
//! so that it stops at once. When the orchestrator cannot be reached the revocation still holds,
//! and the answer says so.

use axum::Json;
use axum::extract::State;
use sea_orm::{ConnectionTrait, EntityTrait};
use serde::Deserialize;

use super::error::{ApiError, ApiResult};
use crate::alpha::entities::runners::Model;
use crate::alpha::repositories::runners;
use crate::alpha::schemas::{ErrorBody, RunnerChanged, RunnerListed};
use crate::api::extract::{RequireAdmin, ValidPath};
use crate::entities::tenants;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct RunnerPath {
    runner_id: i64,
}

const NOT_CLOSED: &str = "The revocation is stored, but the Alyvix Orchestrator could not be reached to close the open connections of the runner. Send the request again, or restart the Alyvix Orchestrator.";

/// A tenant id of a body must name a tenant.
pub(super) async fn check_tenant(db: &impl ConnectionTrait, tenant_id: i32) -> ApiResult<()> {
    if tenants::Entity::find_by_id(tenant_id).one(db).await?.is_some() {
        return Ok(());
    }
    Err(ApiError::invalid("tenant_unknown", "No tenant has the id of tenant_id."))
}

/// The runner forgets its certificate and its token: it comes back only with a new token in
/// `runners.json`. A runner that was revoked before is revoked again without an error, so that a
/// request whose connections could not be closed can be sent again.
async fn revoke(db: &impl ConnectionTrait, runner_id: i64) -> ApiResult<Model> {
    runners::retire(db, runner_id).await?;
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
    responses((status = 200, body = Vec<RunnerListed>), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody))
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
    delete, path = "/super-admin/runners/{runner_id}", tag = "runners", summary = "Revoke a runner and close its connections",
    description = "The runner forgets its certificate and its token, so that it comes back only with a new token: make one with `alyvix-server --new-runner-token` and put its `token_sha256` into the entry of the runner in `runners.json`. A runner that is only left out of `runners.json` is revoked too, and keeps its certificate.",
    params(("runner_id" = i64, Path)),
    responses((status = 200, body = RunnerChanged), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody))
)]
pub async fn revoke_runner(_: RequireAdmin, ValidPath(path): ValidPath<RunnerPath>, State(state): State<AppState>) -> ApiResult<Json<RunnerChanged>> {
    let runner = revoke(&state.db, path.runner_id).await?;
    Ok(Json(close_connections(&state, runner).await))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use sea_orm::{ActiveModelTrait, ActiveValue};

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::alpha::repositories::runners::tests::declared;
    use crate::alpha::schemas::RunnerInfo;

    fn status<T>(result: ApiResult<T>) -> StatusCode {
        match result {
            Err(error) => error.status,
            Ok(_) => panic!("no error"),
        }
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_revoked_runner_forgets_its_certificate_and_its_token() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let tenant = tenants::ActiveModel { name: ActiveValue::Set("ours".to_owned()), ..Default::default() }.insert(db).await.unwrap().id;
        let runner = declared(db, "rome-1", tenant, "default", 1).await;
        let enrolled = crate::alpha::entities::runners::ActiveModel { id: ActiveValue::Unchanged(runner.id), certificate_sha256: ActiveValue::Set(Some(vec![7; 32])), ..Default::default() };
        enrolled.update(db).await.unwrap();

        let revoked = revoke(db, runner.id).await.unwrap();
        assert!(revoked.revoked_at.is_some() && revoked.enrolment_used_at.is_some() && revoked.certificate_sha256.is_none());
        // The answer says that the runner is no longer enrolled, and shows no hash.
        let shown = serde_json::to_value(RunnerInfo::from(revoked.clone())).unwrap();
        assert!(shown["enrolled"] == false && shown.get("enrolment_token_sha256").is_none(), "{shown}");
        // Sent again, it changes nothing and is no error.
        assert_eq!(revoke(db, runner.id).await.unwrap().revoked_at, revoked.revoked_at);
        assert_eq!(status(revoke(db, i64::MAX).await), StatusCode::NOT_FOUND);
        database.drop().await;
    }
}
