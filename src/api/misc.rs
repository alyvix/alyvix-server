// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use axum::Json;
use axum::Router;
use axum::response::Html;
use axum::routing::get;

use super::extract::RequireAnyRole;
use crate::schemas::admin::ApiVersions;
use crate::schemas::common::Unauthorized;
use crate::state::AppState;
use crate::version::{API_ACTIVE, API_SUPPORTED};

const INDEX_HTML: &str = include_str!("../../templates/index.html");

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api_versions", get(api_versions))
        .route("/", get(index))
}

#[utoipa::path(
    get, path = "/api_versions", tag = "api_versions", summary = "Supported and active API versions",
    responses((status = 200, body = ApiVersions), (status = 401, body = Unauthorized))
)]
pub async fn api_versions(_: RequireAnyRole) -> Json<ApiVersions> {
    Json(ApiVersions {
        supported: API_SUPPORTED.to_vec(),
        active: API_ACTIVE.to_vec(),
    })
}

pub async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}
