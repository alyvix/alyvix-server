// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use sea_orm::entity::prelude::*;

use super::enums::{BlobCodec, BlobKind};

/// A picture of a run, stored once for each tenant whatever the number of runs that show it.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(schema_name = "alpha", table_name = "blobs")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub tenant_id: i32,
    /// What makes the picture the same as another one: SHA-256 of `data`, and for a delta frame
    /// of the same value of its base followed by `data`. Unique in the tenant.
    pub sha256: Vec<u8>,
    pub kind: BlobKind,
    /// The frame that a delta frame is the difference from.
    pub base_blob_id: Option<i64>,
    pub width: i32,
    pub height: i32,
    pub codec: BlobCodec,
    /// SHA-256 of the pixels after decoding.
    pub pixels_sha256: Vec<u8>,
    pub data: Vec<u8>,
    pub created_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
