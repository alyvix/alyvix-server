// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect};

use crate::entities::timeperiods;
use crate::schemas::catalog::TimeperiodBrief;

/// `[{id, object_name, hash}]` of a tenant (`None`: the timeperiods without tenant).
pub async fn list_brief(
    db: &impl ConnectionTrait,
    tenant_id: Option<i32>,
) -> Result<Vec<TimeperiodBrief>, DbErr> {
    let query = timeperiods::Entity::find()
        .select_only()
        .column(timeperiods::Column::Id)
        .column(timeperiods::Column::ObjectName)
        .column(timeperiods::Column::Hash)
        .order_by_asc(timeperiods::Column::Id);
    let query = match tenant_id {
        Some(tenant_id) => query.filter(timeperiods::Column::TenantId.eq(tenant_id)),
        None => query.filter(timeperiods::Column::TenantId.is_null()),
    };
    query.into_model::<TimeperiodBrief>().all(db).await
}
