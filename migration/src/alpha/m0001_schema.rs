// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The first tables of the new test cases: definitions, schedules, tokens, runners, pictures, and
//! the seven tables of the runs, which are partitioned by month. The statements are in
//! `m0001_schema.sql`.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(include_str!("m0001_schema.sql")).await?;
        Ok(())
    }
}
