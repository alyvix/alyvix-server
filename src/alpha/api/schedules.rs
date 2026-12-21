// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/{tenant_name}/schedules` and `/{tenant_name}/locations`: when the test cases of a tenant run,
//! and where they may. Editors only.
//!
//! A schedule is saved only with a test case, a revision and a timeperiod of its tenant. What may
//! make its runs fail, or not comparable, is said in warnings, and the schedule is saved anyway.
//! "Run now" goes to the scheduler, which lives in the orchestrator: for what a schedule runs, or
//! for the head revision of any test case. The answer has a request that tells where the run is;
//! viewers read it too.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use sea_orm::{ConnectionTrait, DbErr};
use serde::Deserialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::error::{ApiError, ApiResult};
use crate::alpha::repositories::schedules::{self, Fields};
use crate::alpha::repositories::{runners, testcases};
use crate::alpha::run_requests::RequestStatus;
use crate::alpha::runs::pool::{self, Capacity, LOCAL, NoPlace};
use crate::alpha::scheduler::{Asked, RunNow};
use crate::alpha::schemas::{ErrorBody, LocationList, Paging, PlaceLocation, RunOnceBody, RunRequested, ScheduleBody, SchedulePage, ScheduleSaved, ScheduleWarning};
use crate::api::extract::{Read, Tenant, ValidJson, ValidPath, ValidQuery, Write};
use crate::state::AppState;

const TESTCASE_UNKNOWN: &str = "No test case of the tenant has the id of testcase_id, or revision_id is not a revision of it.";
const TIMEPERIOD_UNKNOWN: &str = "The tenant has no timeperiod with the id of timeperiod_id.";
const NOT_RUNNABLE: &str = "The test case of the schedule is deleted or has no revision, so it cannot run.";
const TESTCASE_NOT_RUNNABLE: &str = "The test case is deleted or has no revision, so it cannot run. Save it to the server first.";
const QUEUE_FULL: &str = "Too many runs wait already. Try again in a few minutes.";
const REQUEST_UNKNOWN: &str = "The server does not know this request: it forgets a request one hour after its run ended, and when it restarts. Look for the run in the list of the runs of the test case.";

#[derive(Deserialize)]
pub struct SchedulePath {
    schedule_id: i64,
}

#[derive(Deserialize)]
pub struct TestcasePath {
    testcase_id: Uuid,
}

#[derive(Deserialize)]
pub struct RunRequestPath {
    request_id: Uuid,
}

/// A place that the tenant may use: its location, and its capabilities when they are known.
type Place = (String, Option<Vec<String>>);

/// The places that the tenant may use: its runners, from the registry, so a runner counts also
/// while it is not connected; and the slots of the server, when it has some.
async fn places(db: &impl ConnectionTrait, tenant_id: i32, capacity: &Capacity) -> Result<Vec<Place>, DbErr> {
    let mut places: Vec<Place> = runners::of_tenant(db, tenant_id).await?.into_iter().map(|(location, capabilities)| (location, Some(capabilities))).collect();
    if capacity.local_slots > 0 {
        // shortcut: `Capacity` does not say what the local slots can do, so they are not checked
        // for capabilities; add their list to it when the local runs are built.
        places.push((LOCAL.to_owned(), None));
    }
    Ok(places)
}

/// The labels of the places, each once, in alphabetical order.
fn labels(places: &[Place]) -> Vec<String> {
    places.iter().map(|(location, _)| location.clone()).collect::<BTreeSet<String>>().into_iter().collect()
}

/// What may go wrong with the runs of a schedule with these places, as `RunnerPool::take` would
/// decide it now.
fn warnings(places: &[Place], location: Option<&str>, required: &[String]) -> Vec<ScheduleWarning> {
    let mut warnings = Vec::new();
    let labels = labels(places);
    if location.is_none() && labels.len() > 1 {
        let message = format!(
            "The tenant has places at {} locations ({}). The runs of a schedule without a location may go to any of them, and their durations are then not comparable.",
            labels.len(),
            labels.join(", ")
        );
        warnings.push(ScheduleWarning { code: "location_unset".to_owned(), message });
    }
    let allowed: Vec<&Place> = places.iter().filter(|(label, _)| location.is_none_or(|asked| asked == label.as_str())).collect();
    let lacks = |capabilities: &Option<Vec<String>>| capabilities.as_ref().map_or_else(Vec::new, |have| pool::lacks(have, required));
    let no_place = if allowed.is_empty() {
        Some(NoPlace::NoRunnerAvailable { location: location.map(str::to_owned) })
    } else {
        // The place that lacks least says what to install.
        let missing = allowed.iter().map(|(_, capabilities)| lacks(capabilities)).min_by_key(Vec::len).unwrap_or_default();
        (!missing.is_empty()).then(|| NoPlace::CapabilityMissing { location: location.map(str::to_owned), missing })
    };
    if let Some(no_place) = no_place {
        warnings.push(ScheduleWarning { code: no_place.code().to_owned(), message: no_place.to_string() });
    }
    warnings
}

/// Creates a schedule of the tenant (`schedule_id` is `None`) or changes one.
async fn save(db: &impl ConnectionTrait, tenant_id: i32, schedule_id: Option<i64>, body: ScheduleBody, capacity: &Capacity) -> ApiResult<ScheduleSaved> {
    let definition = schedules::definition(db, tenant_id, body.testcase_id, body.revision_id).await?.ok_or_else(|| ApiError::invalid("testcase_unknown", TESTCASE_UNKNOWN))?;
    if let Some(timeperiod_id) = body.timeperiod_id
        && !schedules::timeperiod_of(db, tenant_id, timeperiod_id).await?
    {
        return Err(ApiError::invalid("timeperiod_unknown", TIMEPERIOD_UNKNOWN));
    }
    let location = body.location.map(PlaceLocation::into_inner);
    let warnings = warnings(&places(db, tenant_id, capacity).await?, location.as_deref(), &definition.required_capabilities);
    let fields = Fields {
        testcase_id: body.testcase_id,
        revision_id: body.revision_id,
        interval_minutes: body.interval_minutes.get(),
        timeperiod_id: body.timeperiod_id,
        location,
        enabled: body.enabled,
        parameters: body.parameters.into_inner(),
    };
    let schedule = match schedule_id {
        None => schedules::create(db, tenant_id, fields).await?,
        Some(schedule_id) => schedules::update(db, tenant_id, schedule_id, fields).await?.ok_or_else(ApiError::not_found)?,
    };
    Ok(ScheduleSaved { schedule: schedule.into(), warnings })
}

/// A schedule of the tenant, and what may go wrong with its runs with the places of now. A
/// schedule whose test case cannot run any more has no warnings: its runs say why.
async fn read(db: &impl ConnectionTrait, tenant_id: i32, schedule_id: i64, capacity: &Capacity) -> ApiResult<ScheduleSaved> {
    let schedule = schedules::find(db, tenant_id, schedule_id).await?.ok_or_else(ApiError::not_found)?;
    let warnings = match schedules::definition(db, tenant_id, schedule.testcase_id, schedule.revision_id).await? {
        Some(definition) => warnings(&places(db, tenant_id, capacity).await?, schedule.location.as_deref(), &definition.required_capabilities),
        None => Vec::new(),
    };
    Ok(ScheduleSaved { schedule: schedule.into(), warnings })
}

/// One run of what a schedule of the tenant runs: its test case, revision, location and
/// parameters. It is not tied to the schedule, so a run of the schedule in progress does not stop
/// it.
async fn run_now_of(db: &impl ConnectionTrait, tenant_id: i32, schedule_id: i64) -> ApiResult<RunNow> {
    let schedule = schedules::find(db, tenant_id, schedule_id).await?.ok_or_else(ApiError::not_found)?;
    let arguments = match schedule.parameters {
        Value::Object(parameters) => parameters,
        _ => Map::new(),
    };
    Ok(RunNow { tenant_id, testcase_id: schedule.testcase_id, revision_id: schedule.revision_id, location: schedule.location, arguments })
}

/// One run of the head revision of a test case of the tenant, with the values of the tenant for
/// its parameters, at a location that the tenant may use or at any place.
/// `capacity` is read only for a location, which needs the places of the tenant.
async fn run_once_of(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid, location: Option<String>, capacity: Option<&Capacity>) -> ApiResult<RunNow> {
    // A deleted test case is of the tenant still: the scheduler answers that it cannot run.
    if !testcases::owned(db, tenant_id, testcase_id).await? {
        return Err(ApiError::not_found());
    }
    if let (Some(location), Some(capacity)) = (&location, capacity) {
        let labels = labels(&places(db, tenant_id, capacity).await?);
        if !labels.contains(location) {
            let message = format!("The tenant has no place at the location \"{location}\". Choose one of: {}; or leave the location out to run at any place.", if labels.is_empty() { "none yet".to_owned() } else { labels.join(", ") });
            return Err(ApiError::invalid("location_unknown", message));
        }
    }
    Ok(RunNow { tenant_id, testcase_id, revision_id: None, location, arguments: Map::new() })
}

fn queued(asked: Asked, not_runnable: &'static str) -> ApiResult<(StatusCode, Json<RunRequested>)> {
    match asked {
        Asked::Queued { request_id } => Ok((StatusCode::ACCEPTED, Json(RunRequested { request_id }))),
        Asked::NotFound => Err(ApiError::conflict("testcase_unavailable", not_runnable)),
        Asked::QueueFull => Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "queue_full", QUEUE_FULL)),
    }
}

#[utoipa::path(
    get, path = "/{tenant_name}/schedules", tag = "schedules", summary = "List the schedules of the tenant, the oldest first",
    params(("tenant_name" = String, Path), Paging),
    responses((status = 200, body = SchedulePage), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 422, body = ErrorBody))
)]
pub async fn list_schedules(scope: Tenant<Write>, ValidQuery(paging): ValidQuery<Paging>, State(state): State<AppState>) -> ApiResult<Json<SchedulePage>> {
    let rows = schedules::list(&state.db, scope.tenant.id, paging.offset(), paging.rows()).await?;
    let (page, next_offset) = paging.cut(rows);
    Ok(Json(SchedulePage { schedules: page.into_iter().map(Into::into).collect(), next_offset }))
}

#[utoipa::path(
    post, path = "/{tenant_name}/schedules", tag = "schedules", summary = "Create a schedule; it is due at once",
    params(("tenant_name" = String, Path)),
    request_body = ScheduleBody,
    responses(
        (status = 201, description = "The schedule, and what may go wrong with its runs", body = ScheduleSaved), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody),
        (status = 422, description = "The body is not valid, or the test case, the revision or the timeperiod is not of the tenant", body = ErrorBody)
    )
)]
pub async fn create_schedule(scope: Tenant<Write>, State(state): State<AppState>, ValidJson(body): ValidJson<ScheduleBody>) -> ApiResult<(StatusCode, Json<ScheduleSaved>)> {
    let capacity = state.orchestrator.alpha_capacity().await?;
    Ok((StatusCode::CREATED, Json(save(&state.db, scope.tenant.id, None, body, &capacity).await?)))
}

#[utoipa::path(
    get, path = "/{tenant_name}/schedules/{schedule_id}", tag = "schedules", summary = "A schedule, and what may go wrong with its runs now",
    params(("tenant_name" = String, Path), ("schedule_id" = i64, Path)),
    responses((status = 200, body = ScheduleSaved), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody))
)]
pub async fn read_schedule(scope: Tenant<Write>, ValidPath(path): ValidPath<SchedulePath>, State(state): State<AppState>) -> ApiResult<Json<ScheduleSaved>> {
    let capacity = state.orchestrator.alpha_capacity().await?;
    Ok(Json(read(&state.db, scope.tenant.id, path.schedule_id, &capacity).await?))
}

#[utoipa::path(
    put, path = "/{tenant_name}/schedules/{schedule_id}", tag = "schedules", summary = "Change every field of a schedule",
    params(("tenant_name" = String, Path), ("schedule_id" = i64, Path)),
    request_body = ScheduleBody,
    responses(
        (status = 200, description = "The schedule, and what may go wrong with its runs", body = ScheduleSaved), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 422, description = "The body is not valid, or the test case, the revision or the timeperiod is not of the tenant", body = ErrorBody)
    )
)]
pub async fn update_schedule(scope: Tenant<Write>, ValidPath(path): ValidPath<SchedulePath>, State(state): State<AppState>, ValidJson(body): ValidJson<ScheduleBody>) -> ApiResult<Json<ScheduleSaved>> {
    let capacity = state.orchestrator.alpha_capacity().await?;
    Ok(Json(save(&state.db, scope.tenant.id, Some(path.schedule_id), body, &capacity).await?))
}

#[utoipa::path(
    delete, path = "/{tenant_name}/schedules/{schedule_id}", tag = "schedules", summary = "Delete a schedule; its runs stay",
    params(("tenant_name" = String, Path), ("schedule_id" = i64, Path)),
    responses((status = 204), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody))
)]
pub async fn delete_schedule(scope: Tenant<Write>, ValidPath(path): ValidPath<SchedulePath>, State(state): State<AppState>) -> ApiResult<StatusCode> {
    if schedules::delete(&state.db, scope.tenant.id, path.schedule_id).await? { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError::not_found()) }
}

#[utoipa::path(
    post, path = "/{tenant_name}/schedules/{schedule_id}/run-now", tag = "schedules", summary = "Run what a schedule runs once, now, with the trigger manual",
    params(("tenant_name" = String, Path), ("schedule_id" = i64, Path)),
    responses(
        (status = 202, description = "The run is in the queue of the scheduler: `GET .../run-requests/{request_id}` says where it is", body = RunRequested),
        (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "The test case of the schedule is deleted or has no revision (`testcase_unavailable`)", body = ErrorBody),
        (status = 503, description = "Too many runs wait already (`queue_full`)", body = ErrorBody)
    )
)]
pub async fn run_schedule_now(scope: Tenant<Write>, ValidPath(path): ValidPath<SchedulePath>, State(state): State<AppState>) -> ApiResult<(StatusCode, Json<RunRequested>)> {
    let ask = run_now_of(&state.db, scope.tenant.id, path.schedule_id).await?;
    queued(state.orchestrator.alpha_run_now(&ask).await?, NOT_RUNNABLE)
}

#[utoipa::path(
    post, path = "/{tenant_name}/testcases/{testcase_id}/run-now", tag = "schedules", summary = "Run the head revision of a test case once, now, with the trigger manual",
    description = "For a test case with or without a schedule. The parameters get the values of the tenant. Send `{}` to run at any place.",
    params(("tenant_name" = String, Path), ("testcase_id" = Uuid, Path)),
    request_body = RunOnceBody,
    responses(
        (status = 202, description = "The run is in the queue of the scheduler: `GET .../run-requests/{request_id}` says where it is", body = RunRequested),
        (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "The test case is deleted or has no revision (`testcase_unavailable`)", body = ErrorBody),
        (status = 422, description = "The body is not valid, or the tenant has no place at the location (`location_unknown`)", body = ErrorBody),
        (status = 503, description = "Too many runs wait already (`queue_full`)", body = ErrorBody)
    )
)]
pub async fn run_testcase_now(scope: Tenant<Write>, ValidPath(path): ValidPath<TestcasePath>, State(state): State<AppState>, ValidJson(body): ValidJson<RunOnceBody>) -> ApiResult<(StatusCode, Json<RunRequested>)> {
    let location = body.location.map(PlaceLocation::into_inner);
    let capacity = match location {
        Some(_) => Some(state.orchestrator.alpha_capacity().await?),
        None => None,
    };
    let ask = run_once_of(&state.db, scope.tenant.id, path.testcase_id, location, capacity.as_ref()).await?;
    queued(state.orchestrator.alpha_run_now(&ask).await?, TESTCASE_NOT_RUNNABLE)
}

#[utoipa::path(
    get, path = "/{tenant_name}/run-requests/{request_id}", tag = "schedules", summary = "Where a run asked with \"run now\" is",
    description = "`queued`, `running`, `finished` (with `run_id`), `not_started` (with `reason`, and `run_id` of the failed run that says it) or `not_stored` (with `reason`). The server forgets a request one hour after it ended, and when it restarts: then the answer is 404 `request_unknown`.",
    params(("tenant_name" = String, Path), ("request_id" = Uuid, Path)),
    responses(
        (status = 200, body = RequestStatus),
        (status = 401, body = ErrorBody), (status = 403, body = ErrorBody),
        (status = 404, description = "The server does not know the request (`request_unknown`)", body = ErrorBody),
        (status = 422, body = ErrorBody)
    )
)]
pub async fn read_run_request(scope: Tenant<Read>, ValidPath(path): ValidPath<RunRequestPath>, State(state): State<AppState>) -> ApiResult<Json<RequestStatus>> {
    let status = state.orchestrator.alpha_run_request(path.request_id, scope.tenant.id).await?;
    status.map(Json).ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "request_unknown", REQUEST_UNKNOWN))
}

#[utoipa::path(
    get, path = "/{tenant_name}/locations", tag = "schedules", summary = "The locations that a schedule of the tenant can ask for",
    params(("tenant_name" = String, Path)),
    responses((status = 200, body = LocationList), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody))
)]
pub async fn list_locations(scope: Tenant<Write>, State(state): State<AppState>) -> ApiResult<Json<LocationList>> {
    let capacity = state.orchestrator.alpha_capacity().await?;
    Ok(Json(LocationList { locations: labels(&places(&state.db, scope.tenant.id, &capacity).await?) }))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{SubsecRound, Utc};
    use sea_orm::sea_query::Expr;
    use sea_orm::{ActiveModelTrait, ActiveValue, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
    use serde_json::json;
    use uuid::Uuid;

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::alpha::entities::enums::RevisionOrigin;
    use crate::alpha::entities::{schedules as schedule_rows, testcase_revisions, testcases};
    use crate::alpha::repositories::runners::NewRunner;
    use crate::alpha::run_requests::RequestState;
    use crate::alpha::runs::endpoint::Places;
    use crate::alpha::runs::pool::RunnerPool;
    use crate::alpha::scheduler::{Scheduler, Settings};
    use crate::entities::{tenants, timeperiods};
    use crate::secrets::Secrets;
    use crate::secrets::testing::TempStore;

    fn refused<T: std::fmt::Debug>(result: ApiResult<T>) -> (StatusCode, &'static str) {
        let error = result.expect_err("refused");
        (error.status, error.code)
    }

    fn body(value: Value) -> ScheduleBody {
        serde_json::from_value(value).unwrap()
    }

    fn place(location: &str, capabilities: &[&str]) -> Place {
        (location.to_owned(), Some(capabilities.iter().map(|capability| (*capability).to_owned()).collect()))
    }

    fn codes(warnings: &[ScheduleWarning]) -> Vec<&str> {
        warnings.iter().map(|warning| warning.code.as_str()).collect()
    }

    async fn tenant(db: &DatabaseConnection, name: &str) -> i32 {
        tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db).await.unwrap().id
    }

    /// A test case with one revision, which is its head.
    async fn testcase(db: &DatabaseConnection, tenant_id: i32, name: &str) -> (Uuid, Uuid) {
        let (id, revision) = (Uuid::new_v4(), Uuid::new_v4());
        testcases::ActiveModel { id: ActiveValue::Set(id), tenant_id: ActiveValue::Set(tenant_id), name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db).await.unwrap();
        testcase_revisions::ActiveModel {
            id: ActiveValue::Set(revision),
            testcase_id: ActiveValue::Set(id),
            logic_sha256: ActiveValue::Set(vec![1; 32]),
            content_sha256: ActiveValue::Set(vec![2; 32]),
            archive: ActiveValue::Set(name.as_bytes().to_vec()),
            graph: ActiveValue::Set(json!({})),
            required_capabilities: ActiveValue::Set(vec!["browser".to_owned()]),
            size_bytes: ActiveValue::Set(1),
            origin: ActiveValue::Set(RevisionOrigin::Editor),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        testcases::Entity::update_many().col_expr(testcases::Column::HeadRevisionId, Expr::value(Some(revision))).filter(testcases::Column::Id.eq(id)).exec(db).await.unwrap();
        (id, revision)
    }

    async fn timeperiod(db: &DatabaseConnection, tenant_id: Option<i32>) -> i32 {
        timeperiods::ActiveModel {
            display_name: ActiveValue::Set("Office".to_owned()),
            object_name: ActiveValue::Set("office".to_owned()),
            ranges: ActiveValue::Set(json!({})),
            hash: ActiveValue::Set(String::new()),
            tenant_id: ActiveValue::Set(tenant_id),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
        .id
    }

    async fn runner(db: &DatabaseConnection, name: &str, tenant_id: i32, location: &str, capabilities: &[&str]) -> i64 {
        let (runner, _) = runners::create(db, NewRunner { name, tenant_id, location, slots: 1, created_by: None }).await.unwrap();
        let capabilities: Vec<String> = capabilities.iter().map(|capability| (*capability).to_owned()).collect();
        runners::seen(db, runner.id, "2.9.1", None, &capabilities, None).await.unwrap();
        runner.id
    }

    #[test]
    fn a_schedule_body_has_a_positive_interval_a_safe_location_and_named_parameters() {
        let id = Uuid::new_v4();
        let read = |value: Value| serde_json::from_value::<ScheduleBody>(value).map_err(|error| error.to_string());
        let defaults = read(json!({"testcase_id": id, "interval_minutes": 5})).unwrap();
        assert_eq!((defaults.revision_id, defaults.timeperiod_id, defaults.location, defaults.enabled), (None, None, None, true));
        assert!(defaults.parameters.into_inner().is_empty());
        let full = read(json!({"testcase_id": id, "interval_minutes": 1, "location": "local", "enabled": false, "parameters": {"city": "Rome", "tries": [1, 2]}})).unwrap();
        assert_eq!((full.location.map(PlaceLocation::into_inner).as_deref(), full.parameters.into_inner()["tries"].clone()), (Some("local"), json!([1, 2])));

        for interval in [json!(0), json!(-5), json!(i64::from(i32::MAX) + 1), json!("5")] {
            assert!(read(json!({"testcase_id": id, "interval_minutes": interval})).is_err(), "{interval}");
        }
        assert!(read(json!({"testcase_id": id})).unwrap_err().contains("interval_minutes"));
        assert!(read(json!({"testcase_id": id, "interval_minutes": 5, "location": "rome west"})).unwrap_err().contains("A location has"));
        assert!(read(json!({"testcase_id": id, "interval_minutes": 5, "parameters": {"": 1}})).unwrap_err().contains("A parameter name"));
        assert!(read(json!({"testcase_id": id, "interval_minutes": 5, "parameters": {"big": "x".repeat(64 * 1024)}})).unwrap_err().contains("64 KiB"));
        assert!(read(json!({"testcase_id": id, "interval_minutes": 5, "parameters": ["city"]})).is_err());
        assert!(read(json!({"testcase_id": id, "interval_minutes": 5, "tenant_id": 2})).unwrap_err().contains("unknown field"));
    }

    #[test]
    fn saving_warns_when_runs_may_go_to_several_locations_or_to_no_place() {
        let browser = ["browser".to_owned()];
        let rome = place("rome", &["browser"]);
        assert!(warnings(&[rome.clone(), place("rome", &[])], None, &browser).is_empty());

        // Two labels and no location: the durations of the runs are not comparable.
        let two = [rome.clone(), place("oslo", &["browser"])];
        let unset = warnings(&two, None, &browser);
        assert_eq!(codes(&unset), ["location_unset"]);
        assert!(unset[0].message.contains("2 locations (oslo, rome)"));
        assert!(warnings(&two, Some("oslo"), &browser).is_empty());

        // No place at the location, or no place at all.
        let nowhere = warnings(&two, Some("paris"), &browser);
        assert_eq!((codes(&nowhere), nowhere[0].message.as_str()), (vec!["no_runner_available"], "No place can run this test case at the location \"paris\"."));
        assert_eq!(codes(&warnings(&[], None, &browser)), ["no_runner_available"]);

        // A capability that no allowed place has; the place that lacks least names it.
        let desktop = ["browser".to_owned(), "desktop".to_owned()];
        let missing = warnings(&[rome.clone(), place("rome", &[])], Some("rome"), &desktop);
        assert_eq!((codes(&missing), missing[0].message.as_str()), (vec!["capability_missing"], "No place at the location \"rome\" has what this test case needs: desktop."));
        // The local slots, whose capabilities are not known, are not counted as lacking any.
        assert!(warnings(&[(LOCAL.to_owned(), None)], None, &desktop).is_empty());
        assert_eq!(codes(&warnings(&[(LOCAL.to_owned(), None), rome], None, &desktop)), ["location_unset"]);

        // A browser engine lacks only at a place that states other engines.
        let firefox = ["browser".to_owned(), "browser:firefox".to_owned()];
        let engines = warnings(&[place("rome", &["browser", "browser:chromium"])], None, &firefox);
        assert_eq!(codes(&engines), ["capability_missing"]);
        assert!(engines[0].message.starts_with("No runner of the tenant has the browser Firefox. An administrator can add it"), "{}", engines[0].message);
        assert!(warnings(&[place("rome", &["browser", "network"])], None, &firefox).is_empty());
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_schedule_is_saved_only_with_what_its_tenant_has_and_seen_only_by_it() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (ours, others) = (tenant(db, "ours").await, tenant(db, "others").await);
        let ((login, login_head), (search, _), (theirs, _)) = (testcase(db, ours, "login").await, testcase(db, ours, "search").await, testcase(db, others, "theirs").await);
        let (office, their_office, global) = (timeperiod(db, Some(ours)).await, timeperiod(db, Some(others)).await, timeperiod(db, None).await);
        let none = Capacity::default();

        let created = save(db, ours, None, body(json!({"testcase_id": login, "revision_id": login_head, "interval_minutes": 5, "timeperiod_id": office, "location": "rome", "parameters": {"city": "Rome"}})), &none).await.unwrap();
        let schedule = created.schedule;
        assert_eq!((schedule.testcase_id, schedule.revision_id, schedule.timeperiod_id, schedule.location.as_deref()), (login, Some(login_head), Some(office), Some("rome")));
        assert_eq!((schedule.enabled, schedule.parameters.clone(), schedule.next_run_at), (true, json!({"city": "Rome"}), None));
        // No runner exists: the runs would fail, and the save says so.
        assert_eq!(codes(&created.warnings), ["no_runner_available"]);

        // Reading it says the same, and says the new state after a runner came, without a save.
        assert_eq!(codes(&read(db, ours, schedule.id, &none).await.unwrap().warnings), ["no_runner_available"]);
        runner(db, "rome-1", ours, "rome", &["browser"]).await;
        let seen = read(db, ours, schedule.id, &none).await.unwrap();
        assert_eq!((seen.schedule.id, seen.schedule.parameters.clone(), seen.warnings.len()), (schedule.id, json!({"city": "Rome"}), 0));

        // A test case, a revision or a timeperiod that is not of the tenant is refused.
        let unknown = |value: Value| save(db, ours, None, body(value), &none);
        assert_eq!(refused(unknown(json!({"testcase_id": theirs, "interval_minutes": 5})).await), (StatusCode::UNPROCESSABLE_ENTITY, "testcase_unknown"));
        assert_eq!(refused(unknown(json!({"testcase_id": search, "revision_id": login_head, "interval_minutes": 5})).await), (StatusCode::UNPROCESSABLE_ENTITY, "testcase_unknown"));
        for timeperiod_id in [their_office, global, i32::MAX] {
            assert_eq!(refused(unknown(json!({"testcase_id": login, "interval_minutes": 5, "timeperiod_id": timeperiod_id})).await), (StatusCode::UNPROCESSABLE_ENTITY, "timeperiod_unknown"));
        }
        testcases::Entity::update_many().col_expr(testcases::Column::DeletedAt, Expr::current_timestamp()).filter(testcases::Column::Id.eq(search)).exec(db).await.unwrap();
        assert_eq!(refused(unknown(json!({"testcase_id": search, "interval_minutes": 5})).await), (StatusCode::UNPROCESSABLE_ENTITY, "testcase_unknown"));

        // Another tenant does not see, change, run or delete it.
        assert!(schedules::list(db, others, 0, 10).await.unwrap().is_empty());
        assert!(schedules::find(db, others, schedule.id).await.unwrap().is_none());
        assert_eq!(refused(read(db, others, schedule.id, &none).await), (StatusCode::NOT_FOUND, "not_found"));
        assert_eq!(refused(save(db, others, Some(schedule.id), body(json!({"testcase_id": theirs, "interval_minutes": 5})), &none).await), (StatusCode::NOT_FOUND, "not_found"));
        assert_eq!(refused(run_now_of(db, others, schedule.id).await), (StatusCode::NOT_FOUND, "not_found"));
        assert!(!schedules::delete(db, others, schedule.id).await.unwrap());

        // A change sets every field. A shorter interval counts from the last run.
        // The database keeps microseconds.
        let last = (Utc::now() - chrono::Duration::minutes(30)).trunc_subsecs(6);
        let mut ran: schedule_rows::ActiveModel = schedule_rows::Entity::find_by_id(schedule.id).one(db).await.unwrap().unwrap().into();
        (ran.last_run_at, ran.next_run_at) = (ActiveValue::Set(Some(last)), ActiveValue::Set(Some(last + chrono::Duration::minutes(5))));
        ran.update(db).await.unwrap();
        let changed = save(db, ours, Some(schedule.id), body(json!({"testcase_id": login, "interval_minutes": 60, "enabled": false})), &none).await.unwrap().schedule;
        assert_eq!((changed.revision_id, changed.timeperiod_id, changed.location, changed.enabled, changed.parameters), (None, None, None, false, json!({})));
        assert_eq!((changed.last_run_at, changed.next_run_at), (Some(last), Some(last + chrono::Duration::minutes(60))));
        // The same interval leaves the next time alone.
        let same = save(db, ours, Some(schedule.id), body(json!({"testcase_id": login, "interval_minutes": 60})), &none).await.unwrap().schedule;
        assert_eq!(same.next_run_at, changed.next_run_at);
        assert_eq!(refused(save(db, ours, Some(i64::MAX), body(json!({"testcase_id": login, "interval_minutes": 5})), &none).await), (StatusCode::NOT_FOUND, "not_found"));

        let second = save(db, ours, None, body(json!({"testcase_id": login, "interval_minutes": 5})), &none).await.unwrap().schedule.id;
        let paging: Paging = serde_json::from_value(json!({"limit": 1})).unwrap();
        let (page, next_offset) = paging.cut(schedules::list(db, ours, paging.offset(), paging.rows()).await.unwrap());
        assert_eq!((page[0].id, next_offset), (schedule.id, Some(1)));
        assert_eq!(schedules::list(db, ours, 1, 10).await.unwrap()[0].id, second);

        assert!(schedules::delete(db, ours, schedule.id).await.unwrap());
        assert!(!schedules::delete(db, ours, schedule.id).await.unwrap());
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn the_places_of_a_tenant_are_its_runners_and_the_local_slots() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (ours, others) = (tenant(db, "ours").await, tenant(db, "others").await);
        let (login, _) = testcase(db, ours, "login").await;
        runner(db, "rome-1", ours, "rome", &["browser"]).await;
        runner(db, "bare-1", ours, "default", &[]).await;
        runner(db, "oslo-1", others, "oslo", &["browser"]).await;
        let gone = runner(db, "paris-1", ours, "paris", &["browser"]).await;
        runners::revoke(db, gone).await.unwrap();

        assert_eq!(labels(&places(db, ours, &Capacity::default()).await.unwrap()), ["default", "rome"]);
        assert_eq!(labels(&places(db, others, &Capacity { local_slots: 2, runners: Vec::new() }).await.unwrap()), ["local", "oslo"]);

        // Two labels: a schedule without a location warns; at a location where only a runner
        // without the browser is, the browser is missing.
        let warned = save(db, ours, None, body(json!({"testcase_id": login, "interval_minutes": 5})), &Capacity::default()).await.unwrap();
        assert_eq!(codes(&warned.warnings), ["location_unset"]);
        let lacking = save(db, ours, None, body(json!({"testcase_id": login, "interval_minutes": 5, "location": "default"})), &Capacity::default()).await.unwrap();
        assert_eq!(codes(&lacking.warnings), ["capability_missing"]);
        // The revoked runner is no place: its location has none.
        let revoked = save(db, ours, None, body(json!({"testcase_id": login, "interval_minutes": 5, "location": "paris"})), &Capacity::default()).await.unwrap();
        assert_eq!(codes(&revoked.warnings), ["no_runner_available"]);
        assert!(save(db, ours, None, body(json!({"testcase_id": login, "interval_minutes": 5, "location": "rome"})), &Capacity::default()).await.unwrap().warnings.is_empty());

        // A runner that states its browser engines lacks the one of the test case that it does
        // not have; a runner that states none is not counted as lacking it.
        runner(db, "milan-1", ours, "milan", &["browser", "browser:chromium"]).await;
        let firefox = vec!["browser".to_owned(), "browser:firefox".to_owned()];
        testcase_revisions::Entity::update_many().col_expr(testcase_revisions::Column::RequiredCapabilities, Expr::value(firefox)).filter(testcase_revisions::Column::TestcaseId.eq(login)).exec(db).await.unwrap();
        let milan = save(db, ours, None, body(json!({"testcase_id": login, "interval_minutes": 5, "location": "milan"})), &Capacity::default()).await.unwrap();
        assert_eq!(codes(&milan.warnings), ["capability_missing"]);
        assert!(milan.warnings[0].message.starts_with("No runner of the tenant at the location \"milan\" has the browser Firefox."), "{}", milan.warnings[0].message);
        assert!(save(db, ours, None, body(json!({"testcase_id": login, "interval_minutes": 5, "location": "rome"})), &Capacity::default()).await.unwrap().warnings.is_empty());
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn run_now_queues_what_the_schedule_runs_also_while_its_run_waits() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let ours = tenant(db, "ours").await;
        let (login, head) = testcase(db, ours, "login").await;
        let schedule = save(db, ours, None, body(json!({"testcase_id": login, "revision_id": head, "interval_minutes": 5, "location": "rome", "parameters": {"city": "Rome"}})), &Capacity::default()).await.unwrap().schedule.id;

        let ask = run_now_of(db, ours, schedule).await.unwrap();
        assert_eq!((ask.tenant_id, ask.testcase_id, ask.revision_id, ask.location.as_deref(), ask.arguments.get("city")), (ours, login, Some(head), Some("rome"), Some(&json!("Rome"))));
        // The web server sends it to the orchestrator as JSON.
        let sent: RunNow = serde_json::from_value(serde_json::to_value(&ask).unwrap()).unwrap();

        // The scheduler of the orchestrator, with no place: the runs wait in its queue.
        let pool: Places = RunnerPool::new(0, Vec::new());
        let settings = Settings { tick: Duration::from_secs(3600), time_limit: Duration::from_secs(60), store_screenshots: true };
        let (_store, store) = TempStore::new();
        let (scheduler, _ended) = Scheduler::new(db.clone(), Secrets::new(store), pool, Box::new(|| 0_usize), settings);
        let (status, Json(first)) = queued(scheduler.run_now(sent).await.unwrap(), NOT_RUNNABLE).unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        // The request says that the run waits, to its tenant only.
        assert_eq!(scheduler.requests().status(first.request_id, ours).map(|status| status.state), Some(RequestState::Queued));
        assert_eq!(scheduler.requests().status(first.request_id, ours + 1), None);
        // A second one is not refused because the first one waits.
        let (_, Json(second)) = queued(scheduler.run_now(run_now_of(db, ours, schedule).await.unwrap()).await.unwrap(), NOT_RUNNABLE).unwrap();
        assert_ne!(first.request_id, second.request_id);
        assert_eq!(scheduler.status().waiting, 2);

        // A test case runs once without a schedule: its head, at any place or at a location of
        // the tenant.
        let local = Capacity { local_slots: 1, ..Capacity::default() };
        let once = run_once_of(db, ours, login, None, None).await.unwrap();
        assert_eq!((once.testcase_id, once.revision_id, once.location.as_deref(), once.arguments.is_empty()), (login, None, None, true));
        assert_eq!(run_once_of(db, ours, login, Some(LOCAL.to_owned()), Some(&local)).await.unwrap().location.as_deref(), Some(LOCAL));
        assert_eq!(refused(run_once_of(db, ours, login, Some("oslo".to_owned()), Some(&local)).await), (StatusCode::UNPROCESSABLE_ENTITY, "location_unknown"));
        assert_eq!(queued(scheduler.run_now(once).await.unwrap(), TESTCASE_NOT_RUNNABLE).unwrap().0, StatusCode::ACCEPTED);
        let others = tenant(db, "others").await;
        assert_eq!(refused(run_once_of(db, others, login, None, None).await), (StatusCode::NOT_FOUND, "not_found"));

        // The test case was deleted: the schedule stays, and cannot run; nor can the test case.
        testcases::Entity::update_many().col_expr(testcases::Column::DeletedAt, Expr::current_timestamp()).filter(testcases::Column::Id.eq(login)).exec(db).await.unwrap();
        assert_eq!(refused(queued(scheduler.run_now(run_now_of(db, ours, schedule).await.unwrap()).await.unwrap(), NOT_RUNNABLE)), (StatusCode::CONFLICT, "testcase_unavailable"));
        let deleted = run_once_of(db, ours, login, None, None).await.unwrap();
        assert_eq!(refused(queued(scheduler.run_now(deleted).await.unwrap(), TESTCASE_NOT_RUNNABLE)), (StatusCode::CONFLICT, "testcase_unavailable"));
        assert_eq!(refused(queued(Asked::QueueFull, NOT_RUNNABLE)), (StatusCode::SERVICE_UNAVAILABLE, "queue_full"));
        database.drop().await;
    }
}
