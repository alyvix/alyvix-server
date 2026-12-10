// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "log")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub log_level: String,
    pub date: DateTimeWithTimeZone,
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

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
