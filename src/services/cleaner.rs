// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Retention of measures and logs, and with the switch `alpha.enabled` on, of the runs of the new
//! test cases (`alpha::retention`).
//!
//! Runs periodically and after a change of the retention settings; a lock prevents two
//! concurrent runs.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{Duration, Local, NaiveDate, NaiveDateTime, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter, QueryOrder, TransactionTrait,
};
use tokio::sync::Mutex;

use crate::db::performances::{TABLE_PREFIX, is_measures_table};
use crate::db::{quote_identifier, statement};
use crate::entities::{log, settings};

const DAILY_LOG_FILE: &str = "%Y%m%d_AlyvixService.log";
const TIMESTAMPED_LOG_FILE: &str = "%Y%m%d%H%M%S_AlyvixService.log";

fn log_file_date(name: &str) -> Option<NaiveDateTime> {
    NaiveDate::parse_from_str(name, DAILY_LOG_FILE)
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .or_else(|| NaiveDateTime::parse_from_str(name, TIMESTAMPED_LOG_FILE).ok())
}

fn remove_old_log_files(log_dir: &Path, cutoff: NaiveDateTime) -> Result<()> {
    if !log_dir.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(log_dir).with_context(|| format!("read {}", log_dir.display()))? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let expired = entry
            .file_name()
            .to_str()
            .and_then(log_file_date)
            .is_some_and(|date| date <= cutoff);
        if expired {
            match std::fs::remove_file(entry.path()) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                    return Err(err).with_context(|| format!("remove {}", entry.path().display()));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn cutoff(hours: i32) -> chrono::DateTime<Local> {
    Local::now() - Duration::hours(i64::from(hours))
}

pub struct Cleaner {
    db: DatabaseConnection,
    /// The log folders of both services: the orchestrator cleans them all.
    log_dirs: Vec<PathBuf>,
    /// The switch `alpha.enabled`: the schema of the new test cases exists.
    alpha: bool,
    lock: Mutex<()>,
}

impl Cleaner {
    pub fn new(db: DatabaseConnection, log_dirs: Vec<PathBuf>, alpha: bool) -> Self {
        Self {
            db,
            log_dirs,
            alpha,
            lock: Mutex::new(()),
        }
    }

    pub async fn clean(&self, vacuum: bool) -> Result<()> {
        let _running = self.lock.lock().await;
        // It logs its own failures and returns none, so it never stops the cleaning below.
        if self.alpha {
            crate::alpha::retention::pass(&self.db, Utc::now()).await;
        }
        let transaction = self.db.begin().await?;
        let setting = settings::Entity::find()
            .order_by_asc(settings::Column::Id)
            .one(&transaction)
            .await?
            .context("the settings row is missing")?;
        let log_cutoff = cutoff(setting.log_retention_period);
        log::Entity::delete_many()
            .filter(log::Column::Date.lte(log_cutoff.fixed_offset()))
            .exec(&transaction)
            .await?;

        let tables = transaction
            .query_all_raw(statement(
                "SELECT table_name::text FROM information_schema.tables \
                 WHERE table_schema = 'public' AND table_name LIKE $1 ORDER BY table_name",
                [format!("{TABLE_PREFIX}%").into()],
            ))
            .await?;
        for row in tables {
            let table: String = row.try_get_by(0usize)?;
            if !is_measures_table(&table) {
                continue;
            }
            clean_table(&transaction, &table, setting.successful_retention_period, true).await?;
            clean_table(&transaction, &table, setting.failed_retention_period, false).await?;
        }
        transaction.commit().await?;

        let log_dirs = self.log_dirs.clone();
        let file_cutoff = log_cutoff.naive_local();
        tokio::task::spawn_blocking(move || log_dirs.iter().try_for_each(|dir| remove_old_log_files(dir, file_cutoff))).await??;

        if vacuum {
            self.db.execute_unprepared("VACUUM (FULL, ANALYZE)").await?;
        }
        Ok(())
    }
}

/// Delete the runs older than the retention, including the whole run of the newest expired row.
async fn clean_table(
    db: &impl ConnectionTrait,
    table: &str,
    retention_hours: i32,
    successful: bool,
) -> Result<(), DbErr> {
    let name = quote_identifier(table);
    let cutoff_ns = cutoff(retention_hours).timestamp_nanos_opt().unwrap_or(i64::MIN);
    let exit_condition = if successful {
        "test_case_exit = 'true'"
    } else {
        "test_case_exit != 'true'"
    };
    let last_runcode = db
        .query_one_raw(statement(
            format!(
                "SELECT test_case_execution_code FROM {name} WHERE id IN \
                 (SELECT MAX(id) FROM {name} WHERE timestamp_epoch <= $1 AND {exit_condition})"
            ),
            [cutoff_ns.into()],
        ))
        .await?
        .map(|row| row.try_get_by::<Option<String>, _>(0usize))
        .transpose()?
        .flatten();
    let Some(last_runcode) = last_runcode else {
        return Ok(());
    };
    db.execute_raw(statement(
        format!(
            "DELETE FROM {name} WHERE (timestamp_epoch <= $1 AND {exit_condition}) \
             OR test_case_execution_code = $2"
        ),
        [cutoff_ns.into(), last_runcode.into()],
    ))
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::log_file_date;

    #[test]
    fn log_file_names() {
        assert!(log_file_date("20240101_AlyvixService.log").is_some());
        assert!(log_file_date("20240101120000_AlyvixService.log").is_some());
        assert!(log_file_date("AlyvixService.log").is_none());
    }
}
