// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Settings, license, log and publication channels.

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::{IntoParams, ToSchema};

use super::catalog::TimeperiodBrief;
use super::common::serialize_local_datetime;
use super::lax::{self, Patch};

#[derive(Debug, Deserialize, ToSchema)]
pub struct SettingsUpdate {
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub private_key: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_int")]
    #[schema(value_type = Option<i32>)]
    pub successful_retention_period: Patch<i32>,
    #[serde(default, deserialize_with = "lax::patch_int")]
    #[schema(value_type = Option<i32>)]
    pub failed_retention_period: Patch<i32>,
    #[serde(default, deserialize_with = "lax::patch_int")]
    #[schema(value_type = Option<i32>)]
    pub log_retention_period: Patch<i32>,
    #[serde(default, deserialize_with = "lax::patch_bool")]
    #[schema(value_type = Option<bool>)]
    pub all_annotation_images: Patch<bool>,
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub alyvix_service_version: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_bool")]
    #[schema(value_type = Option<bool>)]
    pub disable_api_below_v3: Patch<bool>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TenantTimeperiods {
    pub id: i32,
    pub name: String,
    pub timeperiods: Vec<TimeperiodBrief>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct GlobalSettings {
    /// Write-only: `"********"` when a value is stored, `null` otherwise.
    pub private_key: Option<String>,
    pub successful_retention_period: i32,
    pub failed_retention_period: i32,
    pub log_retention_period: i32,
    pub all_annotation_images: bool,
    pub alyvix_service_version: String,
    pub disable_api_below_v3: bool,
    pub alyvix_core_version: Option<String>,
    pub nats_influxdb_versions: Vec<i32>,
    pub tenants: Vec<TenantTimeperiods>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TenantSettings {
    pub successful_retention_period: i32,
    pub failed_retention_period: i32,
    pub log_retention_period: i32,
    pub all_annotation_images: bool,
    pub disable_api_below_v3: bool,
    pub timeperiods: Vec<TimeperiodBrief>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct LicenseUpload {
    #[serde(deserialize_with = "lax::required_string")]
    pub license: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LicenseRequest {
    pub license_request: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LicenseStatus {
    pub service_status: String,
    pub license_instance_code: String,
    pub server_instance_code: String,
    pub subscription_plan: String,
    /// ISO 8601 date-time.
    pub expiration_date: Option<String>,
    pub licensed_sessions: i64,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct LogCreate {
    #[serde(default, deserialize_with = "lax::string")]
    pub log_level: Option<String>,
    #[serde(default, deserialize_with = "lax::datetime")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub date: Option<DateTime<FixedOffset>>,
    #[serde(default, deserialize_with = "lax::string")]
    pub message: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub domain: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub username: Option<String>,
    #[serde(default, deserialize_with = "lax::int")]
    pub line_number: Option<i32>,
    #[serde(default, deserialize_with = "lax::string")]
    pub line_text: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub function_name: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub class_name: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub exception_type: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub filename: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LogOut {
    pub id: i32,
    pub log_level: String,
    #[serde(serialize_with = "serialize_local_datetime")]
    #[schema(value_type = String, format = DateTime)]
    pub date: DateTime<FixedOffset>,
    pub message: String,
    pub domain: Option<String>,
    pub username: Option<String>,
    pub line_number: Option<i32>,
    pub line_text: Option<String>,
    pub function_name: Option<String>,
    pub class_name: Option<String>,
    pub exception_type: Option<String>,
    pub filename: Option<String>,
}

impl From<crate::entities::log::Model> for LogOut {
    fn from(row: crate::entities::log::Model) -> Self {
        Self {
            id: row.id,
            log_level: row.log_level,
            date: row.date,
            message: row.message,
            domain: row.domain,
            username: row.username,
            line_number: row.line_number,
            line_text: row.line_text,
            function_name: row.function_name,
            class_name: row.class_name,
            exception_type: row.exception_type,
            filename: row.filename,
        }
    }
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct LogQuery {
    /// Start date, YYYYMMDDhhmmss.
    pub log_from: Option<String>,
    /// End date, YYYYMMDDhhmmss.
    pub log_to: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct NatsInfluxCreate {
    #[serde(deserialize_with = "lax::required_string")]
    pub tenant_name: String,
    #[serde(deserialize_with = "lax::required_string")]
    pub nats_ca: String,
    #[serde(deserialize_with = "lax::required_string")]
    pub nats_cert: String,
    #[serde(deserialize_with = "lax::required_string")]
    pub nats_key: String,
    #[serde(default, deserialize_with = "lax::string")]
    pub nats_ip_port: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub nats_subject_name: Option<String>,
    #[serde(default, deserialize_with = "lax::int")]
    pub nats_influxdb_version: Option<i32>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct NatsInfluxUpdate {
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub nats_ip_port: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub nats_subject_name: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_int")]
    #[schema(value_type = Option<i32>)]
    pub nats_influxdb_version: Patch<i32>,
    #[serde(default, deserialize_with = "lax::string")]
    pub nats_ca: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub nats_cert: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub nats_key: Option<String>,
}

#[derive(Debug, Serialize, ToSchema, sea_orm::FromQueryResult)]
pub struct NatsInfluxOut {
    pub id: i32,
    pub tenant_name: String,
    pub nats_ip_port: String,
    pub nats_subject_name: String,
    pub nats_influxdb_version: i32,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct NatsInfluxList {
    pub nats_influxdb: Vec<NatsInfluxOut>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct OtelCreate {
    #[serde(deserialize_with = "lax::required_string")]
    pub tenant_name: String,
    #[serde(deserialize_with = "lax::required_string")]
    pub ca_certificate: String,
    #[serde(default, deserialize_with = "lax::string")]
    pub service_name: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub deployment_environment: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub endpoint: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub authorization_header: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub tenant_secret: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct OtelUpdate {
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub service_name: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub deployment_environment: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub endpoint: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub authorization_header: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub tenant_secret: Patch<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub ca_certificate: Option<String>,
}

#[derive(Debug, Serialize, ToSchema, sea_orm::FromQueryResult)]
pub struct OtelOut {
    pub id: i32,
    pub tenant_name: String,
    pub service_name: String,
    pub deployment_environment: String,
    pub endpoint: String,
    /// Write-only: `"********"` when a value is stored, `null` otherwise.
    #[sea_orm(skip)]
    pub authorization_header: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OtelList {
    pub otel: Vec<OtelOut>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ApiVersions {
    pub supported: Vec<&'static str>,
    pub active: Vec<&'static str>,
}

/// Measures of one test case run, as posted by the agent.
#[derive(Debug, Deserialize, ToSchema)]
pub struct PerformancesPayload {
    #[serde(deserialize_with = "lax::required_i64")]
    pub test_case_start_ns: i64,
    #[schema(value_type = Vec<Object>)]
    pub performances: Vec<Map<String, Value>>,
}
