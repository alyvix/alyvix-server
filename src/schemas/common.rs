// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use chrono::{DateTime, FixedOffset, Local, Timelike};
use serde::{Serialize, Serializer};
use utoipa::ToSchema;

#[derive(Debug, Serialize, ToSchema)]
pub struct Success {
    pub success: bool,
}

impl Success {
    pub fn ok() -> Self {
        Self { success: true }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SuccessId {
    pub success: bool,
    pub id: i32,
}

impl SuccessId {
    pub fn new(id: i32) -> Self {
        Self { success: true, id }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DeletedRow {
    pub id: i32,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DeleteResult {
    pub success: bool,
    pub row: Option<DeletedRow>,
}

impl DeleteResult {
    pub fn new(deleted: Option<i32>) -> Self {
        Self {
            success: true,
            row: deleted.map(|id| DeletedRow { id }),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Unauthorized {
    #[schema(example = "unauthorized")]
    pub result: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LegacyError {
    pub error: String,
    pub code: u16,
}

/// ISO 8601 with the microseconds only when they are not zero, as the previous versions.
/// What a GET shows for a stored secret: always the same string, whatever the value.
pub const SECRET_MASK: &str = "********";

/// The masked form of a write-only field: the mask when a value is stored, `null` otherwise.
pub fn masked(stored: bool) -> Option<String> {
    stored.then(|| SECRET_MASK.to_owned())
}

pub fn iso_datetime(value: &DateTime<FixedOffset>) -> String {
    if value.nanosecond() / 1_000 == 0 {
        value.format("%Y-%m-%dT%H:%M:%S%:z").to_string()
    } else {
        value.format("%Y-%m-%dT%H:%M:%S%.6f%:z").to_string()
    }
}

/// Serialize a date in the local timezone of the server.
pub fn serialize_local_datetime<S: Serializer>(
    value: &DateTime<FixedOffset>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&iso_datetime(&value.with_timezone(&Local).fixed_offset()))
}
