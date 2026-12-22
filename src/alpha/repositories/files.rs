// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The files of the file parameters of a tenant. Every function takes the tenant. The content of
//! a file is read only for a run.

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{LockType, OnConflict};
use sea_orm::{ActiveValue, ColumnTrait, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait, FromQueryResult, QueryFilter, QueryOrder, QuerySelect, TransactionTrait};

use crate::alpha::entities::tenant_files::{self, Column};
use crate::entities::tenants;
use crate::repositories::storage;

/// The largest file of a tenant.
pub const FILE_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// The most files of a tenant, and so of a run.
pub const COUNT_MAX: usize = 100;
/// The most bytes of all the files of a tenant together, and so of a run.
pub const TOTAL_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// A file of a tenant, without its content.
#[derive(Debug, PartialEq, Eq, FromQueryResult)]
pub struct Listed {
    pub name: String,
    pub file_name: String,
    pub size_bytes: i64,
    pub sha256: Vec<u8>,
    pub updated_at: DateTime<Utc>,
}

/// The files of the tenant, by name.
pub async fn list(db: &impl ConnectionTrait, tenant_id: i32) -> Result<Vec<Listed>, DbErr> {
    tenant_files::Entity::find()
        .filter(Column::TenantId.eq(tenant_id))
        .select_only()
        .columns([Column::Name, Column::FileName, Column::SizeBytes, Column::Sha256, Column::UpdatedAt])
        .order_by_asc(Column::Name)
        .into_model::<Listed>()
        .all(db)
        .await
}

/// A file to store. Its name and its file name are checked before.
pub struct NewFile {
    pub name: String,
    pub file_name: String,
    pub sha256: [u8; 32],
    pub content: Vec<u8>,
}

/// What became of a file to store.
#[derive(Debug, PartialEq, Eq)]
pub enum Put {
    Stored,
    /// The tenant has [`COUNT_MAX`] other files.
    TooMany,
    /// With the other files of the tenant it is over [`TOTAL_MAX_BYTES`].
    TooLarge,
}

/// Stores a file of the tenant in the place of the one with its name, within the limits of the
/// tenant, which count the other files.
pub async fn put(db: &DatabaseConnection, tenant_id: i32, file: NewFile) -> Result<Put, DbErr> {
    let transaction = db.begin().await?;
    // Two uploads of the tenant at the same time take turns, so each one counts the other.
    tenants::Entity::find_by_id(tenant_id).lock(LockType::NoKeyUpdate).one(&transaction).await?;
    let stored: Vec<(String, i64)> = tenant_files::Entity::find()
        .filter(Column::TenantId.eq(tenant_id))
        .select_only()
        .columns([Column::Name, Column::SizeBytes])
        .into_tuple()
        .all(&transaction)
        .await?;
    let (replaced, others): (Vec<_>, Vec<_>) = stored.into_iter().partition(|(name, _)| *name == file.name);
    if others.len() >= COUNT_MAX {
        return Ok(Put::TooMany);
    }
    let total: u64 = others.iter().map(|(_, size)| u64::try_from(*size).unwrap_or(0)).sum::<u64>() + file.content.len() as u64;
    if total > TOTAL_MAX_BYTES {
        return Ok(Put::TooLarge);
    }
    // The tenant stores the new file in the place of the one with its name.
    let added = i64::try_from(file.content.len()).unwrap_or(i64::MAX) - replaced.iter().map(|(_, size)| *size).sum::<i64>();
    let row = tenant_files::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        name: ActiveValue::Set(file.name),
        file_name: ActiveValue::Set(file.file_name),
        sha256: ActiveValue::Set(file.sha256.to_vec()),
        // The table refuses a size that does not fit.
        size_bytes: ActiveValue::Set(i64::try_from(file.content.len()).unwrap_or(i64::MAX)),
        content: ActiveValue::Set(file.content),
        updated_at: ActiveValue::Set(Utc::now()),
    };
    let replace = OnConflict::columns([Column::TenantId, Column::Name]).update_columns([Column::FileName, Column::Sha256, Column::SizeBytes, Column::Content, Column::UpdatedAt]).to_owned();
    tenant_files::Entity::insert(row).on_conflict(replace).exec_without_returning(&transaction).await?;
    storage::add(&transaction, tenant_id, added).await?;
    transaction.commit().await?;
    Ok(Put::Stored)
}

/// Deletes a file of the tenant. `false`: the tenant has no file with the name.
pub async fn delete(db: &impl ConnectionTrait, tenant_id: i32, name: &str) -> Result<bool, DbErr> {
    let deleted = tenant_files::Entity::delete_many().filter(Column::TenantId.eq(tenant_id)).filter(Column::Name.eq(name)).exec(db).await?;
    Ok(deleted.rows_affected > 0)
}

/// The files of the tenant with these names, with their content, for a run. A name that the
/// tenant does not have gives nothing.
pub async fn for_run(db: &impl ConnectionTrait, tenant_id: i32, names: &[String]) -> Result<Vec<tenant_files::Model>, DbErr> {
    tenant_files::Entity::find().filter(Column::TenantId.eq(tenant_id)).filter(Column::Name.is_in(names)).all(db).await
}
