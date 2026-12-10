// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The parameters of a tenant that are not secret. Every function takes the tenant.

use sea_orm::sea_query::OnConflict;
use sea_orm::{ActiveValue, ConnectionTrait, DbErr, EntityTrait, QuerySelect};
use serde_json::{Map, Value};

use crate::alpha::entities::tenant_parameters;

/// The values by name; none when the tenant has never set them.
pub async fn of_tenant(db: &impl ConnectionTrait, tenant_id: i32) -> Result<Map<String, Value>, DbErr> {
    let stored: Option<Value> = tenant_parameters::Entity::find_by_id(tenant_id).select_only().column(tenant_parameters::Column::Parameters).into_tuple().one(db).await?;
    // The table holds only objects.
    Ok(match stored {
        Some(Value::Object(parameters)) => parameters,
        _ => Map::new(),
    })
}

/// Puts `parameters` in the place of the values of the tenant.
pub async fn replace(db: &impl ConnectionTrait, tenant_id: i32, parameters: Map<String, Value>) -> Result<(), DbErr> {
    let row = tenant_parameters::ActiveModel { tenant_id: ActiveValue::Set(tenant_id), parameters: ActiveValue::Set(Value::Object(parameters)) };
    let upsert = OnConflict::column(tenant_parameters::Column::TenantId).update_column(tenant_parameters::Column::Parameters).to_owned();
    tenant_parameters::Entity::insert(row).on_conflict(upsert).exec_without_returning(db).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use sea_orm::ActiveModelTrait;
    use serde_json::json;

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::entities::tenants;

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn the_parameters_of_a_tenant_are_replaced_whole_and_go_with_it() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let tenant = |name: &str| tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db);
        let (ours, others) = (tenant("ours").await.unwrap().id, tenant("others").await.unwrap().id);
        let object = |value: serde_json::Value| value.as_object().cloned().unwrap();

        assert!(of_tenant(db, ours).await.unwrap().is_empty());
        replace(db, ours, object(json!({"city": "Rome", "retries": 3}))).await.unwrap();
        replace(db, others, object(json!({"city": "Oslo"}))).await.unwrap();
        replace(db, ours, object(json!({"region": "Lazio"}))).await.unwrap();
        assert_eq!(of_tenant(db, ours).await.unwrap(), object(json!({"region": "Lazio"})));
        assert_eq!(of_tenant(db, others).await.unwrap(), object(json!({"city": "Oslo"})));

        // A deleted tenant takes its parameters with it.
        tenants::Entity::delete_by_id(others).exec(db).await.unwrap();
        assert!(of_tenant(db, others).await.unwrap().is_empty());
        database.drop().await;
    }
}
