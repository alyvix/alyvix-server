// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Database creation and schema upgrade.
//!
//! Only the orchestrator changes the schema. It applies the migrations in two parts: up to
//! `m0002_agents`, then (after it moved the secrets out of the old columns) the rest. The web
//! server only waits until no migration is pending.

use migration::{Migrator, MigratorTrait};
use sea_orm::sea_query::Expr;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, EntityTrait};

use super::{connect, quote_identifier, statement};
use crate::config::DatabaseConfig;
use crate::entities::settings;
use crate::secrets::SecretString;
use crate::version::SERVER_VERSION;

/// The last migration that still has the secret columns.
const BEFORE_SECRETS_MOVE: &str = "m0002_agents";

/// Create `database` when missing. Return `true` when it has just been created.
pub async fn ensure_database(config: &DatabaseConfig, password: &SecretString, database: &str) -> Result<bool, DbErr> {
    let admin = connect(config, password, "postgres", 1).await?;
    let exists = admin
        .query_one_raw(statement(
            "SELECT 1 FROM pg_database WHERE datname = $1",
            [database.into()],
        ))
        .await?
        .is_some();
    if !exists {
        admin
            .execute_unprepared(&format!("CREATE DATABASE {}", quote_identifier(database)))
            .await?;
        tracing::info!("Created database {database}");
    }
    admin.close().await?;
    Ok(!exists)
}

/// Apply the pending migrations up to `m0002_agents` included.
pub async fn migrate_before_secrets_move(db: &DatabaseConnection) -> Result<(), DbErr> {
    let pending = Migrator::get_pending_migrations(db).await?;
    let steps = pending.iter().take_while(|migration| migration.name() <= BEFORE_SECRETS_MOVE).count();
    if steps > 0 {
        Migrator::up(db, Some(u32::try_from(steps).unwrap_or(u32::MAX))).await?;
    }
    Ok(())
}

pub async fn run_migrations(db: &DatabaseConnection) -> Result<(), DbErr> {
    Migrator::up(db, None).await
}

/// No migration is pending: the schema is the one this version expects.
pub async fn schema_is_current(db: &DatabaseConnection) -> Result<bool, DbErr> {
    Ok(Migrator::get_pending_migrations(db).await?.is_empty())
}

pub async fn sync_service_version(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    settings::Entity::update_many()
        .col_expr(
            settings::Column::AlyvixServiceVersion,
            Expr::value(SERVER_VERSION),
        )
        .exec(db)
        .await?;
    Ok(())
}

/// Create the service database if needed and connect to it.
pub async fn open(config: &DatabaseConfig, password: &SecretString) -> Result<DatabaseConnection, DbErr> {
    ensure_database(config, password, &config.name).await?;
    connect(config, password, &config.name, config.pool_size).await
}
