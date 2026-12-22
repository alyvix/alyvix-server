// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The storage quota of a tenant and the bytes that it uses.
//!
//! `tenants.storage_quota_mb` is the limit of the tenant in MiB: `NULL` takes the default of the
//! server (`server.tenant_storage_quota_mb`), 0 is no limit. `tenants.storage_used_bytes` is what
//! the tenant stores: every write adds its bytes, and the cleaner counts them again from the
//! tables in each pass.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: [&str; 2] = [
    "ALTER TABLE tenants ADD COLUMN IF NOT EXISTS storage_quota_mb integer NULL CHECK (storage_quota_mb >= 0)",
    "ALTER TABLE tenants ADD COLUMN IF NOT EXISTS storage_used_bytes bigint NOT NULL DEFAULT 0",
];

const DOWN: [&str; 2] = [
    "ALTER TABLE tenants DROP COLUMN IF EXISTS storage_used_bytes",
    "ALTER TABLE tenants DROP COLUMN IF EXISTS storage_quota_mb",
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
