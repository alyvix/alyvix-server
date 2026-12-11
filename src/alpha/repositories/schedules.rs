// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The schedules: as the scheduler reads and moves them, what a run needs of its test case, and
//! as the API changes them. Every function of the API takes the tenant: a schedule of another
//! tenant is not found.

use chrono::{DateTime, Duration, Utc};
use sea_orm::sea_query::extension::postgres::PgExpr;
use sea_orm::sea_query::{Expr, NullOrdering};
use sea_orm::{ActiveModelTrait, ActiveValue, ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, Order, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect};
use serde::Deserialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::alpha::entities::{schedules, testcase_revisions, testcases};
use crate::entities::timeperiods;

/// What the API sets of a schedule. The checks against the tenant are made before.
pub struct Fields {
    pub testcase_id: Uuid,
    /// `None`: the head revision.
    pub revision_id: Option<Uuid>,
    pub interval_minutes: i32,
    pub timeperiod_id: Option<i32>,
    /// `None`: any place.
    pub location: Option<String>,
    pub enabled: bool,
    pub parameters: Map<String, Value>,
}

impl Fields {
    fn into_active(self) -> schedules::ActiveModel {
        schedules::ActiveModel {
            testcase_id: ActiveValue::Set(self.testcase_id),
            revision_id: ActiveValue::Set(self.revision_id),
            interval_minutes: ActiveValue::Set(self.interval_minutes),
            timeperiod_id: ActiveValue::Set(self.timeperiod_id),
            location: ActiveValue::Set(self.location),
            enabled: ActiveValue::Set(self.enabled),
            parameters: ActiveValue::Set(Value::Object(self.parameters)),
            ..Default::default()
        }
    }
}

/// The schedules of the tenant, the oldest first.
pub async fn list(db: &impl ConnectionTrait, tenant_id: i32, offset: u64, limit: u64) -> Result<Vec<schedules::Model>, DbErr> {
    schedules::Entity::find().filter(schedules::Column::TenantId.eq(tenant_id)).order_by_asc(schedules::Column::Id).offset(offset).limit(limit).all(db).await
}

/// A schedule of the tenant.
pub async fn find(db: &impl ConnectionTrait, tenant_id: i32, schedule_id: i64) -> Result<Option<schedules::Model>, DbErr> {
    schedules::Entity::find_by_id(schedule_id).filter(schedules::Column::TenantId.eq(tenant_id)).one(db).await
}

/// Whether the timeperiod is one of the tenant: the ones that the routes of the tenant in the other
/// versions show and change.
pub async fn timeperiod_of(db: &impl ConnectionTrait, tenant_id: i32, timeperiod_id: i32) -> Result<bool, DbErr> {
    let found = timeperiods::Entity::find_by_id(timeperiod_id).filter(timeperiods::Column::TenantId.eq(tenant_id)).count(db).await?;
    Ok(found > 0)
}

/// Stores a new schedule of the tenant. It never ran, so it is due at once.
pub async fn create(db: &impl ConnectionTrait, tenant_id: i32, fields: Fields) -> Result<schedules::Model, DbErr> {
    schedules::ActiveModel { tenant_id: ActiveValue::Set(tenant_id), ..fields.into_active() }.insert(db).await
}

/// Changes a schedule of the tenant. A new interval counts from the last run, so a shorter one
/// takes effect at once. `None`: no such schedule.
pub async fn update(db: &impl ConnectionTrait, tenant_id: i32, schedule_id: i64, fields: Fields) -> Result<Option<schedules::Model>, DbErr> {
    let Some(stored) = find(db, tenant_id, schedule_id).await? else {
        return Ok(None);
    };
    let interval = fields.interval_minutes;
    let mut changed = fields.into_active();
    if interval != stored.interval_minutes
        && let Some(last) = stored.last_run_at
    {
        changed.next_run_at = ActiveValue::Set(Some(last + Duration::minutes(i64::from(interval))));
    }
    let updated = schedules::Entity::update_many()
        .set(changed)
        .filter(schedules::Column::Id.eq(schedule_id))
        .filter(schedules::Column::TenantId.eq(tenant_id))
        .exec_with_returning(db)
        .await?;
    Ok(updated.into_iter().next())
}

/// Deletes a schedule of the tenant. Its runs stay, without it. `false`: no such schedule.
pub async fn delete(db: &impl ConnectionTrait, tenant_id: i32, schedule_id: i64) -> Result<bool, DbErr> {
    let deleted = schedules::Entity::delete_many().filter(schedules::Column::Id.eq(schedule_id)).filter(schedules::Column::TenantId.eq(tenant_id)).exec(db).await?;
    Ok(deleted.rows_affected > 0)
}

/// The enabled schedules whose time has come, the one that waited longest first. A schedule that
/// never ran is due at once.
pub async fn due(db: &impl ConnectionTrait, now: DateTime<Utc>, limit: u64) -> Result<Vec<schedules::Model>, DbErr> {
    schedules::Entity::find()
        .filter(schedules::Column::Enabled.eq(true))
        .filter(Condition::any().add(schedules::Column::NextRunAt.is_null()).add(schedules::Column::NextRunAt.lte(now)))
        .order_by_with_nulls(schedules::Column::NextRunAt, Order::Asc, NullOrdering::First)
        .order_by_asc(schedules::Column::Id)
        .limit(limit)
        .all(db)
        .await
}

/// The test case and the fixed revision (`None`: the head) of each enabled schedule of the
/// tenant, the oldest schedule first.
pub async fn enabled_of_tenant(db: &impl ConnectionTrait, tenant_id: i32) -> Result<Vec<(Uuid, Option<Uuid>)>, DbErr> {
    schedules::Entity::find()
        .filter(schedules::Column::TenantId.eq(tenant_id))
        .filter(schedules::Column::Enabled.eq(true))
        .order_by_asc(schedules::Column::Id)
        .select_only()
        .columns([schedules::Column::TestcaseId, schedules::Column::RevisionId])
        .into_tuple()
        .all(db)
        .await
}

/// Moves a schedule one interval after `now`: a server that was down does not run what it
/// missed. `queued`: a run of the schedule was put in the queue.
pub async fn advance(db: &impl ConnectionTrait, schedule: &schedules::Model, now: DateTime<Utc>, queued: bool) -> Result<(), DbErr> {
    let next = now + Duration::minutes(i64::from(schedule.interval_minutes));
    let mut update = schedules::Entity::update_many().col_expr(schedules::Column::NextRunAt, Expr::value(next)).filter(schedules::Column::Id.eq(schedule.id));
    if queued {
        update = update.col_expr(schedules::Column::LastRunAt, Expr::value(now));
    }
    update.exec(db).await?;
    Ok(())
}

/// How a parameter of a test case gets its value when a run starts. A secret and a file have
/// their own way in; every other type is a value of the arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Given {
    Secret,
    File,
    #[serde(other)]
    Argument,
}

/// A parameter that `testcase.json` of a revision declares.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Declared {
    pub name: String,
    #[serde(rename = "type")]
    pub given: Given,
}

/// What the scheduler must know of a test case before its run has a place.
#[derive(Debug, PartialEq, Eq)]
pub struct Definition {
    pub testcase_name: String,
    pub revision_id: Uuid,
    pub required_capabilities: Vec<String>,
    /// The text of `requirements.txt`; `None` when the test case has none.
    pub requirements: Option<String>,
    pub parameters: Vec<Declared>,
}

/// The revision to run of a test case of the tenant: the given one, or the head. `None`: the
/// tenant has no such test case, it is deleted, it has no revision yet, or the revision is of
/// another test case.
pub async fn definition(db: &impl ConnectionTrait, tenant_id: i32, testcase_id: Uuid, revision_id: Option<Uuid>) -> Result<Option<Definition>, DbErr> {
    let testcase = testcases::Entity::find_by_id(testcase_id)
        .filter(testcases::Column::TenantId.eq(tenant_id))
        .filter(testcases::Column::DeletedAt.is_null())
        .one(db)
        .await?;
    let Some(testcase) = testcase else {
        return Ok(None);
    };
    let Some(revision_id) = revision_id.or(testcase.head_revision_id) else {
        return Ok(None);
    };
    let found: Option<(Vec<String>, Option<String>, Option<Value>)> = testcase_revisions::Entity::find_by_id(revision_id)
        .filter(testcase_revisions::Column::TestcaseId.eq(testcase_id))
        .select_only()
        .column(testcase_revisions::Column::RequiredCapabilities)
        .column(testcase_revisions::Column::Requirements)
        // Only the parameters of the graph, which holds the whole test case and its layout.
        .column_as(Expr::col(testcase_revisions::Column::Graph).get_json_field("testcase").get_json_field("parameters"), "parameters")
        .into_tuple()
        .one(db)
        .await?;
    Ok(found.map(|(required_capabilities, requirements, parameters)| {
        let parameters = parameters.map_or_else(|| Ok(Vec::new()), serde_json::from_value).unwrap_or_else(|error| {
            // The runtime then refuses the run for the parameters that have no value.
            tracing::warn!("The parameters of the revision {revision_id} cannot be read: {error}");
            Vec::new()
        });
        Definition { testcase_name: testcase.name, revision_id, required_capabilities, requirements, parameters }
    }))
}

/// The test case file of a revision, read only when its run has a place.
pub async fn archive(db: &impl ConnectionTrait, revision_id: Uuid) -> Result<Option<Vec<u8>>, DbErr> {
    testcase_revisions::Entity::find_by_id(revision_id).select_only().column(testcase_revisions::Column::Archive).into_tuple().one(db).await
}
