// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Test cases, tags, timeperiods and tenants.

use axum::http::StatusCode;
use sea_orm::{
    ActiveValue, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder,
    TransactionTrait,
};
use serde_json::{Map, Value, json};

use crate::entities::{tags, tenants, testcases, timeperiods};
use crate::error::{AppError, AppResult, ValidationDetail};
use crate::integrations::timeperiods::timeperiod_hash;
use crate::repositories::{self, Changes, optional, row_filter};
use crate::schemas::catalog::{
    TagCreate, TagUpdate, TenantCreate, TenantUpdate, TestcaseCreate, TestcaseOut, TestcaseUpdate, TimeperiodBody,
};
use crate::schemas::lax::Patch;
use crate::webserver::orchestrator::OrchestratorClient;

/// A test case names one file of its tenant folder, never a path: an agent would follow it
/// out of the folder.
fn check_filename(filename: Option<&str>) -> AppResult<()> {
    match filename {
        Some(name) if !name.is_empty() && !super::files::is_file_name(name) => Err(AppError::unprocessable(vec![ValidationDetail::new(
            "value_error",
            vec![json!("body"), json!("filename")],
            "The file name must be the name of one file of the tenant folder, without a path",
            json!(name),
        )])),
        _ => Ok(()),
    }
}

// --- test cases ---------------------------------------------------------------------------------

pub async fn list_testcases(
    db: &DatabaseConnection,
    tenant: &tenants::Model,
    testcase_id: Option<i32>,
) -> AppResult<Vec<TestcaseOut>> {
    Ok(repositories::testcases::list_with_tags(db, Some(tenant.id), testcase_id).await?)
}

pub async fn create_testcase(
    db: &DatabaseConnection,
    tenant: &tenants::Model,
    payload: TestcaseCreate,
) -> AppResult<i32> {
    check_filename(payload.filename.as_deref())?;
    let row = testcases::ActiveModel {
        name: optional(payload.name),
        filename: optional(payload.filename),
        arguments: optional(payload.arguments.map(Some)),
        compression: optional(payload.compression.map(Some)),
        timeperiod_id: optional(payload.timeperiod_id.map(Some)),
        tenant_id: ActiveValue::Set(Some(tenant.id)),
        ..Default::default()
    };
    let transaction = db.begin().await?;
    let testcase_id = testcases::Entity::insert(row).exec(&transaction).await?.last_insert_id;
    let tag_ids = repositories::tags::of_tenant(&transaction, tenant.id, &payload.tags.unwrap_or_default()).await?;
    repositories::tags::add_links(&transaction, testcase_id, &tag_ids).await?;
    transaction.commit().await?;
    Ok(testcase_id)
}

pub async fn delete_testcase(
    db: &DatabaseConnection,
    tenant: &tenants::Model,
    testcase_id: i32,
) -> AppResult<Option<i32>> {
    let transaction = db.begin().await?;
    let testcase = repositories::testcases::get(&transaction, testcase_id).await?;
    if testcase.is_none_or(|testcase| testcase.tenant_id != Some(tenant.id)) {
        return Ok(None);
    }
    repositories::tags::delete_links(&transaction, testcase_id).await?;
    let deleted = testcases::Entity::delete_many()
        .filter(row_filter(
            testcases::Column::Id,
            testcase_id,
            Some((testcases::Column::TenantId, tenant.id)),
        ))
        .exec(&transaction)
        .await?;
    transaction.commit().await?;
    Ok((deleted.rows_affected > 0).then_some(testcase_id))
}

/// Update the fields and/or the tags; the name is rejected by the route before.
pub async fn update_testcase(
    db: &DatabaseConnection,
    tenant: &tenants::Model,
    testcase_id: i32,
    payload: TestcaseUpdate,
) -> AppResult<()> {
    check_filename(payload.filename.as_ref().into_option().map(String::as_str))?;
    let changes = Changes::<testcases::Entity>::default()
        .patch(testcases::Column::Filename, payload.filename)
        .patch(testcases::Column::Arguments, payload.arguments)
        .patch(testcases::Column::Compression, payload.compression)
        .patch(testcases::Column::TimeperiodId, payload.timeperiod_id);
    let transaction = db.begin().await?;
    if !changes.is_empty() {
        let filter = row_filter(
            testcases::Column::Id,
            testcase_id,
            Some((testcases::Column::TenantId, tenant.id)),
        );
        changes.apply(&transaction, filter).await?;
    }
    if let Patch::Value(tag_ids) = payload.tags {
        let testcase = repositories::testcases::get(&transaction, testcase_id).await?;
        if testcase.is_some_and(|testcase| testcase.tenant_id == Some(tenant.id)) {
            let tag_ids = repositories::tags::of_tenant(&transaction, tenant.id, &tag_ids).await?;
            if tag_ids.is_empty() {
                repositories::tags::delete_links(&transaction, testcase_id).await?;
            } else {
                repositories::tags::replace_links(&transaction, testcase_id, &tag_ids).await?;
            }
        }
    }
    transaction.commit().await?;
    Ok(())
}

// --- tags ---------------------------------------------------------------------------------------

pub async fn list_tags(
    db: &DatabaseConnection,
    tenant: &tenants::Model,
    tag_id: Option<i32>,
) -> AppResult<Vec<tags::Model>> {
    let mut query = tags::Entity::find()
        .filter(tags::Column::TenantId.eq(tenant.id))
        .order_by_asc(tags::Column::Id);
    if let Some(tag_id) = tag_id {
        query = query.filter(tags::Column::Id.eq(tag_id));
    }
    Ok(query.all(db).await?)
}

/// 1 to 32 characters of `[a-zA-Z0-9_-]` (a final newline is tolerated, as by the previous versions).
fn is_valid_tag_name(name: &str) -> bool {
    let name = name.strip_suffix('\n').unwrap_or(name);
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

pub async fn create_tag(db: &DatabaseConnection, tenant: &tenants::Model, payload: TagCreate) -> AppResult<i32> {
    let Some(Value::String(name)) = payload.name.filter(|name| name.as_str().is_some_and(is_valid_tag_name)) else {
        return Err(AppError::api(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "invalid name"}),
        ));
    };
    let row = tags::ActiveModel {
        name: ActiveValue::Set(name),
        description: optional(payload.description.map(Some)),
        tenant_id: ActiveValue::Set(tenant.id),
        ..Default::default()
    };
    Ok(tags::Entity::insert(row).exec(db).await?.last_insert_id)
}

pub async fn update_tag(
    db: &DatabaseConnection,
    tenant: &tenants::Model,
    tag_id: i32,
    payload: TagUpdate,
) -> AppResult<()> {
    Changes::<tags::Entity>::default()
        .patch(tags::Column::Name, payload.name)
        .patch(tags::Column::Description, payload.description)
        .apply(db, row_filter(tags::Column::Id, tag_id, Some((tags::Column::TenantId, tenant.id))))
        .await?;
    Ok(())
}

pub async fn delete_tag(db: &DatabaseConnection, tenant: &tenants::Model, tag_id: i32) -> AppResult<Option<i32>> {
    let deleted = tags::Entity::delete_many()
        .filter(row_filter(tags::Column::Id, tag_id, Some((tags::Column::TenantId, tenant.id))))
        .exec(db)
        .await?;
    Ok((deleted.rows_affected > 0).then_some(tag_id))
}

// --- timeperiods --------------------------------------------------------------------------------

pub async fn list_timeperiods(
    db: &DatabaseConnection,
    tenant: &tenants::Model,
    timeperiod_id: Option<i32>,
) -> AppResult<Vec<timeperiods::Model>> {
    let mut query = timeperiods::Entity::find()
        .filter(timeperiods::Column::TenantId.eq(tenant.id))
        .order_by_asc(timeperiods::Column::Id);
    if let Some(timeperiod_id) = timeperiod_id {
        query = query.filter(timeperiods::Column::Id.eq(timeperiod_id));
    }
    Ok(query.all(db).await?)
}

fn patch_value(patch: Patch<String>) -> Option<Value> {
    match patch {
        Patch::Absent => None,
        Patch::Null => Some(Value::Null),
        Patch::Value(text) => Some(Value::String(text)),
    }
}

/// The keys sent by the client (unknown ones included), without `tenant_id`.
fn sent_keys(payload: TimeperiodBody) -> Map<String, Value> {
    let mut body = payload.extra;
    body.remove("tenant_id");
    let known = [
        ("object_name", patch_value(payload.object_name)),
        ("display_name", patch_value(payload.display_name)),
        (
            "ranges",
            match payload.ranges {
                Patch::Absent => None,
                Patch::Null => Some(Value::Null),
                Patch::Value(ranges) => Some(ranges),
            },
        ),
    ];
    for (key, value) in known {
        if let Some(value) = value {
            body.insert(key.to_owned(), value);
        }
    }
    body
}

/// Changes of the timeperiod columns present in `body`; `null` values are skipped when `skip_null`.
fn timeperiod_changes(body: &Map<String, Value>, skip_null: bool) -> Vec<(timeperiods::Column, Value)> {
    [
        ("display_name", timeperiods::Column::DisplayName),
        ("object_name", timeperiods::Column::ObjectName),
        ("ranges", timeperiods::Column::Ranges),
    ]
    .into_iter()
    .filter_map(|(key, column)| match body.get(key) {
        Some(Value::Null) if skip_null => None,
        Some(value) => Some((column, value.clone())),
        None => None,
    })
    .collect()
}

fn text(value: Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text),
        _ => None,
    }
}

pub async fn create_timeperiod(
    db: &DatabaseConnection,
    tenant: &tenants::Model,
    payload: TimeperiodBody,
) -> AppResult<i32> {
    let mut body = sent_keys(payload);
    body.entry("display_name").or_insert_with(|| Value::from(""));
    let body = Value::Object(body);
    let hash = timeperiod_hash(&body);
    let Value::Object(body) = body else {
        return Err(AppError::Internal(anyhow::anyhow!("the timeperiod body is not an object")));
    };
    let mut row = timeperiods::ActiveModel {
        hash: ActiveValue::Set(hash),
        tenant_id: ActiveValue::Set(Some(tenant.id)),
        ..Default::default()
    };
    for (column, value) in timeperiod_changes(&body, true) {
        match column {
            timeperiods::Column::DisplayName => row.display_name = optional(text(value)),
            timeperiods::Column::ObjectName => row.object_name = optional(text(value)),
            _ => row.ranges = ActiveValue::Set(value),
        }
    }
    Ok(timeperiods::Entity::insert(row).exec(db).await?.last_insert_id)
}

pub async fn update_timeperiod(
    db: &DatabaseConnection,
    tenant: &tenants::Model,
    timeperiod_id: i32,
    payload: TimeperiodBody,
) -> AppResult<()> {
    let transaction = db.begin().await?;
    let current = timeperiods::Entity::find()
        .filter(row_filter(
            timeperiods::Column::Id,
            timeperiod_id,
            Some((timeperiods::Column::TenantId, tenant.id)),
        ))
        .one(&transaction)
        .await?
        .ok_or_else(AppError::not_found)?;
    let values = sent_keys(payload);
    let mut hashed = Map::new();
    hashed.insert("display_name".to_owned(), Value::String(current.display_name));
    hashed.insert("object_name".to_owned(), Value::String(current.object_name));
    hashed.insert("ranges".to_owned(), current.ranges);
    hashed.extend(values.iter().map(|(key, value)| (key.clone(), value.clone())));
    let hash = timeperiod_hash(&Value::Object(hashed));

    let mut changes = Changes::<timeperiods::Entity>::default().set(timeperiods::Column::Hash, hash);
    for (column, value) in timeperiod_changes(&values, false) {
        changes = match column {
            timeperiods::Column::Ranges => changes.set(column, value),
            _ => changes.set(column, text(value)),
        };
    }
    changes
        .apply(
            &transaction,
            row_filter(
                timeperiods::Column::Id,
                timeperiod_id,
                Some((timeperiods::Column::TenantId, tenant.id)),
            ),
        )
        .await?;
    transaction.commit().await?;
    Ok(())
}

pub async fn delete_timeperiod(
    db: &DatabaseConnection,
    tenant: &tenants::Model,
    timeperiod_id: i32,
) -> AppResult<Option<i32>> {
    let deleted = timeperiods::Entity::delete_many()
        .filter(row_filter(
            timeperiods::Column::Id,
            timeperiod_id,
            Some((timeperiods::Column::TenantId, tenant.id)),
        ))
        .exec(db)
        .await?;
    Ok((deleted.rows_affected > 0).then_some(timeperiod_id))
}

// --- tenants ------------------------------------------------------------------------------------

pub async fn list_tenants(db: &impl ConnectionTrait, tenant_id: Option<i32>) -> AppResult<Vec<tenants::Model>> {
    let mut query = tenants::Entity::find().order_by_asc(tenants::Column::Id);
    if let Some(tenant_id) = tenant_id {
        query = query.filter(tenants::Column::Id.eq(tenant_id));
    }
    Ok(query.all(db).await?)
}

/// `generic` names the folder of the agents without a tenant, so no tenant may take it.
fn refuse_reserved_name(name: &str) -> AppResult<()> {
    if crate::jobs::folders::is_reserved_tenant_name(name) {
        return Err(AppError::unprocessable(vec![ValidationDetail::new(
            "value_error",
            vec![json!("body"), json!("name")],
            "Value error, the tenant name generic is reserved",
            json!(name),
        )]));
    }
    Ok(())
}

/// Create the tenant; the orchestrator creates and protects its folder.
pub async fn create_tenant(db: &DatabaseConnection, payload: TenantCreate) -> AppResult<i32> {
    refuse_reserved_name(&payload.name)?;
    let row = tenants::ActiveModel {
        name: ActiveValue::Set(payload.name),
        description: optional(payload.description.map(Some)),
        ..Default::default()
    };
    let inserted = tenants::Entity::insert(row).exec_with_returning(db).await?;
    Ok(inserted.id)
}

pub async fn update_tenant(db: &DatabaseConnection, tenant_id: i32, payload: TenantUpdate) -> AppResult<()> {
    if let Patch::Value(name) = &payload.name {
        refuse_reserved_name(name)?;
    }
    Changes::<tenants::Entity>::default()
        .patch(tenants::Column::Name, payload.name)
        .patch(tenants::Column::Description, payload.description)
        .apply(db, row_filter(tenants::Column::Id, tenant_id, None))
        .await?;
    Ok(())
}

/// Delete the tenant; its folder was deleted by the orchestrator just before.
pub async fn delete_tenant(db: &DatabaseConnection, tenant_id: i32) -> AppResult<Option<i32>> {
    let deleted = tenants::Entity::delete_by_id(tenant_id).exec(db).await?;
    Ok((deleted.rows_affected > 0).then_some(tenant_id))
}

/// The web server cannot read the tenant folders: the orchestrator lists them.
pub async fn testcase_filenames(
    db: &DatabaseConnection,
    orchestrator: &OrchestratorClient,
    tenant_name: &str,
) -> AppResult<Vec<String>> {
    let Some(tenant) = repositories::tenants::by_name(db, tenant_name).await? else {
        return Err(AppError::api(
            StatusCode::NOT_FOUND,
            json!({"result": "tenant doesn't exist"}),
        ));
    };
    Ok(orchestrator.testcase_filenames(tenant.id).await?)
}

#[cfg(test)]
mod tests {
    use super::is_valid_tag_name;

    #[test]
    fn tag_names() {
        assert!(is_valid_tag_name("prod_eu-1"));
        assert!(is_valid_tag_name("prod\n"));
        assert!(!is_valid_tag_name(""));
        assert!(!is_valid_tag_name("with space"));
        assert!(!is_valid_tag_name(&"a".repeat(33)));
    }
}
