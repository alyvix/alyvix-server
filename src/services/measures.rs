// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Ingestion and queries of the test case measures.

use axum::http::StatusCode;
use chrono::{Local, NaiveDateTime, TimeZone};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, TransactionTrait};
use serde_json::{Map, Value, json};

use crate::db::performances::{self, MeasureSelection, RunsFilter};
use crate::entities::{tenants, testcases, timeperiods};
use crate::error::{AppError, AppResult};
use crate::integrations::timeperiods::{TimeperiodVerdict, evaluate_now};
use crate::repositories;
use crate::repositories::storage;
use crate::schemas::catalog::{Measures, RunsPage};

const MEASURES_DATE_FORMAT: &str = "%Y%m%d%H%M%S";
/// Upper bound used when the end date is missing or invalid (no measure is that far in the future).
const MAX_TIMESTAMP_NS: i64 = i64::MAX;

/// A `YYYYMMDDhhmmss` local date as Unix time in nanoseconds; `default` when missing or invalid.
fn timestamp_ns(value: Option<&str>, default: i64) -> i64 {
    NaiveDateTime::parse_from_str(value.unwrap_or_default(), MEASURES_DATE_FORMAT)
        .ok()
        .and_then(|naive| Local.from_local_datetime(&naive).earliest())
        .and_then(|local| local.timestamp().checked_mul(1_000_000_000))
        .unwrap_or(default)
}

/// Store the measures and count their pictures in the storage of `tenant_id`; return `false`
/// when they are discarded (outside of the timeperiod). A tenant without room under its storage
/// quota (`default_quota_mb` when it has none of its own) keeps its measures, which do not count,
/// and loses only their pictures.
pub async fn ingest(
    db: &DatabaseConnection,
    testcase_id: i32,
    tenant_id: Option<i32>,
    default_quota_mb: u32,
    performances: &[Map<String, Value>],
) -> AppResult<bool> {
    let timeperiod = match testcases::Entity::find_by_id(testcase_id).one(db).await? {
        Some(testcases::Model {
            timeperiod_id: Some(timeperiod_id),
            ..
        }) => {
            timeperiods::Entity::find()
                .filter(timeperiods::Column::Id.eq(timeperiod_id))
                .one(db)
                .await?
        }
        _ => None,
    };
    if let Some(timeperiod) = timeperiod {
        match evaluate_now(&timeperiod.display_name, &timeperiod.object_name, &timeperiod.ranges) {
            Err(error) => {
                tracing::error!(class_name = "MeasuresService", "{error}");
                return Err(AppError::api(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"success": false}),
                ));
            }
            Ok(TimeperiodVerdict::Outside) => return Ok(false),
            Ok(TimeperiodVerdict::Inside) => {}
        }
    }
    if performances.is_empty() {
        return Ok(true);
    }
    let mut rows: Vec<performances::Row> = performances.iter().map(performances::coerce_row).collect();
    if let Some(tenant_id) = tenant_id
        && let Err(full) = storage::room(db, tenant_id, default_quota_mb).await?
    {
        rows.iter_mut().for_each(performances::drop_pictures);
        crate::services::storage::pictures_dropped(tenant_id, full);
    }
    let picture_bytes = rows.iter().map(performances::picture_bytes).sum();
    let transaction = db.begin().await?;
    performances::ensure_table(&transaction, testcase_id).await?;
    performances::insert_rows(&transaction, testcase_id, rows).await?;
    if let Some(tenant_id) = tenant_id {
        storage::add(&transaction, tenant_id, picture_bytes).await?;
    }
    transaction.commit().await?;
    Ok(true)
}

async fn testcase_tags(db: &DatabaseConnection, tenant: &tenants::Model, testcase_id: i32) -> AppResult<Value> {
    repositories::testcases::list_with_tags(db, Some(tenant.id), Some(testcase_id))
        .await?
        .into_iter()
        .next()
        .map(|testcase| testcase.tags)
        .ok_or_else(AppError::not_found)
}

pub struct MeasuresRequest<'a> {
    pub runcode: Option<&'a str>,
    pub date_from: Option<&'a str>,
    pub date_to: Option<&'a str>,
    pub include_screenshots: bool,
    pub max_payload_bytes: f64,
}

pub async fn measures(
    db: &DatabaseConnection,
    tenant: &tenants::Model,
    testcase_id: i32,
    request: MeasuresRequest<'_>,
) -> AppResult<Measures> {
    if request.runcode.is_none() && request.date_from.is_none() && request.date_to.is_some() {
        return Err(AppError::api(StatusCode::BAD_REQUEST, json!({"error": "bad request"})));
    }
    let tags = testcase_tags(db, tenant, testcase_id).await?;

    let mut selection: Option<MeasureSelection> = None;
    if performances::exists(db, testcase_id).await? {
        selection = if let Some(runcode) = request.runcode {
            Some(performances::by_runcode(db, testcase_id, runcode, request.include_screenshots).await?)
        } else if request.date_from.is_some() {
            performances::by_time_range(
                db,
                testcase_id,
                timestamp_ns(request.date_from, 0),
                timestamp_ns(request.date_to, MAX_TIMESTAMP_NS),
                request.include_screenshots,
            )
            .await?
        } else {
            let agent_ids = repositories::agents::enabled_agent_ids(db, testcase_id, Some(tenant.id)).await?;
            performances::last_runs(db, testcase_id, &agent_ids, tenant.id, request.include_screenshots).await?
        };
    }

    let mut values = Vec::new();
    if let Some(selection) = selection {
        if selection.size_bytes as f64 > request.max_payload_bytes {
            return Err(AppError::api(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "max payload reached"}),
            ));
        }
        values = selection.fetch(db).await?;
    }
    Ok(Measures {
        test_case_tags: tags,
        values,
    })
}

pub async fn runs(
    db: &DatabaseConnection,
    tenant: &tenants::Model,
    testcase_id: i32,
    page: i64,
    pagelen: i64,
    failures_only: bool,
    agent_id: Option<i32>,
) -> AppResult<RunsPage> {
    let tags = testcase_tags(db, tenant, testcase_id).await?;
    let (total, values) = if performances::exists(db, testcase_id).await? {
        let filter = RunsFilter {
            failures_only,
            agent_id,
            tenant_id: tenant.id,
        };
        performances::runs_page(db, testcase_id, page, pagelen, &filter).await?
    } else {
        (0, Vec::new())
    };
    Ok(RunsPage {
        values,
        page,
        pagelen,
        total_pages: total / pagelen + i64::from(total % pagelen != 0),
        size: total,
        test_case_tags: tags,
    })
}

#[cfg(test)]
mod tests {
    use super::timestamp_ns;

    #[test]
    fn invalid_dates_use_the_default() {
        assert_eq!(timestamp_ns(None, 7), 7);
        assert_eq!(timestamp_ns(Some("2024"), 7), 7);
        assert_ne!(timestamp_ns(Some("20240101120000"), 7), 7);
    }
}
