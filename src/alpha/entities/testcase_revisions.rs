// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use sea_orm::entity::prelude::*;

use super::enums::RevisionOrigin;

/// One saved content of a test case. A revision never changes.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(schema_name = "alpha", table_name = "testcase_revisions")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub testcase_id: Uuid,
    pub parent_revision_id: Option<Uuid>,
    /// SHA-256 of what a run executes: two revisions with the same value measure the same.
    pub logic_sha256: Vec<u8>,
    /// SHA-256 of the whole archive; unique in the test case.
    pub content_sha256: Vec<u8>,
    pub archive: Vec<u8>,
    /// `testcase.json` and `layout.json`, so a viewer does not unpack the archive.
    #[sea_orm(column_type = "JsonBinary")]
    pub graph: Json,
    pub required_capabilities: Vec<String>,
    /// The text of `requirements.txt`; `None` when the test case has none.
    pub requirements: Option<String>,
    pub size_bytes: i64,
    pub origin: RevisionOrigin,
    pub created_by: Option<String>,
    pub created_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
