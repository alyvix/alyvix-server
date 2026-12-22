// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The routes of `/alpha/v1`, mounted by the web server only when `alpha.enabled` is true. They
//! go through the same middleware as the other versions: every request needs a valid token, except
//! `GET /sign-in`, which says how to get one. Their
//! errors have one body of their own, with a stable code and the request id (`error.rs`).

mod error;
mod files;
mod measures;
#[cfg(test)]
mod over_http;
mod packages;
mod parameters;
mod runners;
mod runs;
mod schedules;
mod server;
mod storage;
mod testcases;
mod tokens;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{delete, get, post, put};
use tokio::sync::{Semaphore, SemaphorePermit};
use utoipa::OpenApi;

use self::error::{ApiError, ApiResult};
pub use self::error::structured as structured_errors;
use crate::alpha::repositories::files::FILE_MAX_BYTES;
use crate::alpha::runs::run::REPORT_MAX_BYTES;
use crate::api::{TURN_WAIT, turn};
use crate::state::AppState;

/// Where the routes are mounted. When the product is final they become the next stable version.
pub const PREFIX: &str = "/alpha/v1";
/// How many uploaded archives the routes unpack at once. An unpacked archive is held in memory
/// up to the limits of its kind, however small its file is.
static UNPACKING: Semaphore = Semaphore::const_new(4);

/// How many pictures and report files the routes build again at once for a download. Each is
/// held in memory whole: a picture as its pixels, a report with every part of it.
static REBUILDING: Semaphore = Semaphore::const_new(8);

/// The turn to unpack an uploaded archive, kept as long as what was unpacked is in memory.
async fn unpacking_turn() -> ApiResult<SemaphorePermit<'static>> {
    turn(&UNPACKING, TURN_WAIT).await.ok_or_else(ApiError::busy)
}

/// The turn to build a picture or a report file again for a download.
async fn rebuilding_turn() -> ApiResult<SemaphorePermit<'static>> {
    turn(&REBUILDING, TURN_WAIT).await.ok_or_else(ApiError::busy)
}

#[derive(OpenApi)]
#[openapi(paths(
    server::server_info,
    server::sign_in,
    runners::list_runners,
    runners::create_runner,
    runners::update_runner,
    runners::new_enrolment_token,
    runners::revoke_runner,
    packages::list_packages,
    packages::replace_packages,
    storage::read_storage,
    storage::replace_storage,
    testcases::list_testcases,
    testcases::create_testcase,
    testcases::read_testcase,
    testcases::rename_testcase,
    testcases::delete_testcase,
    testcases::list_revisions,
    testcases::read_revision,
    testcases::read_archive_file,
    testcases::read_graph,
    testcases::save_head,
    testcases::put_lease,
    testcases::delete_lease,
    schedules::list_schedules,
    schedules::create_schedule,
    schedules::read_schedule,
    schedules::update_schedule,
    schedules::delete_schedule,
    schedules::run_schedule_now,
    schedules::run_testcase_now,
    schedules::read_run_request,
    schedules::list_locations,
    parameters::read_parameters,
    parameters::write_parameters,
    parameters::list_secrets,
    parameters::put_secret,
    parameters::delete_secret,
    files::list_files,
    files::put_file,
    files::delete_file,
    runs::list_runs,
    runs::upload_run,
    runs::read_run,
    runs::read_report,
    runs::list_values,
    runs::read_screenshot,
    runs::read_artifact,
    measures::list_measure_points,
    measures::summarise_measures,
    tokens::list_tokens,
    tokens::create_token,
    tokens::revoke_token,
    tokens::list_own_tokens,
    tokens::create_own_token,
    tokens::revoke_own_token,
))]
pub struct AlphaApi;

pub fn router() -> Router<AppState> {
    // A test case file is the body of these two routes.
    let archive_limit = DefaultBodyLimit::max(testcases::ARCHIVE_MAX_BYTES);
    // A report file is the body of the upload.
    let report_limit = DefaultBodyLimit::max(usize::try_from(REPORT_MAX_BYTES).unwrap_or(usize::MAX));
    // A file of a tenant is the body of its upload.
    let file_limit = DefaultBodyLimit::max(usize::try_from(FILE_MAX_BYTES).unwrap_or(usize::MAX));
    Router::new().nest(
        PREFIX,
        Router::new()
            .route("/server", get(server::server_info))
            .route("/sign-in", get(server::sign_in))
            .route("/super-admin/runners", get(runners::list_runners).post(runners::create_runner))
            .route("/super-admin/runners/{runner_id}", put(runners::update_runner).delete(runners::revoke_runner))
            .route("/super-admin/runners/{runner_id}/enrolment-token", post(runners::new_enrolment_token))
            .route("/super-admin/tenants/{tenant_id}/packages", get(packages::list_packages).put(packages::replace_packages))
            .route("/super-admin/tenants/{tenant_id}/storage", get(storage::read_storage).put(storage::replace_storage))
            .route("/{tenant_name}/testcases", get(testcases::list_testcases).post(testcases::create_testcase).layer(archive_limit))
            .route("/{tenant_name}/testcases/{testcase_id}", get(testcases::read_testcase).patch(testcases::rename_testcase).delete(testcases::delete_testcase))
            .route("/{tenant_name}/testcases/{testcase_id}/revisions", get(testcases::list_revisions))
            .route("/{tenant_name}/testcases/{testcase_id}/revisions/{revision_id}", get(testcases::read_revision))
            .route("/{tenant_name}/testcases/{testcase_id}/revisions/{revision_id}/archive", get(testcases::read_archive_file))
            .route("/{tenant_name}/testcases/{testcase_id}/revisions/{revision_id}/graph", get(testcases::read_graph))
            .route("/{tenant_name}/testcases/{testcase_id}/head", put(testcases::save_head).layer(archive_limit))
            .route("/{tenant_name}/testcases/{testcase_id}/lease", put(testcases::put_lease).delete(testcases::delete_lease))
            .route("/{tenant_name}/testcases/{testcase_id}/measures", get(measures::list_measure_points))
            .route("/{tenant_name}/testcases/{testcase_id}/measures/summary", get(measures::summarise_measures))
            .route("/{tenant_name}/schedules", get(schedules::list_schedules).post(schedules::create_schedule))
            .route("/{tenant_name}/schedules/{schedule_id}", get(schedules::read_schedule).put(schedules::update_schedule).delete(schedules::delete_schedule))
            .route("/{tenant_name}/schedules/{schedule_id}/run-now", post(schedules::run_schedule_now))
            .route("/{tenant_name}/testcases/{testcase_id}/run-now", post(schedules::run_testcase_now))
            .route("/{tenant_name}/run-requests/{request_id}", get(schedules::read_run_request))
            .route("/{tenant_name}/locations", get(schedules::list_locations))
            .route("/{tenant_name}/parameters", get(parameters::read_parameters).put(parameters::write_parameters))
            .route("/{tenant_name}/secrets", get(parameters::list_secrets))
            .route("/{tenant_name}/secrets/{name}", put(parameters::put_secret).delete(parameters::delete_secret))
            .route("/{tenant_name}/files", get(files::list_files))
            .route("/{tenant_name}/files/{name}", put(files::put_file).delete(files::delete_file).layer(file_limit))
            .route("/{tenant_name}/runs", get(runs::list_runs).post(runs::upload_run).layer(report_limit))
            .route("/{tenant_name}/runs/{run_id}", get(runs::read_run))
            .route("/{tenant_name}/runs/{run_id}/report", get(runs::read_report))
            .route("/{tenant_name}/runs/{run_id}/values", get(runs::list_values))
            .route("/{tenant_name}/runs/{run_id}/screenshots/{span_id}/{role}", get(runs::read_screenshot))
            .route("/{tenant_name}/runs/{run_id}/artifacts/{kind}", get(runs::read_artifact))
            .route("/super-admin/tokens", get(tokens::list_tokens).post(tokens::create_token))
            .route("/super-admin/tokens/{token_id}", delete(tokens::revoke_token))
            .route("/{tenant_name}/tokens", get(tokens::list_own_tokens).post(tokens::create_own_token))
            .route("/{tenant_name}/tokens/{token_id}", delete(tokens::revoke_own_token)),
    )
}
