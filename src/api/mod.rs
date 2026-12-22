// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! HTTP API: routes, OpenAPI document and middleware stack.

mod admin;
mod catalog;
pub mod extract;
mod middleware;
mod misc;
mod sessions;
mod testcases;
mod versions;

pub use middleware::{RequestId, TURN_WAIT, turn};

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::http::StatusCode;
use tower_http::services::ServeDir;
use utoipa::OpenApi;
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa_swagger_ui::SwaggerUi;

use crate::alpha::api::{self as alpha, AlphaApi};
use crate::error::AppError;
use crate::state::AppState;
use crate::version::SERVER_VERSION;

const BODY_LIMIT: usize = 64 * 1024 * 1024;

#[derive(OpenApi)]
#[openapi(
    info(title = "Alyvix Server API"),
    security(("bearerAuth" = [])),
    paths(misc::api_versions),
    nest((path = "/v6", api = VersionedApi))
)]
struct ApiDoc;

/// The routes shared by the versions; only the latest one is documented.
#[derive(OpenApi)]
#[openapi(
    paths(
        admin::global_settings,
        admin::update_settings,
        admin::list_tenants,
        admin::read_tenant,
        admin::create_tenant,
        admin::update_tenant,
        admin::delete_tenant,
        admin::sessions_with_password,
        admin::session_with_password,
        admin::license_request,
        admin::upload_license,
        admin::license_status,
        admin::list_nats,
        admin::read_nats,
        admin::create_nats,
        admin::update_nats,
        admin::delete_nats,
        admin::list_otel,
        admin::read_otel,
        admin::create_otel,
        admin::update_otel,
        admin::delete_otel,
        admin::read_log,
        admin::write_log,
        sessions::list_sessions,
        sessions::read_session,
        sessions::create_session,
        sessions::delete_session,
        sessions::update_session,
        sessions::screenshot_grab,
        testcases::list_testcases,
        testcases::read_testcase,
        testcases::create_testcase,
        testcases::delete_testcase,
        testcases::update_testcase,
        testcases::measures_of_testcase,
        testcases::measures_of_run,
        testcases::runs,
        testcases::testcase_filenames,
        catalog::list_tags,
        catalog::read_tag,
        catalog::create_tag,
        catalog::update_tag,
        catalog::delete_tag,
        catalog::list_timeperiods,
        catalog::read_timeperiod,
        catalog::create_timeperiod,
        catalog::update_timeperiod,
        catalog::delete_timeperiod,
        catalog::tenant_settings,
        catalog::update_settings,
    )
)]
struct VersionedApi;

/// The document of the API; with `with_alpha`, the routes of the new test cases too.
fn openapi(with_alpha: bool) -> utoipa::openapi::OpenApi {
    let mut document = ApiDoc::openapi();
    if with_alpha {
        document = document.nest(alpha::PREFIX, AlphaApi::openapi());
    }
    SERVER_VERSION.clone_into(&mut document.info.version);
    // Swagger UI shows Authorize only when the document declares a security scheme. Every
    // request needs the token.
    document
        .components
        .get_or_insert_with(Default::default)
        .add_security_scheme(
            "bearerAuth",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .bearer_format("JWT")
                    .build(),
            ),
        );
    document
}

async fn not_found() -> AppError {
    AppError::not_found()
}

async fn method_not_allowed() -> AppError {
    AppError::http(StatusCode::METHOD_NOT_ALLOWED)
}

pub fn app(state: AppState) -> Router {
    let with_alpha = state.settings.alpha.enabled;
    let mut router = Router::new()
        .merge(versions::router())
        .merge(misc::router())
        .merge(SwaggerUi::new("/v6/apidocs").url("/v6/openapi.json", openapi(with_alpha)));
    if with_alpha {
        router = router.merge(alpha::router());
    }

    let static_dir = state.paths.static_dir();
    if static_dir.is_dir() {
        router = router.nest_service("/static", ServeDir::new(static_dir));
    }

    router = router
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        // Inside the authentication: a caller without a token takes no turn.
        .layer(axum::middleware::from_fn(middleware::large_bodies))
        .layer(axum::middleware::from_fn_with_state(state.clone(), middleware::authenticate));
    if with_alpha {
        // Outside the authentication, so that its answers get the errors of `/alpha/v1` too.
        router = router.layer(axum::middleware::from_fn(alpha::structured_errors));
    }
    router
        .layer(axum::middleware::from_fn(middleware::deprecated_versions))
        .layer(axum::middleware::from_fn(middleware::options))
        .layer(axum::middleware::from_fn(middleware::request_context))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(axum::middleware::from_fn(middleware::cors))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::{alpha, openapi, versions};

    #[test]
    fn version_routes_do_not_conflict() {
        // Axum panics on overlapping routes while the router is built.
        let _ = versions::router();
    }

    #[test]
    fn documented_paths_are_under_v6() {
        let document = openapi(false);
        let paths: Vec<&str> = document.paths.paths.keys().map(String::as_str).collect();
        assert!(paths.contains(&"/api_versions"));
        assert!(paths.contains(&"/v6/super-admin/otel/{row_id}"));
        assert!(paths.contains(&"/v6/{tenant_name}/sessions/{session_id}/screenshot-grab"));
        assert!(
            paths
                .iter()
                .all(|path| *path == "/api_versions" || path.starts_with("/v6/"))
        );
    }

    #[test]
    fn the_new_routes_are_there_only_with_the_switch() {
        // Axum panics on overlapping routes while the router is built.
        let _ = versions::router().merge(alpha::router());
        let document = openapi(true);
        assert!(document.paths.paths.contains_key("/alpha/v1/server"));
        // Runners are declared in runners.json: the API lists and revokes them only.
        let runner = &document.paths.paths["/alpha/v1/super-admin/runners/{runner_id}"];
        assert!(runner.delete.is_some() && runner.put.is_none() && document.paths.paths["/alpha/v1/super-admin/runners"].post.is_none());
        assert!(!document.paths.paths.contains_key("/alpha/v1/super-admin/runners/{runner_id}/enrolment-token"));
        assert!(document.paths.paths.contains_key("/alpha/v1/{tenant_name}/testcases/{testcase_id}/revisions/{revision_id}/archive"));
        assert!(document.paths.paths.contains_key("/alpha/v1/{tenant_name}/testcases/{testcase_id}/lease"));
        assert!(document.paths.paths.contains_key("/alpha/v1/{tenant_name}/runs/{run_id}/screenshots/{span_id}/{role}"));
        assert!(document.paths.paths.contains_key("/alpha/v1/{tenant_name}/testcases/{testcase_id}/measures/summary"));
        assert!(document.paths.paths["/alpha/v1/{tenant_name}/runs"].post.is_some());
        assert!(document.paths.paths.contains_key("/alpha/v1/super-admin/tokens/{token_id}"));
        assert!(document.paths.paths.contains_key("/alpha/v1/{tenant_name}/tokens"));
        assert!(document.paths.paths.contains_key("/v6/super-admin/log"));
    }
}
