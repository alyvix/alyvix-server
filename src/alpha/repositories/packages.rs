// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The allow list of the Python packages of a tenant. Every function takes the tenant.

use sea_orm::{ActiveValue, ColumnTrait, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter, QueryOrder, TransactionTrait};

use crate::alpha::entities::tenant_packages;

/// The packages that the tenant allows, by name.
pub async fn of_tenant(db: &impl ConnectionTrait, tenant_id: i32) -> Result<Vec<tenant_packages::Model>, DbErr> {
    tenant_packages::Entity::find().filter(tenant_packages::Column::TenantId.eq(tenant_id)).order_by_asc(tenant_packages::Column::Name).all(db).await
}

/// A package of an allow list.
pub struct Allowed {
    /// As the package index writes it.
    pub name: String,
    pub version: String,
    /// The SHA-256 of each of its files that may be installed, sorted, each once.
    pub hashes: Vec<[u8; 32]>,
}

/// Puts `packages` in the place of the list of the tenant, all of them or none. Each name is
/// once in `packages`.
pub async fn replace(db: &DatabaseConnection, tenant_id: i32, packages: Vec<Allowed>) -> Result<Vec<tenant_packages::Model>, DbErr> {
    let transaction = db.begin().await?;
    tenant_packages::Entity::delete_many().filter(tenant_packages::Column::TenantId.eq(tenant_id)).exec(&transaction).await?;
    let rows = packages.into_iter().map(|package| tenant_packages::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        name: ActiveValue::Set(package.name),
        version: ActiveValue::Set(package.version),
        hashes: ActiveValue::Set(package.hashes.iter().map(|hash| hash.to_vec()).collect()),
    });
    tenant_packages::Entity::insert_many(rows).exec_without_returning(&transaction).await?;
    let list = of_tenant(&transaction, tenant_id).await?;
    transaction.commit().await?;
    Ok(list)
}
