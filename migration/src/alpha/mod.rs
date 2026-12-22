// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Migrations of the schema `alpha`: the tables of the new test cases.
//!
//! They are a list of their own, apart from the migrations of the public schema, and the server
//! runs them only while `alpha.enabled` is true. The server runs them in a transaction whose
//! search path starts with `alpha`, so the table that remembers the applied migrations is
//! `alpha.seaql_migrations`: `DROP SCHEMA alpha CASCADE` takes everything away, the memory too,
//! and that is why the migrations have no `down`.

use sea_orm_migration::prelude::*;

mod m0001_schema;
mod m0002_parameters_and_requirements;
mod m0003_tenant_files;
mod m0004_runner_of_one_tenant;
mod m0005_package_hashes;
mod m0006_runner_browser_sandbox;
mod m0007_way_of_a_run;
mod m0008_start_of_a_video;
mod m0009_whole_report_of_a_run;
mod m0010_videos_and_loop_keys;
mod m0011_size_of_a_picture;
mod m0012_declared_runners;

/// Name of the schema; the server creates it before it runs the migrations.
pub const SCHEMA: &str = "alpha";

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m0001_schema::Migration),
            Box::new(m0002_parameters_and_requirements::Migration),
            Box::new(m0003_tenant_files::Migration),
            Box::new(m0004_runner_of_one_tenant::Migration),
            Box::new(m0005_package_hashes::Migration),
            Box::new(m0006_runner_browser_sandbox::Migration),
            Box::new(m0007_way_of_a_run::Migration),
            Box::new(m0008_start_of_a_video::Migration),
            Box::new(m0009_whole_report_of_a_run::Migration),
            Box::new(m0010_videos_and_loop_keys::Migration),
            Box::new(m0011_size_of_a_picture::Migration),
            Box::new(m0012_declared_runners::Migration),
        ]
    }
}
