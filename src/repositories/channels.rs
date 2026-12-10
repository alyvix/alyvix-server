// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! NATS and OpenTelemetry channels, with the name of their tenant.

use sea_orm::sea_query::{Alias, Expr, ExprTrait, Query};
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, FromQueryResult, QueryFilter, QueryOrder};

use crate::entities::{nats_influx, open_telemetry, tenants};
use crate::integrations::nats::NatsChannel;
use crate::schemas::admin::{NatsInfluxOut, OtelOut};

pub async fn list_nats(db: &impl ConnectionTrait, row_id: Option<i32>) -> Result<Vec<NatsInfluxOut>, DbErr> {
    let mut query = Query::select();
    query
        .column((nats_influx::Entity, nats_influx::Column::Id))
        .expr_as(Expr::col((tenants::Entity, tenants::Column::Name)), Alias::new("tenant_name"))
        .columns([
            (nats_influx::Entity, nats_influx::Column::NatsIpPort),
            (nats_influx::Entity, nats_influx::Column::NatsSubjectName),
            (nats_influx::Entity, nats_influx::Column::NatsInfluxdbVersion),
        ])
        .from(nats_influx::Entity)
        .inner_join(
            tenants::Entity,
            Expr::col((nats_influx::Entity, nats_influx::Column::TenantId))
                .equals((tenants::Entity, tenants::Column::Id)),
        )
        .order_by((nats_influx::Entity, nats_influx::Column::Id), sea_orm::Order::Asc);
    if let Some(row_id) = row_id {
        query.and_where(Expr::col((nats_influx::Entity, nats_influx::Column::Id)).eq(row_id));
    }
    let rows = db.query_all(&query).await?;
    rows.iter().map(|row| NatsInfluxOut::from_query_result(row, "")).collect()
}

pub async fn list_otel(db: &impl ConnectionTrait, row_id: Option<i32>) -> Result<Vec<OtelOut>, DbErr> {
    let mut query = Query::select();
    query
        .column((open_telemetry::Entity, open_telemetry::Column::Id))
        .expr_as(Expr::col((tenants::Entity, tenants::Column::Name)), Alias::new("tenant_name"))
        .columns([
            (open_telemetry::Entity, open_telemetry::Column::ServiceName),
            (open_telemetry::Entity, open_telemetry::Column::DeploymentEnvironment),
            (open_telemetry::Entity, open_telemetry::Column::Endpoint),
        ])
        .from(open_telemetry::Entity)
        .inner_join(
            tenants::Entity,
            Expr::col((open_telemetry::Entity, open_telemetry::Column::TenantId))
                .equals((tenants::Entity, tenants::Column::Id)),
        )
        .order_by((open_telemetry::Entity, open_telemetry::Column::Id), sea_orm::Order::Asc);
    if let Some(row_id) = row_id {
        query.and_where(Expr::col((open_telemetry::Entity, open_telemetry::Column::Id)).eq(row_id));
    }
    let rows = db.query_all(&query).await?;
    rows.iter().map(|row| OtelOut::from_query_result(row, "")).collect()
}

pub async fn nats_for_tenant(db: &impl ConnectionTrait, tenant_id: i32) -> Result<Vec<NatsChannel>, DbErr> {
    let rows = nats_influx::Entity::find()
        .filter(nats_influx::Column::TenantId.eq(tenant_id))
        .order_by_asc(nats_influx::Column::Id)
        .all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| NatsChannel {
            id: row.id,
            nats_ip_port: row.nats_ip_port,
            nats_subject_name: row.nats_subject_name,
            nats_influxdb_version: row.nats_influxdb_version,
        })
        .collect())
}

/// The OpenTelemetry channels of a tenant, without credentials (they are in the secrets store).
pub async fn otel_for_tenant(db: &impl ConnectionTrait, tenant_id: i32) -> Result<Vec<open_telemetry::Model>, DbErr> {
    open_telemetry::Entity::find()
        .filter(open_telemetry::Column::TenantId.eq(tenant_id))
        .order_by_asc(open_telemetry::Column::Id)
        .all(db)
        .await
}
