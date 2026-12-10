// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The database holds no secret any more.
//!
//! Drops `agents.password`, `settings.private_key`, `open_telemetry.authorization_header` and
//! `open_telemetry.tenant_secret`. The orchestrator applies this migration only after it has
//! moved every value into its secrets store and read it back; `down` brings the columns
//! back empty.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: [&str; 4] = [
    "ALTER TABLE agents DROP COLUMN IF EXISTS password",
    "ALTER TABLE settings DROP COLUMN IF EXISTS private_key",
    "ALTER TABLE open_telemetry DROP COLUMN IF EXISTS authorization_header",
    "ALTER TABLE open_telemetry DROP COLUMN IF EXISTS tenant_secret",
];

const DOWN: [&str; 4] = [
    "ALTER TABLE agents ADD COLUMN IF NOT EXISTS password varchar NOT NULL DEFAULT ''",
    "ALTER TABLE settings ADD COLUMN IF NOT EXISTS private_key varchar NOT NULL DEFAULT ''",
    "ALTER TABLE open_telemetry ADD COLUMN IF NOT EXISTS authorization_header varchar NOT NULL DEFAULT ''",
    "ALTER TABLE open_telemetry ADD COLUMN IF NOT EXISTS tenant_secret varchar NOT NULL DEFAULT ''",
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for statement in UP {
            db.execute_unprepared(statement).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for statement in DOWN {
            db.execute_unprepared(statement).await?;
        }
        Ok(())
    }
}
