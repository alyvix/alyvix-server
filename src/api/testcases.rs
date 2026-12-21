// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/{tenant_name}/testcases`, measures, runs and test case files.

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use serde::Deserialize;
use serde_json::json;

use super::extract::{Caller, CreateJson, Read, Tenant, ValidJson, ValidPath, ValidQuery, Write};
use crate::auth::{self, TenantAccess};
use crate::error::{AppError, AppResult, ValidationDetail};
use crate::repositories;
use crate::schemas::catalog::{
    Measures, MeasuresQuery, RunsPage, RunsQuery, TestcaseCreate, TestcaseFilenames, TestcaseList, TestcaseUpdate,
};
use crate::schemas::common::{DeleteResult, LegacyError, Success, SuccessId, Unauthorized};
use crate::services::measures::{self, MeasuresRequest};
use crate::services::catalog as service;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct TestcasePath {
    testcase_id: i32,
}

#[derive(Deserialize)]
pub struct RunPath {
    testcase_id: i32,
    runcode: String,
}

#[derive(Deserialize)]
pub struct TenantPath {
    tenant_name: String,
}

#[derive(Deserialize)]
pub struct TenantTestcasePath {
    tenant_name: String,
    testcase_id: i32,
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/{tenant_name}/testcases",
            get(list_testcases).post(create_testcase).put(update_testcase_without_id),
        )
        .route(
            "/{tenant_name}/testcases/{testcase_id}",
            get(read_testcase).put(update_testcase).delete(delete_testcase),
        )
        .route("/{tenant_name}/testcases/{testcase_id}/measures", get(measures_of_testcase))
        .route("/{tenant_name}/testcases/{testcase_id}/measures/{runcode}", get(measures_of_run))
        .route("/{tenant_name}/testcases/{testcase_id}/runs", get(runs))
        .route("/{tenant_name}/testcase-filenames", get(testcase_filenames))
}

#[utoipa::path(
    get, path = "/{tenant_name}/testcases", tag = "testcases", summary = "List the test cases",
    params(("tenant_name" = String, Path)),
    responses((status = 200, body = TestcaseList), (status = 401, body = Unauthorized))
)]
pub async fn list_testcases(scope: Tenant<Read>, State(state): State<AppState>) -> AppResult<Json<TestcaseList>> {
    let testcases = service::list_testcases(&state.db, &scope.tenant, None).await?;
    Ok(Json(TestcaseList { testcases }))
}

#[utoipa::path(
    get, path = "/{tenant_name}/testcases/{testcase_id}", tag = "testcases", summary = "Read a test case",
    params(("tenant_name" = String, Path), ("testcase_id" = i32, Path)),
    responses((status = 200, body = TestcaseList), (status = 401, body = Unauthorized))
)]
pub async fn read_testcase(
    scope: Tenant<Read>,
    ValidPath(path): ValidPath<TestcasePath>,
    State(state): State<AppState>,
) -> AppResult<Json<TestcaseList>> {
    let testcases = service::list_testcases(&state.db, &scope.tenant, Some(path.testcase_id)).await?;
    Ok(Json(TestcaseList { testcases }))
}

#[utoipa::path(
    post, path = "/{tenant_name}/testcases", tag = "testcases", summary = "Create a test case",
    params(("tenant_name" = String, Path)), request_body = TestcaseCreate,
    responses((status = 200, body = SuccessId), (status = 401, body = Unauthorized))
)]
pub async fn create_testcase(
    scope: Tenant<Write>,
    State(state): State<AppState>,
    CreateJson(payload): CreateJson<TestcaseCreate>,
) -> AppResult<Json<SuccessId>> {
    let testcase_id = service::create_testcase(&state.db, &scope.tenant, payload).await?;
    Ok(Json(SuccessId::new(testcase_id)))
}

#[utoipa::path(
    delete, path = "/{tenant_name}/testcases/{testcase_id}", tag = "testcases", summary = "Delete a test case",
    params(("tenant_name" = String, Path), ("testcase_id" = i32, Path)),
    responses((status = 200, body = DeleteResult), (status = 401, body = Unauthorized))
)]
pub async fn delete_testcase(
    scope: Tenant<Write>,
    ValidPath(path): ValidPath<TestcasePath>,
    State(state): State<AppState>,
) -> AppResult<Json<DeleteResult>> {
    let deleted = service::delete_testcase(&state.db, &scope.tenant, path.testcase_id).await?;
    Ok(Json(DeleteResult::new(deleted)))
}

pub async fn update_testcase_without_id() -> AppError {
    AppError::api(StatusCode::INTERNAL_SERVER_ERROR, json!({"ERROR": "missing id"}))
}

#[utoipa::path(
    put, path = "/{tenant_name}/testcases/{testcase_id}", tag = "testcases",
    summary = "Update a test case (fields and/or tags); the name cannot be changed",
    params(("tenant_name" = String, Path), ("testcase_id" = i32, Path)), request_body = TestcaseUpdate,
    responses((status = 200, body = Success), (status = 401, body = Unauthorized))
)]
pub async fn update_testcase(
    Caller(principal): Caller,
    ValidPath(path): ValidPath<TenantTestcasePath>,
    State(state): State<AppState>,
    ValidJson(payload): ValidJson<TestcaseUpdate>,
) -> AppResult<Json<Success>> {
    if !payload.name.is_absent() {
        return Err(AppError::api(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"ERROR": "cannot update testcase name"}),
        ));
    }
    auth::authorize_tenant(&principal, &path.tenant_name, TenantAccess::Write)?;
    let tenant = repositories::tenants::by_name(&state.db, &path.tenant_name)
        .await?
        .ok_or_else(AppError::unauthorized)?;
    service::update_testcase(&state.db, &tenant, path.testcase_id, payload).await?;
    Ok(Json(Success::ok()))
}

fn measures_request<'a>(state: &AppState, runcode: Option<&'a str>, query: &'a MeasuresQuery) -> MeasuresRequest<'a> {
    MeasuresRequest {
        runcode,
        date_from: query.test_case_from.as_deref(),
        date_to: query.test_case_to.as_deref(),
        include_screenshots: query.test_case_screenshot.to_lowercase() == "true",
        max_payload_bytes: state.settings.webapi_payload_bytes(),
    }
}

#[utoipa::path(
    get, path = "/{tenant_name}/testcases/{testcase_id}/measures", tag = "measures",
    summary = "Last measures of the test case, or the measures of a date range",
    params(("tenant_name" = String, Path), ("testcase_id" = i32, Path), MeasuresQuery),
    responses(
        (status = 200, body = Measures),
        (status = 401, body = Unauthorized),
        (status = 404, body = LegacyError)
    )
)]
pub async fn measures_of_testcase(
    scope: Tenant<Read>,
    ValidPath(path): ValidPath<TestcasePath>,
    ValidQuery(query): ValidQuery<MeasuresQuery>,
    State(state): State<AppState>,
) -> AppResult<Json<Measures>> {
    let request = measures_request(&state, None, &query);
    let result = measures::measures(&state.db, &scope.tenant, path.testcase_id, request).await?;
    Ok(Json(result))
}

#[utoipa::path(
    get, path = "/{tenant_name}/testcases/{testcase_id}/measures/{runcode}", tag = "measures",
    summary = "Measures of a run",
    params(("tenant_name" = String, Path), ("testcase_id" = i32, Path), ("runcode" = String, Path), MeasuresQuery),
    responses(
        (status = 200, body = Measures),
        (status = 401, body = Unauthorized),
        (status = 404, body = LegacyError)
    )
)]
pub async fn measures_of_run(
    scope: Tenant<Read>,
    ValidPath(path): ValidPath<RunPath>,
    ValidQuery(query): ValidQuery<MeasuresQuery>,
    State(state): State<AppState>,
) -> AppResult<Json<Measures>> {
    let request = measures_request(&state, Some(&path.runcode), &query);
    let result = measures::measures(&state.db, &scope.tenant, path.testcase_id, request).await?;
    Ok(Json(result))
}

/// The most runs that one page holds.
const RUNS_PAGE_MAX: i64 = 1000;

fn at_most(name: &'static str, value: i64, most: i64) -> Option<ValidationDetail> {
    (value > most).then(|| {
        ValidationDetail::new(
            "less_than_equal",
            vec![json!("query"), json!(name)],
            format!("Input should be less than or equal to {most}"),
            json!(value.to_string()),
        )
        .with_ctx(json!({"le": most}))
    })
}

fn at_least_one(name: &'static str, value: i64) -> Option<ValidationDetail> {
    (value < 1).then(|| {
        ValidationDetail::new(
            "greater_than_equal",
            vec![json!("query"), json!(name)],
            "Input should be greater than or equal to 1",
            json!(value.to_string()),
        )
        .with_ctx(json!({"ge": 1}))
    })
}

#[utoipa::path(
    get, path = "/{tenant_name}/testcases/{testcase_id}/runs", tag = "runs",
    summary = "Paginated runs of the test case, newest first",
    params(("tenant_name" = String, Path), ("testcase_id" = i32, Path), RunsQuery),
    responses(
        (status = 200, body = RunsPage),
        (status = 401, body = Unauthorized),
        (status = 404, body = LegacyError)
    )
)]
pub async fn runs(
    scope: Tenant<Read>,
    ValidPath(path): ValidPath<TestcasePath>,
    ValidQuery(query): ValidQuery<RunsQuery>,
    State(state): State<AppState>,
) -> AppResult<Json<RunsPage>> {
    let details: Vec<ValidationDetail> = [at_least_one("page", query.page), at_least_one("pagelen", query.pagelen), at_most("pagelen", query.pagelen, RUNS_PAGE_MAX)]
        .into_iter()
        .flatten()
        .collect();
    if !details.is_empty() {
        return Err(AppError::unprocessable(details));
    }
    let page = measures::runs(
        &state.db,
        &scope.tenant,
        path.testcase_id,
        query.page,
        query.pagelen,
        query.failures_only.to_lowercase() == "true",
        query.session_id,
    )
    .await?;
    Ok(Json(page))
}

#[utoipa::path(
    get, path = "/{tenant_name}/testcase-filenames", tag = "testcase-filenames",
    summary = "The .alyvix files available for the tenant",
    params(("tenant_name" = String, Path)),
    responses(
        (status = 200, body = TestcaseFilenames),
        (status = 401, body = Unauthorized),
        (status = 404, body = LegacyError)
    )
)]
pub async fn testcase_filenames(
    Caller(principal): Caller,
    ValidPath(path): ValidPath<TenantPath>,
    State(state): State<AppState>,
) -> AppResult<Json<TestcaseFilenames>> {
    auth::authorize_tenant(&principal, &path.tenant_name, TenantAccess::Read)?;
    let testcase_filenames = service::testcase_filenames(&state.db, &state.orchestrator, &path.tenant_name).await?;
    Ok(Json(TestcaseFilenames { testcase_filenames }))
}
