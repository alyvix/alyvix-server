// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::{IntoParams, ToSchema};

use super::lax::{self, Patch};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Control {
    Play,
    Stop,
    Break,
    Manual,
}

impl Control {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Play => "play",
            Self::Stop => "stop",
            Self::Break => "break",
            Self::Manual => "manual",
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct SessionCreate {
    #[serde(default, deserialize_with = "lax::string")]
    pub domain: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub username: Option<String>,
    #[serde(default, deserialize_with = "lax::string")]
    pub password: Option<String>,
    #[serde(default, deserialize_with = "lax::int")]
    pub width: Option<i32>,
    #[serde(default, deserialize_with = "lax::int")]
    pub height: Option<i32>,
    #[serde(default)]
    pub control: Option<Control>,
    #[serde(default, deserialize_with = "lax::int")]
    pub scaling_factor: Option<i32>,
    #[serde(default, deserialize_with = "lax::int")]
    pub testcase_waiting_period: Option<i32>,
    #[serde(default, deserialize_with = "lax::int")]
    pub session_waiting_period: Option<i32>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct TestcaseToggle {
    #[serde(deserialize_with = "lax::required_int")]
    pub id: i32,
    #[serde(deserialize_with = "lax::required_bool")]
    pub enabled: bool,
}

fn patch_control<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Patch<Control>, D::Error> {
    Ok(match Option::<Control>::deserialize(deserializer)? {
        Some(control) => Patch::Value(control),
        None => Patch::Null,
    })
}

fn patch_toggles<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Patch<Vec<TestcaseToggle>>, D::Error> {
    Ok(match Option::<Vec<TestcaseToggle>>::deserialize(deserializer)? {
        Some(toggles) => Patch::Value(toggles),
        None => Patch::Null,
    })
}

/// `domain`, `username` and `tenant_id` cannot be changed; `password` only by an admin.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SessionUpdate {
    #[serde(default, deserialize_with = "lax::patch_string")]
    #[schema(value_type = Option<String>)]
    pub password: Patch<String>,
    #[serde(default, deserialize_with = "lax::patch_int")]
    #[schema(value_type = Option<i32>)]
    pub width: Patch<i32>,
    #[serde(default, deserialize_with = "lax::patch_int")]
    #[schema(value_type = Option<i32>)]
    pub height: Patch<i32>,
    #[serde(default, deserialize_with = "patch_control")]
    #[schema(value_type = Option<Control>)]
    pub control: Patch<Control>,
    #[serde(default, deserialize_with = "lax::patch_int")]
    #[schema(value_type = Option<i32>)]
    pub scaling_factor: Patch<i32>,
    #[serde(default, deserialize_with = "lax::patch_int")]
    #[schema(value_type = Option<i32>)]
    pub testcase_waiting_period: Patch<i32>,
    #[serde(default, deserialize_with = "lax::patch_int")]
    #[schema(value_type = Option<i32>)]
    pub session_waiting_period: Patch<i32>,
    #[serde(default, deserialize_with = "patch_toggles")]
    #[schema(value_type = Option<Vec<TestcaseToggle>>)]
    pub test_case_list: Patch<Vec<TestcaseToggle>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TagBrief {
    pub id: i32,
    pub name: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SessionTestcase {
    pub id: i32,
    pub name: String,
    pub enabled: bool,
    #[schema(value_type = Vec<TagBrief>)]
    pub tags: Value,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SessionOut {
    pub id: i32,
    pub domain: String,
    pub username: String,
    pub width: i32,
    pub height: i32,
    pub control: Option<String>,
    pub scaling_factor: i32,
    pub testcase_waiting_period: i32,
    pub session_waiting_period: i32,
    pub status: Option<String>,
    #[schema(value_type = Option<Object>)]
    pub status_details: Option<Value>,
    pub tenant_id: Option<i32>,
    pub test_case_list: Vec<SessionTestcase>,
    /// Only in `/super-admin/sessions`: `"********"` when a password is stored, `null` when not.
    /// The value itself never leaves the orchestrator.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub password: Option<Option<String>>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SessionList {
    pub sessions: Vec<SessionOut>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ScreenshotQuery {
    #[serde(default = "default_width")]
    pub width: String,
    #[serde(default = "default_height")]
    pub height: String,
    /// Valid values from 0 to 100.
    #[serde(default = "default_quality")]
    pub quality: String,
    /// png or jpeg.
    #[serde(default = "default_format")]
    pub format: String,
    #[serde(default = "default_false")]
    pub autocontouring: String,
}

fn default_width() -> String {
    "384".to_owned()
}
fn default_height() -> String {
    "240".to_owned()
}
fn default_quality() -> String {
    "70".to_owned()
}
fn default_format() -> String {
    "png".to_owned()
}
pub fn default_false() -> String {
    "false".to_owned()
}
