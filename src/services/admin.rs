// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Settings, server log and publication channels.
//!
//! The secret fields (`private_key`, the OpenTelemetry credentials and CA, the NATS files) are
//! write-only: they go to the orchestrator inside the database transaction and a GET shows only a
//! fixed mask.

use std::collections::HashSet;

use axum::http::StatusCode;
use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, TimeZone, Timelike, Utc};
use sea_orm::{
    ActiveValue, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder,
    TransactionTrait,
};

use crate::entities::{log, nats_influx, open_telemetry, settings, tenants};
use crate::error::{AppError, AppResult, ValidationDetail, legacy_error_body};
use crate::internal_api::{NatsCertificates, OtelCredentials, PresenceKind};
use crate::repositories::{self, Changes, optional, row_filter};
use crate::schemas::admin::{
    GlobalSettings, LogCreate, LogOut, NatsInfluxCreate, NatsInfluxOut, NatsInfluxUpdate, OtelCreate, OtelOut,
    OtelUpdate, SettingsUpdate, TenantSettings, TenantTimeperiods,
};
use crate::schemas::common::masked;
use crate::schemas::lax::Patch;
use crate::services::catalog;
use crate::version::{NATS_INFLUXDB_VERSIONS, SERVER_VERSION};
use crate::webserver::orchestrator::{OrchestratorClient, Refused};

const LOG_DATE_FORMAT: &str = "%Y%m%d%H%M%S";

async fn settings_row(db: &impl ConnectionTrait) -> AppResult<settings::Model> {
    settings::Entity::find_by_id(settings::SETTINGS_ROW_ID)
        .one(db)
        .await?
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("the settings row is missing")))
}

pub async fn global_settings(db: &DatabaseConnection, orchestrator: &OrchestratorClient) -> AppResult<GlobalSettings> {
    let row = settings_row(db).await?;
    let generic_key = orchestrator.presence(PresenceKind::TestcaseKey).await?.generic;
    let alyvix_core_version = orchestrator.version().await;
    let mut tenants = Vec::new();
    for tenant in catalog::list_tenants(db, None).await? {
        tenants.push(TenantTimeperiods {
            timeperiods: repositories::timeperiods::list_brief(db, Some(tenant.id)).await?,
            id: tenant.id,
            name: tenant.name,
        });
    }
    Ok(GlobalSettings {
        private_key: masked(generic_key),
        successful_retention_period: row.successful_retention_period,
        failed_retention_period: row.failed_retention_period,
        log_retention_period: row.log_retention_period,
        all_annotation_images: row.all_annotation_images,
        alyvix_service_version: SERVER_VERSION.to_owned(),
        disable_api_below_v3: row.disable_api_below_v3,
        alyvix_core_version,
        nats_influxdb_versions: NATS_INFLUXDB_VERSIONS.to_vec(),
        tenants,
    })
}

pub async fn tenant_settings(db: &DatabaseConnection, tenant: &tenants::Model) -> AppResult<TenantSettings> {
    let row = settings_row(db).await?;
    Ok(TenantSettings {
        successful_retention_period: row.successful_retention_period,
        failed_retention_period: row.failed_retention_period,
        log_retention_period: row.log_retention_period,
        all_annotation_images: row.all_annotation_images,
        disable_api_below_v3: row.disable_api_below_v3,
        timeperiods: repositories::timeperiods::list_brief(db, Some(tenant.id)).await?,
    })
}

fn changes_value<T: PartialEq>(patch: &Patch<T>, current: &T) -> bool {
    match patch {
        Patch::Absent => false,
        Patch::Null => true,
        Patch::Value(value) => value != current,
    }
}

/// Update the global settings; return `true` when a retention period changed (the cleaner must run).
/// `private_key` becomes the generic test case key of the secrets store.
pub async fn update_settings(db: &DatabaseConnection, orchestrator: &OrchestratorClient, payload: SettingsUpdate) -> AppResult<bool> {
    let transaction = db.begin().await?;
    let current = settings_row(&transaction).await?;
    let retention_changed = changes_value(&payload.successful_retention_period, &current.successful_retention_period)
        || changes_value(&payload.failed_retention_period, &current.failed_retention_period)
        || changes_value(&payload.log_retention_period, &current.log_retention_period);
    match &payload.private_key {
        Patch::Absent => {}
        Patch::Value(key) if !key.is_empty() => orchestrator.put_generic_key(key).await?,
        Patch::Value(_) | Patch::Null => orchestrator.delete_generic_key().await?,
    }
    Changes::<settings::Entity>::default()
        .patch(settings::Column::SuccessfulRetentionPeriod, payload.successful_retention_period)
        .patch(settings::Column::FailedRetentionPeriod, payload.failed_retention_period)
        .patch(settings::Column::LogRetentionPeriod, payload.log_retention_period)
        .patch(settings::Column::AllAnnotationImages, payload.all_annotation_images)
        .patch(settings::Column::AlyvixServiceVersion, payload.alyvix_service_version)
        .patch(settings::Column::DisableApiBelowV3, payload.disable_api_below_v3)
        .apply(&transaction, row_filter(settings::Column::Id, settings::SETTINGS_ROW_ID, None))
        .await?;
    transaction.commit().await?;
    Ok(retention_changed)
}

// --- log ----------------------------------------------------------------------------------------

/// A `YYYYMMDDhhmmss` date in the local timezone.
fn parse_log_date(value: Option<&str>, default: DateTime<FixedOffset>) -> AppResult<DateTime<FixedOffset>> {
    let Some(value) = value else {
        return Ok(default);
    };
    NaiveDateTime::parse_from_str(value, LOG_DATE_FORMAT)
        .ok()
        .and_then(|naive| Local.from_local_datetime(&naive).earliest())
        .map(|local| local.fixed_offset())
        .ok_or_else(|| {
            AppError::api(
                StatusCode::BAD_REQUEST,
                legacy_error_body("Bad Request", StatusCode::BAD_REQUEST.as_u16()),
            )
        })
}

pub async fn logs_in_range(
    db: &DatabaseConnection,
    log_from: Option<&str>,
    log_to: Option<&str>,
) -> AppResult<Vec<LogOut>> {
    let epoch = DateTime::<Utc>::UNIX_EPOCH.fixed_offset();
    let now = Local::now();
    let now = now.with_nanosecond(0).unwrap_or(now).fixed_offset();
    let date_from = parse_log_date(log_from, epoch)?;
    let date_to = parse_log_date(log_to, now)?;
    let rows = log::Entity::find()
        .filter(log::Column::Date.between(date_from, date_to))
        .order_by_asc(log::Column::Id)
        .all(db)
        .await?;
    Ok(rows.into_iter().map(LogOut::from).collect())
}

fn strip_angle_brackets(value: Option<String>) -> Option<String> {
    value.map(|text| text.replace(['<', '>'], ""))
}

pub async fn add_log(db: &DatabaseConnection, payload: LogCreate) -> AppResult<()> {
    let row = log::ActiveModel {
        log_level: optional(strip_angle_brackets(payload.log_level)),
        date: optional(payload.date),
        message: optional(strip_angle_brackets(payload.message)),
        domain: optional(strip_angle_brackets(payload.domain).map(Some)),
        username: optional(strip_angle_brackets(payload.username).map(Some)),
        line_number: optional(payload.line_number.map(Some)),
        line_text: optional(strip_angle_brackets(payload.line_text).map(Some)),
        function_name: optional(strip_angle_brackets(payload.function_name).map(Some)),
        class_name: optional(strip_angle_brackets(payload.class_name).map(Some)),
        exception_type: optional(strip_angle_brackets(payload.exception_type).map(Some)),
        filename: optional(strip_angle_brackets(payload.filename).map(Some)),
        id: ActiveValue::NotSet,
    };
    log::Entity::insert(row).exec_without_returning(db).await?;
    Ok(())
}

// --- channels -----------------------------------------------------------------------------------

async fn tenant_id_by_name(db: &impl ConnectionTrait, tenant_name: &str) -> AppResult<i32> {
    repositories::tenants::by_name(db, tenant_name)
        .await?
        .map(|tenant| tenant.id)
        .ok_or_else(AppError::unauthorized)
}

pub async fn list_nats(db: &DatabaseConnection, row_id: Option<i32>) -> AppResult<Vec<NatsInfluxOut>> {
    Ok(repositories::channels::list_nats(db, row_id).await?)
}

pub async fn create_nats(db: &DatabaseConnection, orchestrator: &OrchestratorClient, payload: NatsInfluxCreate) -> AppResult<i32> {
    let transaction = db.begin().await?;
    let tenant_id = tenant_id_by_name(&transaction, &payload.tenant_name).await?;
    let default_version = NATS_INFLUXDB_VERSIONS.last().copied().unwrap_or(1);
    let row = nats_influx::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        nats_ip_port: optional(payload.nats_ip_port),
        nats_subject_name: optional(payload.nats_subject_name),
        nats_influxdb_version: ActiveValue::Set(payload.nats_influxdb_version.unwrap_or(default_version)),
        ..Default::default()
    };
    let row_id = nats_influx::Entity::insert(row).exec(&transaction).await?.last_insert_id;
    let certificates = NatsCertificates {
        ca: Some(payload.nats_ca),
        certificate: Some(payload.nats_cert),
        key: Some(payload.nats_key),
    };
    orchestrator.put_nats_certificates(row_id, &certificates).await?;
    transaction.commit().await?;
    Ok(row_id)
}

pub async fn update_nats(
    db: &DatabaseConnection,
    orchestrator: &OrchestratorClient,
    row_id: i32,
    payload: NatsInfluxUpdate,
) -> AppResult<i32> {
    let updated = Changes::<nats_influx::Entity>::default()
        .patch(nats_influx::Column::NatsIpPort, payload.nats_ip_port)
        .patch(nats_influx::Column::NatsSubjectName, payload.nats_subject_name)
        .patch(nats_influx::Column::NatsInfluxdbVersion, payload.nats_influxdb_version)
        .apply(db, row_filter(nats_influx::Column::Id, row_id, None))
        .await?;
    if !updated {
        return Err(AppError::not_found());
    }
    // As before: the certificate and its key change only together.
    let (certificate, key) = match (payload.nats_cert, payload.nats_key) {
        (Some(certificate), Some(key)) => (Some(certificate), Some(key)),
        _ => (None, None),
    };
    // The orchestrator also closes the open connection, so the next publication uses the change.
    orchestrator.put_nats_certificates(row_id, &NatsCertificates { ca: payload.nats_ca, certificate, key }).await?;
    Ok(row_id)
}

pub async fn delete_nats(db: &DatabaseConnection, orchestrator: &OrchestratorClient, row_id: i32) -> AppResult<Option<i32>> {
    let deleted = nats_influx::Entity::delete_by_id(row_id).exec(db).await?;
    orchestrator.delete_nats_certificates(row_id).await?;
    Ok((deleted.rows_affected > 0).then_some(row_id))
}

pub async fn list_otel(db: &DatabaseConnection, orchestrator: &OrchestratorClient, row_id: Option<i32>) -> AppResult<Vec<OtelOut>> {
    let mut rows = repositories::channels::list_otel(db, row_id).await?;
    let stored: HashSet<i32> = orchestrator.presence(PresenceKind::OtelAuthorization).await?.ids.into_iter().collect();
    for row in &mut rows {
        row.authorization_header = masked(stored.contains(&row.id));
    }
    Ok(rows)
}

/// A secret field of an update: only a non-empty value is written.
fn secret_value(patch: Patch<String>) -> Option<String> {
    match patch {
        Patch::Value(value) if !value.is_empty() => Some(value),
        _ => None,
    }
}

pub async fn create_otel(db: &DatabaseConnection, orchestrator: &OrchestratorClient, payload: OtelCreate) -> AppResult<i32> {
    let transaction = db.begin().await?;
    let tenant_id = tenant_id_by_name(&transaction, &payload.tenant_name).await?;
    let endpoint = payload.endpoint.unwrap_or_default();
    let row = open_telemetry::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        service_name: optional(payload.service_name),
        deployment_environment: optional(payload.deployment_environment),
        endpoint: ActiveValue::Set(endpoint.clone()),
        ..Default::default()
    };
    let row_id = open_telemetry::Entity::insert(row).exec(&transaction).await?.last_insert_id;
    let credentials = OtelCredentials {
        endpoint: Some(endpoint),
        authorization_header: payload.authorization_header.filter(|value| !value.is_empty()),
        tenant_secret: payload.tenant_secret.filter(|value| !value.is_empty()),
        ca_certificate: Some(payload.ca_certificate),
    };
    orchestrator.put_otel_credentials(row_id, &credentials).await?;
    transaction.commit().await?;
    Ok(row_id)
}

pub async fn update_otel(
    db: &DatabaseConnection,
    orchestrator: &OrchestratorClient,
    row_id: i32,
    payload: OtelUpdate,
) -> AppResult<i32> {
    let endpoint = payload.endpoint.as_ref().into_option().cloned();
    let changes = Changes::<open_telemetry::Entity>::default()
        .patch(open_telemetry::Column::ServiceName, payload.service_name)
        .patch(open_telemetry::Column::DeploymentEnvironment, payload.deployment_environment)
        .patch(open_telemetry::Column::Endpoint, payload.endpoint);
    // Committed only when the orchestrator took the change: the credentials that it keeps go
    // only to the endpoint they were given for.
    let transaction = db.begin().await?;
    if !changes.is_empty() && !changes.apply(&transaction, row_filter(open_telemetry::Column::Id, row_id, None)).await? {
        return Err(AppError::not_found());
    }
    let credentials = OtelCredentials {
        endpoint,
        authorization_header: secret_value(payload.authorization_header),
        tenant_secret: secret_value(payload.tenant_secret),
        ca_certificate: payload.ca_certificate.filter(|certificate| !certificate.is_empty()),
    };
    // Sent even when empty: the orchestrator then drops the cached exporter of the channel.
    if let Err(error) = orchestrator.put_otel_credentials(row_id, &credentials).await {
        if error.downcast_ref::<Refused>().is_some_and(|refused| refused.status == StatusCode::CONFLICT.as_u16()) {
            return Err(AppError::unprocessable(vec![ValidationDetail::new(
                "value_error",
                vec![serde_json::json!("body"), serde_json::json!("authorization_header")],
                "To change the endpoint or the CA certificate of this channel, send its authorization header and its tenant secret too: \
                 the stored ones are sent only to the endpoint they were given for",
                serde_json::Value::Null,
            )]));
        }
        return Err(error.into());
    }
    transaction.commit().await?;
    Ok(row_id)
}

pub async fn delete_otel(db: &DatabaseConnection, orchestrator: &OrchestratorClient, row_id: i32) -> AppResult<Option<i32>> {
    let deleted = open_telemetry::Entity::delete_by_id(row_id).exec(db).await?;
    orchestrator.delete_otel_credentials(row_id).await?;
    Ok((deleted.rows_affected > 0).then_some(row_id))
}
