// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The storage quota of a tenant. `tenants.storage_used_bytes` holds the bytes that the tenant
//! stores in the database; its limit is `tenants.storage_quota_mb`, or the default of the server
//! (`server.tenant_storage_quota_mb`) when it has none.
//!
//! What counts is what grows with the use of a tenant: the archives of the revisions, the files of
//! the tenant, the pictures and the artifacts of the runs (schema `alpha`), and the pictures of
//! the measures of Alyvix 4. The other rows of a run, the table `log` and the tenant folders on
//! disk do not count. Every write adds what it stores, in its own transaction ([`add`]); the
//! cleaner counts again from the tables in every pass ([`count`]), which takes away what the
//! retention and the trim removed.

use std::collections::HashMap;

use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QuerySelect, Statement};

use crate::db::{performances, statement};
use crate::entities::tenants::{self, Column};

pub const MIB: i64 = 1024 * 1024;
/// The code of a write that is refused, or of a run that is not stored, because its tenant has no
/// room left.
pub const STORAGE_FULL: &str = "storage_full";

/// The bytes of the archives of the revisions of each tenant.
const REVISION_BYTES: &str = "SELECT t.tenant_id, SUM(r.size_bytes)::bigint FROM alpha.testcase_revisions r \
     JOIN alpha.testcases t ON t.id = r.testcase_id GROUP BY t.tenant_id";
/// The bytes of the files of each tenant.
const FILE_BYTES: &str = "SELECT tenant_id, SUM(size_bytes)::bigint FROM alpha.tenant_files GROUP BY tenant_id";
/// The bytes of the pictures of each tenant.
const PICTURE_BYTES: &str = "SELECT tenant_id, SUM(size_bytes)::bigint FROM alpha.blobs GROUP BY tenant_id";
/// The bytes of the artifacts of the runs of each tenant.
const ARTIFACT_BYTES: &str = "SELECT r.tenant_id, SUM(a.size_bytes)::bigint FROM alpha.run_artifacts a \
     JOIN alpha.runs r ON r.id = a.run_id AND r.started_at = a.started_at GROUP BY r.tenant_id";

/// A tenant that uses all of its storage quota.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Full {
    pub used_bytes: i64,
    pub quota_mb: i64,
}

impl Full {
    /// The numbers for a message, such as `51200 of 51200 MiB`.
    pub fn numbers(&self) -> String {
        format!("{} of {} MiB", self.used_bytes / MIB, self.quota_mb)
    }
}

/// The quota of a tenant in MiB: its own, or `default_mb`. 0: no limit.
pub fn effective_quota_mb(own: Option<i32>, default_mb: u32) -> i64 {
    own.map_or(i64::from(default_mb), i64::from)
}

/// `Err` when the tenant has a quota and uses all of it. A tenant that is not found has room: the
/// write that follows finds it missing.
pub async fn room(db: &impl ConnectionTrait, tenant_id: i32, default_mb: u32) -> Result<Result<(), Full>, DbErr> {
    let row: Option<(Option<i32>, i64)> = tenants::Entity::find_by_id(tenant_id)
        .select_only()
        .columns([Column::StorageQuotaMb, Column::StorageUsedBytes])
        .into_tuple()
        .one(db)
        .await?;
    let Some((own, used_bytes)) = row else {
        return Ok(Ok(()));
    };
    let quota_mb = effective_quota_mb(own, default_mb);
    Ok(if quota_mb > 0 && used_bytes >= quota_mb.saturating_mul(MIB) { Err(Full { used_bytes, quota_mb }) } else { Ok(()) })
}

/// Adds the bytes that a write stores, less what it replaced, in the transaction of the write.
/// The row of the tenant stays locked until the commit, so this is the last step of the write.
pub async fn add(db: &impl ConnectionTrait, tenant_id: i32, bytes: i64) -> Result<(), DbErr> {
    if bytes != 0 {
        let sql = "UPDATE tenants SET storage_used_bytes = GREATEST(storage_used_bytes + $2, 0) WHERE id = $1";
        db.execute_raw(statement(sql, [tenant_id.into(), bytes.into()])).await?;
    }
    Ok(())
}

/// What a tenant stores, in bytes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// The archives of the revisions and the files of the tenant: no clean-up removes them.
    pub kept: i64,
    /// The pictures and the artifacts of the runs and the pictures of the measures: they go with
    /// their runs.
    pub runs: i64,
}

impl Usage {
    pub fn total(self) -> i64 {
        self.kept.saturating_add(self.runs)
    }
}

/// The bytes of each tenant that a query of two columns answers.
async fn sums(db: &impl ConnectionTrait, query: Statement) -> Result<Vec<(i32, i64)>, DbErr> {
    db.query_all_raw(query).await?.iter().map(|row| Ok((row.try_get_by(0_usize)?, row.try_get_by(1_usize)?))).collect()
}

/// Counts again from the tables what every tenant stores, and writes it to the row of the tenant.
/// `alpha`: the schema of the new test cases exists. A tenant that stores nothing is not in the
/// answer.
pub async fn count(db: &impl ConnectionTrait, alpha: bool) -> Result<HashMap<i32, Usage>, DbErr> {
    let mut usage: HashMap<i32, Usage> = HashMap::new();
    if alpha {
        for (sql, kept) in [(REVISION_BYTES, true), (FILE_BYTES, true), (PICTURE_BYTES, false), (ARTIFACT_BYTES, false)] {
            for (tenant_id, bytes) in sums(db, statement(sql, [])).await? {
                let tenant = usage.entry(tenant_id).or_default();
                if kept { tenant.kept += bytes } else { tenant.runs += bytes }
            }
        }
    }
    for table in performances::tables(db).await? {
        for (tenant_id, bytes) in performances::picture_bytes_by_tenant(db, &table).await? {
            usage.entry(tenant_id).or_default().runs += bytes;
        }
    }
    let rows: Vec<(i32, i64)> = tenants::Entity::find().select_only().columns([Column::Id, Column::StorageUsedBytes]).into_tuple().all(db).await?;
    for (tenant_id, stored) in rows {
        let counted = usage.get(&tenant_id).copied().unwrap_or_default().total();
        if counted != stored {
            let sql = "UPDATE tenants SET storage_used_bytes = $2 WHERE id = $1";
            db.execute_raw(statement(sql, [tenant_id.into(), counted.into()])).await?;
        }
    }
    Ok(usage)
}

/// Sets the own quota of a tenant in MiB, `None` for the default of the server. `false`: no such
/// tenant.
pub async fn set_quota(db: &impl ConnectionTrait, tenant_id: i32, quota_mb: Option<i32>) -> Result<bool, DbErr> {
    let updated = tenants::Entity::update_many().col_expr(Column::StorageQuotaMb, Expr::value(quota_mb)).filter(Column::Id.eq(tenant_id)).exec(db).await?;
    Ok(updated.rows_affected > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tenant_takes_its_own_quota_or_the_default_and_zero_is_no_limit() {
        assert_eq!(effective_quota_mb(None, 51_200), 51_200);
        assert_eq!(effective_quota_mb(Some(10), 51_200), 10);
        assert_eq!(effective_quota_mb(Some(0), 51_200), 0);
        assert_eq!(effective_quota_mb(None, 0), 0);
        assert_eq!(Full { used_bytes: 51_200 * MIB + 5, quota_mb: 51_200 }.numbers(), "51200 of 51200 MiB");
    }
}
