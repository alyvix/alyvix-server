// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `/{tenant_name}/testcases/{testcase_id}/measures`: the measures of the runs of a test case.
//! Viewers read.
//!
//! A measure is an item of the definition (`item_ref`: a graph, a group, a node or a detail), the
//! same in every run, also after a rename. Its spans are read for a range of starts, the last 24
//! hours when the query gives none, so PostgreSQL reads only the partitions of the months of the
//! range. A deleted test case still shows its measures.

use std::ops::Range;

use axum::Json;
use axum::extract::State;
use chrono::{DateTime, Utc};
use sea_orm::ConnectionTrait;
use uuid::Uuid;

use super::error::{ApiError, ApiResult};
use super::testcases::TestcasePath;
use crate::alpha::repositories::{runs, testcases};
use crate::alpha::schemas::{ErrorBody, MeasureItem, MeasurePage, MeasureQuery, MeasureSummaryPage, MeasureSummaryQuery, Paging};
use crate::api::extract::{Read, Tenant, ValidPath, ValidQuery};
use crate::state::AppState;

async fn points(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid, item: &MeasureItem, range: Range<DateTime<Utc>>, paging: &Paging) -> ApiResult<MeasurePage> {
    if !testcases::owned(db, tenant_id, testcase_id).await? {
        return Err(ApiError::not_found());
    }
    let rows = runs::trend(db, tenant_id, testcase_id, item.as_str(), &range, paging.offset(), paging.rows()).await?;
    let (points, next_offset) = paging.cut(rows);
    Ok(MeasurePage { from: range.start, to: range.end, points, next_offset })
}

async fn summary(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid, range: Range<DateTime<Utc>>, paging: &Paging) -> ApiResult<MeasureSummaryPage> {
    if !testcases::owned(db, tenant_id, testcase_id).await? {
        return Err(ApiError::not_found());
    }
    let rows = runs::summary(db, tenant_id, testcase_id, &range, paging.offset(), paging.rows()).await?;
    let (measures, next_offset) = paging.cut(rows);
    Ok(MeasureSummaryPage { from: range.start, to: range.end, measures, next_offset })
}

#[utoipa::path(
    get, path = "/{tenant_name}/testcases/{testcase_id}/measures", tag = "measures", summary = "The trend of one measure: its spans in the runs of a time range, the oldest run first",
    description = "Without `from` and `to` the range is the 24 hours before now; without `from` it is the 24 hours before `to`. The answer says the range it read.",
    params(("tenant_name" = String, Path), ("testcase_id" = Uuid, Path), MeasureQuery),
    responses((status = 200, body = MeasurePage), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 422, body = ErrorBody))
)]
pub async fn list_measure_points(scope: Tenant<Read>, ValidPath(path): ValidPath<TestcasePath>, ValidQuery(query): ValidQuery<MeasureQuery>, State(state): State<AppState>) -> ApiResult<Json<MeasurePage>> {
    let (item, range, paging) = query.split(Utc::now());
    Ok(Json(points(&state.db, scope.tenant.id, path.testcase_id, &item, range, &paging).await?))
}

#[utoipa::path(
    get, path = "/{tenant_name}/testcases/{testcase_id}/measures/summary", tag = "measures", summary = "The numbers of every measure of a test case in a time range: counts by status, durations and percentiles",
    description = "The durations are of the spans that were executed. Without `from` and `to` the range is the 24 hours before now; without `from` it is the 24 hours before `to`.",
    params(("tenant_name" = String, Path), ("testcase_id" = Uuid, Path), MeasureSummaryQuery),
    responses((status = 200, body = MeasureSummaryPage), (status = 401, body = ErrorBody), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 422, body = ErrorBody))
)]
pub async fn summarise_measures(scope: Tenant<Read>, ValidPath(path): ValidPath<TestcasePath>, ValidQuery(query): ValidQuery<MeasureSummaryQuery>, State(state): State<AppState>) -> ApiResult<Json<MeasureSummaryPage>> {
    let (range, paging) = query.split(Utc::now());
    Ok(Json(summary(&state.db, scope.tenant.id, path.testcase_id, range, &paging).await?))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use alyvix_format::{Archive, Limits};
    use axum::http::StatusCode;
    use chrono::TimeZone;
    use sea_orm::{ActiveModelTrait, ActiveValue, DatabaseConnection};
    use serde_json::json;

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::alpha::entities::enums::{RunTrigger, SpanStatus};
    use crate::alpha::ingest::report::{Report, read};
    use crate::alpha::ingest::store::{Origin, store};
    use crate::db::statement;
    use crate::entities::tenants;

    /// The times and the status of the node `n2` in the report of the fixtures.
    const N2: &str = r#""wall_us":10001000,"duration_us":10000000,"timing_source":"wall","status":"timed_out""#;

    /// The report of the fixtures as another run that started at `started_at`. The node `n2` has
    /// the name and the times given: the first time is its span, each further time one more span
    /// of it in a loop.
    fn report(started_at: &str, name: &str, times: &[(i64, &str)]) -> Report {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../alyvix-alpha/alyvix/spec/fixtures/archives/portal_login_timeout.report.alyvix");
        let mut archive = Archive::read(&std::fs::read(path).unwrap(), &Limits::default()).unwrap();
        let mut manifest = archive.report_manifest().unwrap();
        manifest.run_id = Uuid::new_v4();
        archive.set_report_manifest(&manifest).unwrap();
        let run = String::from_utf8(archive.get("run.json").unwrap().to_vec()).unwrap().replace("2026-12-03T08:20:00.000Z", started_at);
        archive.insert("run.json", run.into_bytes()).unwrap();
        let (duration, status) = times[0];
        let first = format!(r#""wall_us":{duration},"duration_us":{duration},"timing_source":"wall","status":"{status}""#);
        let mut spans = String::from_utf8(archive.get("spans.jsonl").unwrap().to_vec()).unwrap().replace(N2, &first).replace(r#""name":"open_login""#, &format!(r#""name":"{name}""#));
        for (index, (duration, status)) in times.iter().enumerate().skip(1) {
            let span_id = 7 + index;
            spans.push_str(&format!(
                r#"{{"span_id":{span_id},"parent_span_id":3,"kind":"node","ref":{{"graph":"main","node":"n2"}},"name":"{name}","iteration":[{index}],"start_offset_us":0,"wall_us":{duration},"duration_us":{duration},"timing_source":"wall","status":"{status}"}}"#
            ));
            spans.push('\n');
        }
        archive.insert("spans.jsonl", spans.into_bytes()).unwrap();
        read(&archive.to_bytes().unwrap(), &Limits::default()).unwrap()
    }

    fn at(year: i32, month: u32, day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, month, day, hour, 0, 0).unwrap()
    }

    fn page(limit: u64, offset: u64) -> Paging {
        serde_json::from_value(json!({"limit": limit, "offset": offset})).unwrap()
    }

    fn item(value: &str) -> MeasureItem {
        MeasureItem::try_from(value.to_owned()).unwrap()
    }

    fn refused<T: std::fmt::Debug>(result: ApiResult<T>) -> (StatusCode, &'static str) {
        let error = result.expect_err("refused");
        (error.status, error.code)
    }

    fn close(value: Option<f64>, expected: f64) -> bool {
        value.is_some_and(|value| (value - expected).abs() < 1e-3)
    }

    /// Two tenants; the first one has the test case of the fixture and four runs of it: three in
    /// December, the last one with another name of `n2`, and one in October.
    async fn tenants_and_runs(db: &DatabaseConnection) -> (i32, i32, Uuid, Vec<Uuid>) {
        let mut ids = Vec::new();
        for name in ["ours", "others"] {
            ids.push(tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db).await.unwrap().id);
        }
        let reports = [
            report("2026-12-03T08:20:00.000Z", "open_login", &[(1_000_000, "ok")]),
            report("2026-12-03T09:00:00.000Z", "open_login", &[(2_000_000, "ok"), (4_000_000, "warning")]),
            report("2026-12-03T10:00:00.000Z", "open login page", &[(10_000_000, "timed_out")]),
            report("2026-10-15T00:00:00.000Z", "open_login", &[(99_000_000, "failed")]),
        ];
        let testcase_id = reports[0].manifest.testcase_id;
        let testcase = crate::alpha::entities::testcases::ActiveModel { id: ActiveValue::Set(testcase_id), tenant_id: ActiveValue::Set(ids[0]), name: ActiveValue::Set("portal_login".to_owned()), ..Default::default() };
        testcase.insert(db).await.unwrap();
        let origin = Origin { tenant_id: ids[0], trigger: RunTrigger::Schedule, schedule_id: None, server_id: "server-1", runner_id: None, location: None };
        let mut runs = Vec::new();
        for report in reports {
            runs.push(store(db, &origin, None, report, at(2026, 1, 1, 0)..=at(2027, 1, 1, 0)).await.unwrap());
        }
        (ids[0], ids[1], testcase_id, runs)
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn the_trend_of_a_measure_has_a_point_for_each_time_it_ran_only_in_its_tenant() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (ours, others, testcase_id, runs) = tenants_and_runs(db).await;
        let december = at(2026, 12, 1, 0)..at(2027, 1, 1, 0);
        let n2 = item("main/node/n2");

        let trend = points(db, ours, testcase_id, &n2, december.clone(), &page(500, 0)).await.unwrap();
        assert_eq!((trend.from, trend.to, trend.next_offset), (december.start, december.end, None));
        let seen = trend.points.iter().map(|point| (point.run_id, point.span_id, point.iteration.clone(), point.duration_us, point.status)).collect::<Vec<_>>();
        assert_eq!(
            seen,
            [
                (runs[0], 4, vec![], Some(1_000_000), SpanStatus::Ok),
                (runs[1], 4, vec![], Some(2_000_000), SpanStatus::Ok),
                (runs[1], 8, vec!["1".to_owned()], Some(4_000_000), SpanStatus::Warning),
                (runs[2], 4, vec![], Some(10_000_000), SpanStatus::TimedOut),
            ]
        );
        let first = &trend.points[0];
        assert_eq!((first.started_at, first.name.as_str(), first.warning_ms, first.critical_ms, first.timeout_ms), (at(2026, 12, 3, 8) + chrono::Duration::minutes(20), "open_login", Some(2000.0), Some(4000.0), Some(10000.0)));
        assert_eq!(trend.points[3].name, "open login page");
        // Pages, a range that holds October too, and `to` that is not included.
        let paged = points(db, ours, testcase_id, &n2, december.clone(), &page(3, 0)).await.unwrap();
        assert_eq!((paged.points.len(), paged.next_offset), (3, Some(3)));
        assert_eq!(points(db, ours, testcase_id, &n2, december.clone(), &page(3, 3)).await.unwrap().points[0].run_id, runs[2]);
        let year = points(db, ours, testcase_id, &n2, at(2026, 1, 1, 0)..at(2027, 1, 1, 0), &page(500, 0)).await.unwrap();
        assert_eq!((year.points.len(), year.points[0].run_id, year.points[0].status), (5, runs[3], SpanStatus::Failed));
        let hour = points(db, ours, testcase_id, &n2, at(2026, 12, 3, 9)..at(2026, 12, 3, 10), &page(500, 0)).await.unwrap();
        assert!(hour.points.iter().all(|point| point.run_id == runs[1]) && hour.points.len() == 2);
        // A span that was not executed has a point without a duration; an item that no run has, none.
        let n3 = points(db, ours, testcase_id, &item("main/node/n3"), december.clone(), &page(500, 0)).await.unwrap();
        assert!(n3.points.len() == 3 && n3.points.iter().all(|point| point.duration_us.is_none() && point.status == SpanStatus::NotExecuted));
        assert!(points(db, ours, testcase_id, &item("main/node/n9"), december.clone(), &page(500, 0)).await.unwrap().points.is_empty());

        // A deleted test case still shows its measures.
        db.execute_raw(statement("UPDATE alpha.testcases SET deleted_at = now() WHERE id = $1", [testcase_id.into()])).await.unwrap();
        assert_eq!(points(db, ours, testcase_id, &n2, december.clone(), &page(500, 0)).await.unwrap().points.len(), 4);

        // Another tenant sees none of it; neither does anybody for a test case that does not exist.
        assert_eq!(refused(points(db, others, testcase_id, &n2, december.clone(), &page(500, 0)).await), (StatusCode::NOT_FOUND, "not_found"));
        assert_eq!(refused(points(db, ours, Uuid::new_v4(), &n2, december.clone(), &page(500, 0)).await), (StatusCode::NOT_FOUND, "not_found"));
        assert!(runs::trend(db, others, testcase_id, "main/node/n2", &december, 0, 10).await.unwrap().is_empty());
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn the_summary_counts_every_measure_and_computes_its_percentiles_only_in_its_tenant() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (ours, others, testcase_id, _) = tenants_and_runs(db).await;
        let december = at(2026, 12, 1, 0)..at(2027, 1, 1, 0);

        let all = summary(db, ours, testcase_id, december.clone(), &page(500, 0)).await.unwrap();
        let items: Vec<&str> = all.measures.iter().map(|measure| measure.item_ref.as_str()).collect();
        assert_eq!((items, all.next_offset), (vec!["exit", "fail", "main", "main/group/g1", "main/node/n2", "main/node/n3"], None));

        // The durations of n2 in December: 1, 2, 4 and 10 seconds. By hand, with the rank
        // p * (4 - 1) between two of them: p50 = 2 + 0.5 * 2, p90 = 4 + 0.7 * 6, p95 = 4 + 0.85 * 6,
        // p99 = 4 + 0.97 * 6 seconds.
        let n2 = &all.measures[4];
        assert_eq!((n2.name.as_str(), n2.points, n2.ok, n2.warning, n2.critical, n2.failed, n2.timed_out, n2.not_executed), ("open login page", 4, 2, 1, 0, 0, 1, 0));
        assert_eq!((n2.min_us, n2.max_us), (Some(1_000_000), Some(10_000_000)));
        assert!(close(n2.avg_us, 4_250_000.0) && close(n2.p50_us, 3_000_000.0) && close(n2.p90_us, 8_200_000.0), "{n2:?}");
        assert!(close(n2.p95_us, 9_100_000.0) && close(n2.p99_us, 9_820_000.0), "{n2:?}");
        // Spans that were never executed are counted and have no duration.
        let n3 = &all.measures[5];
        assert_eq!((n3.points, n3.not_executed, n3.min_us, n3.max_us, n3.avg_us, n3.p50_us, n3.p99_us), (3, 3, None, None, None, None, None));
        let group = &all.measures[3];
        assert_eq!((group.name.as_str(), group.points, group.failed), ("Login", 3, 3));
        assert!(close(group.p50_us, 10_001_000.0) && close(group.p99_us, 10_001_000.0));

        // October has only its own run; pages of measures.
        let october = summary(db, ours, testcase_id, at(2026, 10, 1, 0)..at(2026, 11, 1, 0), &page(500, 0)).await.unwrap();
        let n2_october = october.measures.iter().find(|measure| measure.item_ref == "main/node/n2").unwrap();
        assert_eq!((n2_october.points, n2_october.failed, n2_october.max_us), (1, 1, Some(99_000_000)));
        let first = summary(db, ours, testcase_id, december.clone(), &page(2, 0)).await.unwrap();
        assert_eq!((first.measures.len(), first.next_offset), (2, Some(2)));
        let last = summary(db, ours, testcase_id, december.clone(), &page(2, 4)).await.unwrap();
        assert_eq!((last.measures[0].item_ref.as_str(), last.next_offset), ("main/node/n2", None));
        assert!(summary(db, ours, testcase_id, at(2026, 11, 1, 0)..at(2026, 12, 1, 0), &page(500, 0)).await.unwrap().measures.is_empty());

        // Another tenant sees none of it.
        assert_eq!(refused(summary(db, others, testcase_id, december.clone(), &page(500, 0)).await), (StatusCode::NOT_FOUND, "not_found"));
        assert!(runs::summary(db, others, testcase_id, &december, 0, 10).await.unwrap().is_empty());
        database.drop().await;
    }
}
