// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! SeaORM entities of the static tables. The `performances_<testcase_id>` tables are handled in
//! [`crate::db::performances`].

pub mod agent_testcases;
pub mod agents;
pub mod log;
pub mod nats_influx;
pub mod open_telemetry;
pub mod settings;
pub mod tags;
pub mod tags_testcases;
pub mod tenants;
pub mod testcases;
pub mod timeperiods;
