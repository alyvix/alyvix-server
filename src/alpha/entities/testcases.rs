// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use sea_orm::entity::prelude::*;

/// A test case of a tenant. Its content is in its revisions.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(schema_name = "alpha", table_name = "testcases")]
pub struct Model {
    /// The `testcase_id` of the manifest of the archive.
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub tenant_id: i32,
    /// Unique in the tenant among the test cases that are not deleted.
    pub name: String,
    pub head_revision_id: Option<Uuid>,
    pub created_at: DateTimeUtc,
    /// A deleted test case stays, so that its old runs keep their definition.
    pub deleted_at: Option<DateTimeUtc>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
