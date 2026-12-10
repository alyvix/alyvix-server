// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use sea_orm::entity::prelude::*;

use super::enums::TokenRole;

/// A personal access token. The token itself is shown once and never stored.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(schema_name = "alpha", table_name = "access_tokens")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    /// `None`: every tenant.
    pub tenant_id: Option<i32>,
    pub role: TokenRole,
    pub name: String,
    /// SHA-256 of the token: it is 256 random bits, so a slow password hash adds nothing.
    pub token_sha256: Vec<u8>,
    pub created_by: String,
    pub created_at: DateTimeUtc,
    pub expires_at: DateTimeUtc,
    pub last_used_at: Option<DateTimeUtc>,
    pub revoked_at: Option<DateTimeUtc>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
