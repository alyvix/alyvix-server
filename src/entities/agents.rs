// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use sea_orm::entity::prelude::*;

/// An Alyvix agent: an OS account, its desktop, its tenant and the agent program running inside
/// that desktop. The public API still calls it "session".
///
/// `port` and `agent_certificate_sha256` are set by the agent handshake and overwritten by the next
/// one; nothing clears them. `status` and `status_details` are written only by the orchestrator.
/// The RDP password is not here: it is in the secrets store of the orchestrator.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "agents")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub domain: String,
    pub username: String,
    pub width: i32,
    pub height: i32,
    pub control: Option<String>,
    pub scaling_factor: i32,
    pub testcase_waiting_period: i32,
    pub agent_waiting_period: i32,
    pub port: Option<i32>,
    pub agent_certificate_sha256: Option<String>,
    pub status: Option<String>,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub status_details: Option<Json>,
    pub tenant_id: Option<i32>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

pub const STATUS_DISCONNECTED: &str = "disconnected";
pub const STATUS_CONNECTED: &str = "connected";
pub const STATUS_RUNNING: &str = "running";

pub fn empty_status_details() -> Json {
    serde_json::json!({"test_case_id": null, "test_case_name": null})
}
