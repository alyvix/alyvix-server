// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::HashSet;

use axum::Json;
use axum::extract::State;
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};

use super::error::ApiResult;
use crate::alpha::runs::pool::ConnectedRunner;
use crate::alpha::schemas::{ErrorBody, ServerInfo, SignIn, SignInProvider};
use crate::api::extract::{Caller, RequireAnyRole};
use crate::auth::{Principal, Role};
use crate::entities::tenants;
use crate::state::AppState;
use crate::version::SERVER_VERSION;

/// The runners that the caller may know of: all of them for an administrator, and for the
/// others the ones of their tenants, so the machines of one tenant are not shown to another.
async fn runners_of(db: &impl ConnectionTrait, principal: &Principal, runners: Vec<ConnectedRunner>) -> ApiResult<Vec<ConnectedRunner>> {
    if principal.has_role(Role::Admin).map_err(anyhow::Error::from)? {
        return Ok(runners);
    }
    let served: HashSet<i32> = runners.iter().map(|runner| runner.tenant_id).collect();
    let mut own = HashSet::new();
    for tenant in tenants::Entity::find().filter(tenants::Column::Id.is_in(served)).all(db).await? {
        if principal.has_tenant(&tenant.name).map_err(anyhow::Error::from)? {
            own.insert(tenant.id);
        }
    }
    Ok(runners.into_iter().filter(|runner| own.contains(&runner.tenant_id)).collect())
}

#[utoipa::path(
    get, path = "/server", tag = "server", summary = "Version, capabilities, slots and waiting runs of the server",
    responses((status = 200, body = ServerInfo), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody))
)]
pub async fn server_info(_: RequireAnyRole, Caller(principal): Caller, State(state): State<AppState>) -> ApiResult<Json<ServerInfo>> {
    // The orchestrator found them at its start, with its rights, and holds the pool and the
    // scheduler: the web server asks.
    let orchestrator = &state.orchestrator;
    let (detected, mut capacity, scheduler) = tokio::try_join!(orchestrator.alpha_capabilities(), orchestrator.alpha_capacity(), orchestrator.alpha_scheduler())?;
    capacity.runners = runners_of(&state.db, &principal, capacity.runners).await?;
    Ok(Json(ServerInfo {
        version: SERVER_VERSION.to_owned(),
        runtime_version: detected.runtime_version,
        capabilities: detected.capabilities,
        capacity,
        scheduler,
    }))
}

#[utoipa::path(
    get, path = "/sign-in", tag = "server", summary = "How a client signs its user in; no token needed",
    security(()),
    responses((status = 200, body = SignIn))
)]
pub async fn sign_in(State(state): State<AppState>) -> Json<SignIn> {
    // The audience of the provider is the client of Alyvix there, so a client asks for tokens
    // with that id.
    let identity_provider = state.settings.alpha.identity_provider.as_ref().map(|provider| SignInProvider {
        issuer: provider.issuer.clone(),
        client_id: provider.audience.clone(),
    });
    Json(SignIn { identity_provider })
}

#[cfg(test)]
mod tests {
    use sea_orm::{ActiveModelTrait, ActiveValue};

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::auth::TokenGrant;

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn only_an_administrator_sees_the_runners_of_every_tenant() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let mut ids = Vec::new();
        for name in ["ours", "others"] {
            ids.push(tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db).await.unwrap().id);
        }
        let runner = |name: &str, tenant_id: i32| ConnectedRunner { name: name.to_owned(), tenant_id, location: "default".to_owned(), slots: 1, free: 1, busy: 0 };
        let connected = vec![runner("ours-1", ids[0]), runner("others-1", ids[1])];
        let names = |role: Role, tenant: Option<&str>| {
            let principal = Principal::Token(TokenGrant { role, tenant: tenant.map(str::to_owned) });
            let connected = connected.clone();
            async move { runners_of(db, &principal, connected).await.unwrap().into_iter().map(|runner| runner.name).collect::<Vec<String>>() }
        };
        assert_eq!(names(Role::Admin, None).await, ["ours-1", "others-1"]);
        assert_eq!(names(Role::Viewer, Some("ours")).await, ["ours-1"]);
        assert_eq!(names(Role::Editor, Some("others")).await, ["others-1"]);
        assert!(names(Role::Viewer, Some("nobody")).await.is_empty());
        database.drop().await;
    }
}
