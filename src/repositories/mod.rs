// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Database access shared by the services and the background jobs.

pub mod agents;
pub mod channels;
pub mod storage;
pub mod tags;
pub mod tenants;
pub mod testcases;
pub mod timeperiods;

use sea_orm::sea_query::Expr;
use sea_orm::{ActiveValue, Condition, ConnectionTrait, DbErr, EntityTrait, QueryFilter, UpdateMany, Value};

use crate::schemas::lax::Patch;

/// Partial update of the rows of `E`: only the columns that were set are written.
pub struct Changes<E: EntityTrait> {
    update: UpdateMany<E>,
    is_empty: bool,
}

impl<E: EntityTrait> Default for Changes<E> {
    fn default() -> Self {
        Self {
            update: E::update_many(),
            is_empty: true,
        }
    }
}

impl<E: EntityTrait> Changes<E> {
    pub fn set(mut self, column: E::Column, value: impl Into<Value>) -> Self {
        self.update = self.update.col_expr(column, Expr::value(value));
        self.is_empty = false;
        self
    }

    /// Write the column only when the field was sent; an explicit `null` clears it.
    pub fn patch<T>(self, column: E::Column, patch: Patch<T>) -> Self
    where
        Option<T>: Into<Value>,
    {
        match patch.into_update() {
            Some(value) => self.set(column, value),
            None => self,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.is_empty
    }

    /// Apply the changes to the rows matching `filter`; return whether any row matched.
    pub async fn apply(self, db: &impl ConnectionTrait, filter: Condition) -> Result<bool, DbErr> {
        if self.is_empty {
            return Ok(E::find().filter(filter).one(db).await?.is_some());
        }
        let result = self.update.filter(filter).exec(db).await?;
        Ok(result.rows_affected > 0)
    }
}

/// `Set` for a value sent by the client, `NotSet` (the column default) otherwise.
pub fn optional<T: Into<Value>>(value: Option<T>) -> ActiveValue<T> {
    value.map_or(ActiveValue::NotSet, ActiveValue::Set)
}

/// Filter on the primary key, and on the tenant when given.
pub fn row_filter<C: sea_orm::ColumnTrait>(id_column: C, id: i32, tenant: Option<(C, i32)>) -> Condition {
    let condition = Condition::all().add(id_column.eq(id));
    match tenant {
        Some((tenant_column, tenant_id)) => condition.add(tenant_column.eq(tenant_id)),
        None => condition,
    }
}
