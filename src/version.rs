// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const API_SUPPORTED: &[&str] = &["v4", "v5", "v6"];
pub const API_ACTIVE: &[&str] = &["v4", "v5", "v6"];
/// Versions answered with "API VERSION DEPRECATED".
pub const API_DEPRECATED: &[&str] = &["v0", "v1", "v2", "v3"];

pub const NATS_INFLUXDB_VERSIONS: &[i32] = &[1];
