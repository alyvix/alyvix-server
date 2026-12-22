// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use sea_orm::entity::prelude::*;
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, utoipa::ToSchema)]
#[sea_orm(table_name = "tenants")]
#[schema(as = TenantOut)]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub name: String,
    pub description: Option<String>,
    /// Folder of the tenant under `<test_case_path>/tenants`, chosen by the orchestrator. Not part
    /// of the public API.
    #[serde(skip)]
    #[schema(ignore)]
    pub folder_name: Option<String>,
    /// The storage quota of the tenant in MiB: `None` takes `server.tenant_storage_quota_mb`, 0
    /// is no limit. Set by the routes of the new test cases only.
    #[serde(skip)]
    #[schema(ignore)]
    pub storage_quota_mb: Option<i32>,
    /// The bytes that the tenant stores: each write adds its own, and the cleaner counts them
    /// again in every pass. Not part of the public API.
    #[serde(skip)]
    #[schema(ignore)]
    pub storage_used_bytes: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
