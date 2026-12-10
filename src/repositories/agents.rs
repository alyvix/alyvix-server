// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::HashSet;

use sea_orm::sea_query::{Expr, OnConflict, Query};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
};
use serde_json::Value;

use crate::entities::{agent_testcases, agents, testcases};

pub async fn list(
    db: &impl ConnectionTrait,
    agent_id: Option<i32>,
    tenant_id: Option<i32>,
) -> Result<Vec<agents::Model>, DbErr> {
    let mut query = agents::Entity::find().order_by_asc(agents::Column::Id);
    if let Some(id) = agent_id {
        query = query.filter(agents::Column::Id.eq(id));
    }
    if let Some(tenant_id) = tenant_id {
        query = query.filter(agents::Column::TenantId.eq(tenant_id));
    }
    query.all(db).await
}

pub async fn get(db: &impl ConnectionTrait, agent_id: i32) -> Result<Option<agents::Model>, DbErr> {
    agents::Entity::find_by_id(agent_id).one(db).await
}

fn limit(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}

/// The agents covered by the license: the first `count` by id.
pub async fn first(db: &impl ConnectionTrait, count: usize) -> Result<Vec<agents::Model>, DbErr> {
    agents::Entity::find()
        .order_by_asc(agents::Column::Id)
        .limit(limit(count))
        .all(db)
        .await
}

pub async fn licensed_ids(db: &impl ConnectionTrait, count: usize) -> Result<HashSet<i32>, DbErr> {
    let ids: Vec<i32> = agents::Entity::find()
        .select_only()
        .column(agents::Column::Id)
        .order_by_asc(agents::Column::Id)
        .limit(limit(count))
        .into_tuple()
        .all(db)
        .await?;
    Ok(ids.into_iter().collect())
}

pub async fn with_port(db: &impl ConnectionTrait) -> Result<Vec<agents::Model>, DbErr> {
    agents::Entity::find()
        .filter(agents::Column::Port.is_not_null())
        .order_by_asc(agents::Column::Id)
        .all(db)
        .await
}

pub async fn without_port(db: &impl ConnectionTrait) -> Result<Vec<agents::Model>, DbErr> {
    agents::Entity::find()
        .filter(agents::Column::Port.is_null())
        .order_by_asc(agents::Column::Id)
        .all(db)
        .await
}

/// The handshake of an agent: where it listens and the certificate the callers will accept.
pub async fn register(db: &impl ConnectionTrait, agent_id: i32, port: i32, certificate_sha256: &str) -> Result<(), DbErr> {
    agents::Entity::update_many()
        .col_expr(agents::Column::Port, Expr::value(port))
        .col_expr(agents::Column::AgentCertificateSha256, Expr::value(certificate_sha256))
        .filter(agents::Column::Id.eq(agent_id))
        .exec(db)
        .await?;
    Ok(())
}

pub async fn set_status(
    db: &impl ConnectionTrait,
    agent_ids: &[i32],
    status: &str,
    details: Value,
) -> Result<(), DbErr> {
    if agent_ids.is_empty() {
        return Ok(());
    }
    agents::Entity::update_many()
        .col_expr(agents::Column::Status, Expr::value(status))
        .col_expr(agents::Column::StatusDetails, Expr::value(details))
        .filter(agents::Column::Id.is_in(agent_ids.iter().copied()))
        .exec(db)
        .await?;
    Ok(())
}

/// `(agent_id, testcase_id)` of the test cases enabled on the agents.
pub async fn enabled_pairs(
    db: &impl ConnectionTrait,
    agent_ids: &[i32],
) -> Result<HashSet<(i32, i32)>, DbErr> {
    if agent_ids.is_empty() {
        return Ok(HashSet::new());
    }
    let rows = agent_testcases::Entity::find()
        .filter(agent_testcases::Column::AgentId.is_in(agent_ids.iter().copied()))
        .all(db)
        .await?;
    Ok(rows.into_iter().map(|row| (row.agent_id, row.testcase_id)).collect())
}

/// Enable or disable test cases on a agent; the test cases of other tenants are ignored.
pub async fn set_testcases_enabled(
    db: &impl ConnectionTrait,
    agent_id: i32,
    items: &[(i32, bool)],
    tenant_id: Option<i32>,
) -> Result<(), DbErr> {
    if items.is_empty() {
        return Ok(());
    }
    let mut query = testcases::Entity::find()
        .select_only()
        .column(testcases::Column::Id)
        .filter(testcases::Column::Id.is_in(items.iter().map(|(id, _)| *id)));
    if let Some(tenant_id) = tenant_id {
        query = query.filter(testcases::Column::TenantId.eq(tenant_id));
    }
    let allowed: HashSet<i32> = query.into_tuple::<i32>().all(db).await?.into_iter().collect();

    let selected = |enabled: bool| -> Vec<i32> {
        items
            .iter()
            .filter(|(id, flag)| *flag == enabled && allowed.contains(id))
            .map(|(id, _)| *id)
            .collect()
    };
    let enable = selected(true);
    let disable = selected(false);
    if !enable.is_empty() {
        let rows = enable.iter().map(|testcase_id| agent_testcases::ActiveModel {
            agent_id: sea_orm::ActiveValue::Set(agent_id),
            testcase_id: sea_orm::ActiveValue::Set(*testcase_id),
        });
        agent_testcases::Entity::insert_many(rows)
            .on_conflict(
                OnConflict::columns([
                    agent_testcases::Column::AgentId,
                    agent_testcases::Column::TestcaseId,
                ])
                .do_nothing()
                .to_owned(),
            )
            .exec_without_returning(db)
            .await?;
    }
    if !disable.is_empty() {
        agent_testcases::Entity::delete_many()
            .filter(agent_testcases::Column::AgentId.eq(agent_id))
            .filter(agent_testcases::Column::TestcaseId.is_in(disable))
            .exec(db)
            .await?;
    }
    Ok(())
}

/// The test cases enabled on the agent, in execution order.
pub async fn enabled_testcases(
    db: &impl ConnectionTrait,
    agent_id: i32,
) -> Result<Vec<testcases::Model>, DbErr> {
    testcases::Entity::find()
        .filter(
            testcases::Column::Id.in_subquery(
                Query::select()
                    .column(agent_testcases::Column::TestcaseId)
                    .from(agent_testcases::Entity)
                    .and_where(agent_testcases::Column::AgentId.eq(agent_id))
                    .to_owned(),
            ),
        )
        .order_by_asc(testcases::Column::OrderId)
        .all(db)
        .await
}

/// The agents where the test case is enabled.
pub async fn enabled_agent_ids(
    db: &impl ConnectionTrait,
    testcase_id: i32,
    tenant_id: Option<i32>,
) -> Result<Vec<i32>, DbErr> {
    let mut query = agents::Entity::find()
        .select_only()
        .column(agents::Column::Id)
        .filter(
            agents::Column::Id.in_subquery(
                Query::select()
                    .column(agent_testcases::Column::AgentId)
                    .from(agent_testcases::Entity)
                    .and_where(agent_testcases::Column::TestcaseId.eq(testcase_id))
                    .to_owned(),
            ),
        )
        .order_by_asc(agents::Column::Id);
    if let Some(tenant_id) = tenant_id {
        query = query.filter(agents::Column::TenantId.eq(tenant_id));
    }
    query.into_tuple().all(db).await
}
