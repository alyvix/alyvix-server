// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Test cases, tags, timeperiods and tenants.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::{IntoParams, ToSchema};

use super::lax::{self, Patch};
use super::sessions::TagBrief;

#[derive(Debug, Deserialize, ToSchema)]
pub struct TestcaseCreate {
    #[serde(default, deserialize_with = "lax::string")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub filename: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub arguments: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub compression: Option<String>,
    #[serde(default, deserialize_with = "lax::int")]
    pub timeperiod_id: Option<i32>,
    #[serde(default, deserialize_with = "lax::int_list")]
    pub tags: Option<Vec<i32>>,
}

/// The name cannot be changed; `tags` replaces the tags (an empty list removes them).
#[derive(Debug, Deserialize, ToSchema)]
pub struct TestcaseUpdate {
    #[serde(default, deserialize_with = "lax::patch_any")]
    #[schema(value_type = Option<Object>)]
    pub name: Patch<Value>,
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub filename: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub arguments: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub compression: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_int")]
    #[schema(value_type = Option<i32>)]
    pub timeperiod_id: Patch<i32>,
    #[serde(default, deserialize_with = "lax::patch_int_list")]
    #[schema(value_type = Option<Vec<i32>>)]
    pub tags: Patch<Vec<i32>>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TestcaseOut {
    pub id: i32,
    pub name: String,
    pub filename: String,
    pub arguments: Option<String>,
    pub compression: Option<String>,
    pub timeperiod_id: Option<i32>,
    pub tenant_id: Option<i32>,
    #[schema(value_type = Vec<TagBrief>)]
    pub tags: Value,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TestcaseList {
    pub testcases: Vec<TestcaseOut>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TestcaseFilenames {
    pub testcase_filenames: Vec<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct TagCreate {
    /// 1-32 characters of `[a-zA-Z0-9_-]`.
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub name: Option<Value>,
    #[serde(default, deserialize_with = "lax::string")]
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct TagUpdate {
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub name: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub description: Patch<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TagList {
    pub tags: Vec<crate::entities::tags::Model>,
}

/// Every key of the body (unknown ones included) contributes to the timeperiod `hash`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct TimeperiodBody {
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub object_name: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub display_name: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_any")]
    #[schema(value_type = Option<Object>)]
    pub ranges: Patch<Value>,
    #[serde(flatten)]
    #[schema(value_type = Object)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TimeperiodList {
    pub timeperiods: Vec<crate::entities::timeperiods::Model>,
}

#[derive(Debug, Serialize, ToSchema, sea_orm::FromQueryResult)]
pub struct TimeperiodBrief {
    pub id: i32,
    pub object_name: String,
    pub hash: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct TenantCreate {
    #[serde(deserialize_with = "lax::required_string")]
    pub name: String,
    #[serde(default, deserialize_with = "lax::string")]
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct TenantUpdate {
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub name: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub description: Patch<String>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct MeasuresQuery {
    /// Start date, YYYYMMDDhhmmss.
    pub test_case_from: Option<String>,
    /// End date, YYYYMMDDhhmmss.
    pub test_case_to: Option<String>,
    /// "true" to include the screenshots.
    #[serde(default = "super::sessions::default_false")]
    pub test_case_screenshot: String,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct RunsQuery {
    #[param(minimum = 1)]
    pub page: i64,
    #[param(minimum = 1, maximum = 1000)]
    pub pagelen: i64,
    #[serde(default = "super::sessions::default_false")]
    pub failures_only: String,
    pub session_id: Option<i32>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Measures {
    #[schema(value_type = Vec<TagBrief>)]
    pub test_case_tags: Value,
    #[schema(value_type = Vec<Object>)]
    pub values: Vec<Value>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RunsPage {
    pub values: Vec<crate::db::performances::RunRow>,
    pub page: i64,
    pub pagelen: i64,
    pub total_pages: i64,
    pub size: i64,
    #[schema(value_type = Vec<TagBrief>)]
    pub test_case_tags: Value,
}
