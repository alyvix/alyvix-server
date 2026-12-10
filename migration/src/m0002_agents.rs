// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! "Session" becomes "agent" in the schema (the public API keeps its names).
//!
//! Renames `sessions` to `agents` and `session_testcases` to `agent_testcases`, with their columns,
//! indexes, sequences and foreign keys, and adds the columns of the security work:
//! `agents.agent_certificate_sha256` (the certificate pinned at the agent handshake) and
//! `tenants.folder_name` (the test case folder of the tenant, written only by the orchestrator).

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Renames an object only when it still has its old name, so the statement can run on databases
/// created by different versions without failing.
const RENAME_CONSTRAINTS: &str = r"
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'sessions_tenant_id_fkey') THEN
        ALTER TABLE agents RENAME CONSTRAINT sessions_tenant_id_fkey TO agents_tenant_id_fkey;
    END IF;
    IF EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'session_testcases_session_id_fkey') THEN
        ALTER TABLE agent_testcases RENAME CONSTRAINT session_testcases_session_id_fkey TO agent_testcases_agent_id_fkey;
    END IF;
    IF EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'session_testcases_testcase_id_fkey') THEN
        ALTER TABLE agent_testcases RENAME CONSTRAINT session_testcases_testcase_id_fkey TO agent_testcases_testcase_id_fkey;
    END IF;
END $$;
";

const UP: [&str; 13] = [
    "ALTER TABLE sessions RENAME TO agents",
    "ALTER TABLE agents RENAME COLUMN session_waiting_period TO agent_waiting_period",
    "ALTER TABLE session_testcases RENAME TO agent_testcases",
    "ALTER TABLE agent_testcases RENAME COLUMN session_id TO agent_id",
    "ALTER INDEX IF EXISTS sessions_pkey RENAME TO agents_pkey",
    "ALTER INDEX IF EXISTS sessions_domain_username_key RENAME TO agents_domain_username_key",
    "ALTER INDEX IF EXISTS session_testcases_pkey RENAME TO agent_testcases_pkey",
    "ALTER INDEX IF EXISTS ix_session_testcases_testcase_id RENAME TO ix_agent_testcases_testcase_id",
    "ALTER SEQUENCE IF EXISTS sessions_id_seq RENAME TO agents_id_seq",
    RENAME_CONSTRAINTS,
    "ALTER TABLE agents ADD COLUMN agent_certificate_sha256 varchar NULL",
    "ALTER TABLE tenants ADD COLUMN folder_name varchar NULL",
    "CREATE UNIQUE INDEX tenants_folder_name_key ON tenants (folder_name)",
];

const DOWN: [&str; 12] = [
    "DROP INDEX IF EXISTS tenants_folder_name_key",
    "ALTER TABLE tenants DROP COLUMN IF EXISTS folder_name",
    "ALTER TABLE agents DROP COLUMN IF EXISTS agent_certificate_sha256",
    "ALTER SEQUENCE IF EXISTS agents_id_seq RENAME TO sessions_id_seq",
    "ALTER INDEX IF EXISTS ix_agent_testcases_testcase_id RENAME TO ix_session_testcases_testcase_id",
    "ALTER INDEX IF EXISTS agent_testcases_pkey RENAME TO session_testcases_pkey",
    "ALTER INDEX IF EXISTS agents_domain_username_key RENAME TO sessions_domain_username_key",
    "ALTER INDEX IF EXISTS agents_pkey RENAME TO sessions_pkey",
    "ALTER TABLE agent_testcases RENAME COLUMN agent_id TO session_id",
    "ALTER TABLE agent_testcases RENAME TO session_testcases",
    "ALTER TABLE agents RENAME COLUMN agent_waiting_period TO session_waiting_period",
    "ALTER TABLE agents RENAME TO sessions",
];

async fn run_all(manager: &SchemaManager<'_>, statements: &[&str]) -> Result<(), DbErr> {
    let db = manager.get_connection();
    for statement in statements {
        db.execute_unprepared(statement).await?;
    }
    Ok(())
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run_all(manager, &UP).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run_all(manager, &DOWN).await
    }
}
