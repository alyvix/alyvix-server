// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use sea_orm::entity::prelude::*;
use serde::Serialize;

/// Global settings: the table has a single row, with id 1. The test case key (`private_key` of the
/// API) is in the secrets store, as the generic tenant key.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize)]
#[sea_orm(table_name = "settings")]
pub struct Model {
    #[sea_orm(primary_key)]
    #[serde(skip)]
    pub id: i32,
    pub successful_retention_period: i32,
    pub failed_retention_period: i32,
    pub log_retention_period: i32,
    pub all_annotation_images: bool,
    pub alyvix_service_version: String,
    pub disable_api_below_v3: bool,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

pub const SETTINGS_ROW_ID: i32 = 1;
