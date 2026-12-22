// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

pub use sea_orm_migration::prelude::*;

pub mod alpha;
mod m0001_baseline;
mod m0002_agents;
mod m0003_drop_secret_columns;
mod m0004_tenant_storage;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m0001_baseline::Migration),
            Box::new(m0002_agents::Migration),
            Box::new(m0003_drop_secret_columns::Migration),
            Box::new(m0004_tenant_storage::Migration),
        ]
    }
}
