// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(schema_name = "alpha", table_name = "schedules")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub tenant_id: i32,
    pub testcase_id: Uuid,
    /// `None`: the head revision of the test case.
    pub revision_id: Option<Uuid>,
    pub interval_minutes: i32,
    pub timeperiod_id: Option<i32>,
    /// `None`: any place.
    pub location: Option<String>,
    pub enabled: bool,
    /// The values that are not secret, by name. The secret ones are in the secrets store.
    #[sea_orm(column_type = "JsonBinary")]
    pub parameters: Json,
    pub last_run_at: Option<DateTimeUtc>,
    pub next_run_at: Option<DateTimeUtc>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
