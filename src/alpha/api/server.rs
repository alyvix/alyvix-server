// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use axum::Json;
use axum::extract::State;

use super::error::ApiResult;
use crate::alpha::schemas::{ErrorBody, ServerInfo};
use crate::api::extract::RequireAnyRole;
use crate::state::AppState;
use crate::version::SERVER_VERSION;

#[utoipa::path(
    get, path = "/server", tag = "server", summary = "Version, capabilities, slots and waiting runs of the server",
    responses((status = 200, body = ServerInfo), (status = 401, body = ErrorBody))
)]
pub async fn server_info(_: RequireAnyRole, State(state): State<AppState>) -> ApiResult<Json<ServerInfo>> {
    // The orchestrator found them at its start, with its rights, and holds the pool and the
    // scheduler: the web server asks.
    let orchestrator = &state.orchestrator;
    let (detected, capacity, scheduler) = tokio::try_join!(orchestrator.alpha_capabilities(), orchestrator.alpha_capacity(), orchestrator.alpha_scheduler())?;
    Ok(Json(ServerInfo {
        version: SERVER_VERSION.to_owned(),
        runtime_version: detected.runtime_version,
        capabilities: detected.capabilities,
        capacity,
        scheduler,
    }))
}
