// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! One-shot copy of the legacy `alyvix_service` database into the service database.
//!
//! The legacy database is only read. Ids are preserved (sequences are realigned afterwards), the
//! legacy `sessions` table becomes `agents`, the `testcases.flow_<session id>` columns become
//! `agent_testcases` rows and every `performances_<id>` table is copied with its indexes. The
//! secrets of the legacy columns go into the secrets store, never into the new database. The
//! whole database write happens in one transaction; the secrets are stored just before it commits.
//!
//! Each static table is copied as JSON (`row_to_json` on the legacy side, `json_populate_recordset`
//! on the new side), so a renamed column is only a renamed key and a dropped column a removed key.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use futures_util::TryStreamExt;
use regex::Regex;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbErr, EntityTrait, QueryResult, StreamTrait,
    TransactionTrait, Value,
};
use serde_json::{Map, Value as Json};

use super::performances::{self, Kind, Row};
use super::{bootstrap, connect, quote_identifier, statement};
use crate::config::DatabaseConfig;
use crate::entities::agent_testcases;
use crate::secrets::{KeyOwner, SecretKey, SecretStore, SecretString};

/// Database of the Python version of the service; its name never changed.
const LEGACY_DATABASE: &str = "alyvix_service";

const MIN_LEGACY_VERSION: (u32, u32, u32) = (2, 9, 0);
const COPY_BATCH_ROWS: usize = 1_000;
const FLOW_PREFIX: &str = "flow_";

/// Where a secret column of the legacy database goes in the store.
#[derive(Debug, Clone, Copy)]
enum SecretColumn {
    AgentPassword,
    GenericKey,
    OtelAuthorization,
    OtelTenantSecret,
}

impl SecretColumn {
    fn key(self, id: i32) -> SecretKey {
        match self {
            Self::AgentPassword => SecretKey::AgentPassword(id),
            Self::GenericKey => SecretKey::TestcaseKey(KeyOwner::Generic),
            Self::OtelAuthorization => SecretKey::OtelAuthorization(id),
            Self::OtelTenantSecret => SecretKey::OtelTenantSecret(id),
        }
    }
}

/// One static table: its legacy name, its new name, the renamed columns and the secret columns.
struct TableCopy {
    legacy: &'static str,
    target: &'static str,
    renamed: &'static [(&'static str, &'static str)],
    secrets: &'static [(&'static str, SecretColumn)],
}

/// Static tables, in foreign key order.
const TABLES: [TableCopy; 10] = [
    TableCopy { legacy: "tenants", target: "tenants", renamed: &[], secrets: &[] },
    TableCopy { legacy: "timeperiods", target: "timeperiods", renamed: &[], secrets: &[] },
    TableCopy { legacy: "settings", target: "settings", renamed: &[], secrets: &[("private_key", SecretColumn::GenericKey)] },
    TableCopy {
        legacy: "sessions",
        target: "agents",
        renamed: &[("session_waiting_period", "agent_waiting_period")],
        secrets: &[("password", SecretColumn::AgentPassword)],
    },
    TableCopy { legacy: "testcases", target: "testcases", renamed: &[], secrets: &[] },
    TableCopy { legacy: "log", target: "log", renamed: &[], secrets: &[] },
    TableCopy { legacy: "nats_influx", target: "nats_influx", renamed: &[], secrets: &[] },
    TableCopy { legacy: "tags", target: "tags", renamed: &[], secrets: &[] },
    TableCopy { legacy: "tags_testcases", target: "tags_testcases", renamed: &[], secrets: &[] },
    TableCopy {
        legacy: "open_telemetry",
        target: "open_telemetry",
        renamed: &[],
        secrets: &[
            ("authorization_header", SecretColumn::OtelAuthorization),
            ("tenant_secret", SecretColumn::OtelTenantSecret),
        ],
    },
];

#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Db(#[from] DbErr),
    #[error(transparent)]
    Secrets(#[from] anyhow::Error),
}

#[derive(Debug, Default)]
pub struct MigrationReport {
    pub legacy_version: String,
    pub dry_run: bool,
    pub tables: Vec<(&'static str, i64)>,
    pub agent_testcases: usize,
    pub secrets: usize,
    pub skipped_flow_columns: Vec<String>,
    pub performances: BTreeMap<String, i64>,
}

impl fmt::Display for MigrationReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Legacy version: {}", self.legacy_version)?;
        let mode = if self.dry_run { "DRY-RUN (nothing written)" } else { "MIGRATED" };
        writeln!(f, "Mode: {mode}")?;
        writeln!(f)?;
        writeln!(f, "Tables:")?;
        for (name, count) in &self.tables {
            writeln!(f, "  {name:<20} {count:>10}")?;
        }
        writeln!(f, "  {:<20} {:>10}  (from flow_* columns)", "agent_testcases", self.agent_testcases)?;
        writeln!(f, "  {:<20} {:>10}  (into the secrets store)", "secrets", self.secrets)?;
        writeln!(f)?;
        let total: i64 = self.performances.values().sum();
        write!(f, "Measures tables: {} ({total} rows)", self.performances.len())?;
        for (name, count) in &self.performances {
            write!(f, "\n  {name:<20} {count:>10}")?;
        }
        if !self.skipped_flow_columns.is_empty() {
            write!(f, "\n\nIgnored flow columns of deleted sessions: {}", self.skipped_flow_columns.join(", "))?;
        }
        Ok(())
    }
}

pub fn parse_version(value: &str) -> Option<(u32, u32, u32)> {
    let pattern = Regex::new(r"^\s*(\d+)\.(\d+)\.(\d+)").ok()?;
    let captures = pattern.captures(value)?;
    let part = |index: usize| captures.get(index)?.as_str().parse::<u32>().ok();
    Some((part(1)?, part(2)?, part(3)?))
}

async fn count_rows(db: &impl ConnectionTrait, table: &str) -> Result<i64, DbErr> {
    let sql = format!("SELECT COUNT(*) FROM {}", quote_identifier(table));
    Ok(scalar::<i64>(db, statement(sql, [])).await?.unwrap_or(0))
}

async fn scalar<T: sea_orm::TryGetable>(db: &impl ConnectionTrait, stmt: sea_orm::Statement) -> Result<Option<T>, DbErr> {
    match db.query_one_raw(stmt).await? {
        Some(row) => row.try_get_by::<Option<T>, _>(0usize),
        None => Ok(None),
    }
}

async fn legacy_columns(db: &impl ConnectionTrait, table: &str) -> Result<HashSet<String>, DbErr> {
    db.query_all_raw(statement(
        "SELECT column_name FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = $1",
        [table.into()],
    ))
    .await?
    .iter()
    .map(|row| row.try_get_by::<String, _>(0usize))
    .collect()
}

/// Count the non-empty secret values of one legacy table, the same ones `convert_row` collects.
async fn count_secrets(db: &impl ConnectionTrait, spec: &TableCopy) -> Result<usize, DbErr> {
    let available = legacy_columns(db, spec.legacy).await?;
    let mut total = 0;
    for (column, _) in spec.secrets.iter().filter(|(column, _)| available.contains(*column)) {
        let column = quote_identifier(column);
        let sql = format!(
            "SELECT COUNT(*) FROM {} WHERE {column} IS NOT NULL AND {column}::text <> ''",
            quote_identifier(spec.legacy)
        );
        total += usize::try_from(scalar::<i64>(db, statement(sql, [])).await?.unwrap_or(0)).unwrap_or_default();
    }
    Ok(total)
}

async fn read_agent_testcases(legacy: &DatabaseConnection, report: &mut MigrationReport) -> Result<Vec<(i32, i32)>, DbErr> {
    let agent_ids: HashSet<i32> = legacy
        .query_all_raw(statement("SELECT id FROM sessions", []))
        .await?
        .iter()
        .map(|row| row.try_get_by::<i32, _>(0usize))
        .collect::<Result<_, _>>()?;
    let mut columns: Vec<String> = legacy_columns(legacy, "testcases").await?.into_iter().collect();
    columns.sort();

    let mut pairs = Vec::new();
    for column in columns {
        let Some(agent_id) = column
            .strip_prefix(FLOW_PREFIX)
            .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|id| id.parse::<i32>().ok())
        else {
            continue;
        };
        if !agent_ids.contains(&agent_id) {
            report.skipped_flow_columns.push(column);
            continue;
        }
        let sql = format!("SELECT id FROM testcases WHERE {} = true ORDER BY id", quote_identifier(&column));
        for row in legacy.query_all_raw(statement(sql, [])).await? {
            pairs.push((agent_id, row.try_get_by::<i32, _>(0usize)?));
        }
    }
    Ok(pairs)
}

async fn measures_tables(db: &impl ConnectionTrait) -> Result<BTreeMap<i32, String>, DbErr> {
    let rows = db
        .query_all_raw(statement(
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_name LIKE $1",
            [format!("{}%", performances::TABLE_PREFIX).into()],
        ))
        .await?;
    let mut tables = BTreeMap::new();
    for row in rows {
        let name = row.try_get_by::<String, _>(0usize)?;
        if !performances::is_measures_table(&name) {
            continue;
        }
        if let Some(id) = name.strip_prefix(performances::TABLE_PREFIX).and_then(|id| id.parse::<i32>().ok()) {
            tables.insert(id, name);
        }
    }
    Ok(tables)
}

async fn target_is_empty(db: &impl ConnectionTrait) -> Result<bool, DbErr> {
    for table in ["tenants", "agents", "testcases"] {
        let sql = format!("SELECT EXISTS (SELECT 1 FROM {})", quote_identifier(table));
        if scalar::<bool>(db, statement(sql, [])).await?.unwrap_or(false) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Rename and strip the keys of one legacy row; the secret values are collected in `secrets`.
fn convert_row(spec: &TableCopy, mut row: Map<String, Json>, secrets: &mut Vec<(SecretKey, String)>) -> Map<String, Json> {
    let id = row.get("id").and_then(Json::as_i64).and_then(|id| i32::try_from(id).ok()).unwrap_or_default();
    for (column, target) in spec.secrets {
        if let Some(Json::String(value)) = row.remove(*column)
            && !value.is_empty()
        {
            secrets.push((target.key(id), value));
        }
    }
    for (from, to) in spec.renamed {
        if let Some(value) = row.remove(*from) {
            row.insert((*to).to_owned(), value);
        }
    }
    row
}

async fn insert_rows(target: &DatabaseTransaction, table: &str, rows: Vec<Json>) -> Result<u64, DbErr> {
    if rows.is_empty() {
        return Ok(0);
    }
    let count = rows.len() as u64;
    let name = quote_identifier(table);
    let sql = format!("INSERT INTO {name} SELECT * FROM json_populate_recordset(NULL::{name}, $1::json)");
    target.execute_raw(statement(sql, [Json::Array(rows).to_string().into()])).await?;
    Ok(count)
}

/// Stream one static table as JSON rows into its new table.
async fn copy_table(
    spec: &TableCopy,
    legacy: &DatabaseConnection,
    target: &DatabaseTransaction,
    secrets: &mut Vec<(SecretKey, String)>,
) -> Result<u64, DbErr> {
    let sql = format!("SELECT row_to_json(t)::text FROM {} t ORDER BY t.id", quote_identifier(spec.legacy));
    let mut stream = legacy.stream_raw(statement(sql, [])).await?;
    let mut copied = 0;
    let mut batch = Vec::with_capacity(COPY_BATCH_ROWS);
    while let Some(row) = stream.try_next().await? {
        let text = row.try_get_by::<String, _>(0usize)?;
        let Ok(Json::Object(object)) = serde_json::from_str::<Json>(&text) else {
            return Err(DbErr::Custom(format!("unreadable row in {}", spec.legacy)));
        };
        batch.push(Json::Object(convert_row(spec, object, secrets)));
        if batch.len() >= COPY_BATCH_ROWS {
            copied += insert_rows(target, spec.target, std::mem::take(&mut batch)).await?;
        }
    }
    copied += insert_rows(target, spec.target, batch).await?;
    Ok(copied)
}

fn measure_value(row: &QueryResult, index: usize, kind: Kind) -> Result<Value, DbErr> {
    Ok(match kind {
        Kind::BigInt => Value::BigInt(row.try_get_by::<Option<i64>, _>(index)?),
        Kind::Int => Value::Int(row.try_get_by::<Option<i32>, _>(index)?),
        Kind::Text => Value::String(row.try_get_by::<Option<String>, _>(index)?),
    })
}

async fn copy_measures_table(
    legacy: &DatabaseConnection,
    target: &DatabaseTransaction,
    table: &str,
    columns: &[&'static str],
) -> Result<(), DbErr> {
    let kinds: Vec<Kind> = columns.iter().filter_map(|column| performances::column_kind(column)).collect();
    let select = format!(
        "SELECT {} FROM {} ORDER BY id",
        columns.iter().map(|column| quote_identifier(column)).collect::<Vec<_>>().join(", "),
        quote_identifier(table)
    );
    let mut stream = legacy.stream_raw(statement(select, [])).await?;
    let mut batch: Vec<Row> = Vec::with_capacity(COPY_BATCH_ROWS);
    while let Some(row) = stream.try_next().await? {
        let values = kinds
            .iter()
            .enumerate()
            .map(|(index, kind)| measure_value(&row, index, *kind))
            .collect::<Result<Row, DbErr>>()?;
        batch.push(values);
        if batch.len() >= COPY_BATCH_ROWS {
            performances::insert_values(target, table, columns, std::mem::take(&mut batch)).await?;
        }
    }
    performances::insert_values(target, table, columns, batch).await
}

async fn last_issued(db: &impl ConnectionTrait, sequence: Option<String>) -> Result<i64, DbErr> {
    let Some(sequence) = sequence else {
        return Ok(0);
    };
    // The name comes from pg_get_serial_sequence, so it is already quoted and qualified.
    let row = db.query_one_raw(statement(format!("SELECT last_value, is_called FROM {sequence}"), [])).await?;
    let Some(row) = row else {
        return Ok(0);
    };
    let last_value = row.try_get_by::<i64, _>(0usize)?;
    let is_called = row.try_get_by::<bool, _>(1usize)?;
    Ok(if is_called { last_value } else { last_value - 1 })
}

/// Continue from the legacy sequence, so that ids of deleted rows are never handed out again.
async fn align_sequence(
    legacy: &DatabaseConnection,
    target: &DatabaseTransaction,
    legacy_table: &str,
    table: &str,
    column: &str,
    target_sequence: Option<&str>,
) -> Result<(), DbErr> {
    let serial = "SELECT pg_get_serial_sequence($1, $2)";
    let sequence = match target_sequence {
        Some(name) => Some(name.to_owned()),
        None => scalar::<String>(target, statement(serial, [table.into(), column.into()])).await?,
    };
    let Some(sequence) = sequence else {
        return Ok(());
    };
    let legacy_sequence = scalar::<String>(legacy, statement(serial, [legacy_table.into(), column.into()])).await?;
    let max_sql = format!("SELECT COALESCE(MAX({}), 0)::BIGINT FROM {}", quote_identifier(column), quote_identifier(table));
    let max_id = scalar::<i64>(target, statement(max_sql, [])).await?.unwrap_or(0);
    let issued = last_issued(legacy, legacy_sequence).await?.max(max_id);
    let stmt = if issued > 0 {
        statement("SELECT setval($1::regclass, $2, true)", [sequence.into(), issued.into()])
    } else {
        statement("SELECT setval($1::regclass, 1, false)", [sequence.into()])
    };
    target.execute_raw(stmt).await?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub struct MigrateOptions {
    pub dry_run: bool,
    pub force: bool,
}

pub async fn migrate(
    config: &DatabaseConfig,
    password: &SecretString,
    store: &SecretStore,
    options: MigrateOptions,
) -> Result<MigrationReport, MigrationError> {
    let legacy = connect(config, password, LEGACY_DATABASE, 2).await?;
    let result = run(config, password, store, options, &legacy).await;
    legacy.close().await?;
    result
}

async fn run(
    config: &DatabaseConfig,
    password: &SecretString,
    store: &SecretStore,
    options: MigrateOptions,
    legacy: &DatabaseConnection,
) -> Result<MigrationReport, MigrationError> {
    let mut report = MigrationReport { dry_run: options.dry_run, ..MigrationReport::default() };
    report.legacy_version =
        scalar::<String>(legacy, statement("SELECT alyvix_service_version FROM settings ORDER BY id LIMIT 1", []))
            .await?
            .unwrap_or_default();
    let version = parse_version(&report.legacy_version)
        .ok_or_else(|| MigrationError::Invalid(format!("unrecognised legacy version {:?}", report.legacy_version)))?;
    if version < MIN_LEGACY_VERSION {
        return Err(MigrationError::Invalid(format!(
            "legacy database version {} is older than 2.9.0: start the legacy service once to upgrade it, then retry",
            report.legacy_version
        )));
    }
    for spec in &TABLES {
        report.tables.push((spec.legacy, count_rows(legacy, spec.legacy).await?));
        // A dry run never reaches the store, so the secrets are counted here; a real run
        // replaces this with the number actually stored.
        report.secrets += count_secrets(legacy, spec).await?;
    }

    let pairs = read_agent_testcases(legacy, &mut report).await?;
    report.agent_testcases = pairs.len();

    let measures = measures_tables(legacy).await?;
    let mut measures_columns: BTreeMap<i32, Vec<&'static str>> = BTreeMap::new();
    for (testcase_id, name) in &measures {
        let available = legacy_columns(legacy, name).await?;
        measures_columns.insert(*testcase_id, performances::all_columns().filter(|column| available.contains(*column)).collect());
        report.performances.insert(name.clone(), count_rows(legacy, name).await?);
    }

    if options.dry_run {
        return Ok(report);
    }

    bootstrap::ensure_database(config, password, &config.name).await?;
    let target = connect(config, password, &config.name, 2).await?;
    let copy = TargetCopy { legacy, store, options, pairs: &pairs, measures: &measures, measures_columns: &measures_columns };
    let result = copy.write(&target).await;
    target.close().await?;
    report.secrets = result?;
    Ok(report)
}

/// What `write` needs besides the target connection.
struct TargetCopy<'a> {
    legacy: &'a DatabaseConnection,
    store: &'a SecretStore,
    options: MigrateOptions,
    pairs: &'a [(i32, i32)],
    measures: &'a BTreeMap<i32, String>,
    measures_columns: &'a BTreeMap<i32, Vec<&'static str>>,
}

impl TargetCopy<'_> {
    /// Copy everything; returns the number of secrets stored.
    async fn write(&self, target: &DatabaseConnection) -> Result<usize, MigrationError> {
        let legacy = self.legacy;
        bootstrap::run_migrations(target).await?;
        if !self.options.force && !target_is_empty(target).await? {
            return Err(MigrationError::Invalid(
                "the service database already contains data: use --force to overwrite it".to_owned(),
            ));
        }

        let txn = target.begin().await?;
        for name in measures_tables(&txn).await?.into_values() {
            txn.execute_unprepared(&format!("DROP TABLE {}", quote_identifier(&name))).await?;
        }
        let truncated = std::iter::once("agent_testcases")
            .chain(TABLES.iter().map(|spec| spec.target))
            .map(quote_identifier)
            .collect::<Vec<_>>()
            .join(", ");
        txn.execute_unprepared(&format!("TRUNCATE {truncated} RESTART IDENTITY CASCADE")).await?;

        let mut secrets = Vec::new();
        for spec in &TABLES {
            let copied = copy_table(spec, legacy, &txn, &mut secrets).await?;
            tracing::info!("Copied {copied} rows of {} into {}", spec.legacy, spec.target);
        }
        for chunk in self.pairs.chunks(COPY_BATCH_ROWS) {
            let rows = chunk.iter().map(|(agent_id, testcase_id)| agent_testcases::ActiveModel {
                agent_id: sea_orm::Set(*agent_id),
                testcase_id: sea_orm::Set(*testcase_id),
            });
            agent_testcases::Entity::insert_many(rows).exec_without_returning(&txn).await?;
        }

        for (testcase_id, name) in self.measures {
            let (table, indexes) = performances::create_statements(*testcase_id);
            txn.execute(&table).await?;
            for index in &indexes {
                txn.execute(index).await?;
            }
            let columns = self.measures_columns.get(testcase_id).map(Vec::as_slice).unwrap_or_default();
            copy_measures_table(legacy, &txn, name, columns).await?;
            align_sequence(legacy, &txn, name, name, "id", None).await?;
            tracing::info!("Copied {name}");
        }

        for spec in &TABLES {
            align_sequence(legacy, &txn, spec.legacy, spec.target, "id", None).await?;
        }
        align_sequence(legacy, &txn, "testcases", "testcases", "order_id", Some("testcases_order_id_seq")).await?;
        bootstrap::sync_service_version(&txn).await?;

        // The secrets go to the store before the commit: if the commit fails they are orphans,
        // which the orchestrator removes; the other way round a committed row could miss its
        // secret.
        for (key, value) in &secrets {
            self.store.put(*key, value)?;
        }
        txn.commit().await?;
        Ok(secrets.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_legacy_versions() {
        assert_eq!(parse_version("2.9.0b0"), Some((2, 9, 0)));
        assert_eq!(parse_version(" 3.10.2"), Some((3, 10, 2)));
        assert_eq!(parse_version("2.9"), None);
    }

    #[test]
    fn legacy_session_rows_lose_their_password_and_rename_columns() {
        let Json::Object(row) = serde_json::json!({"id": 12, "domain": "HOST", "password": "p4ss", "session_waiting_period": 5})
        else {
            unreachable!()
        };
        let mut secrets = Vec::new();
        let converted = convert_row(&TABLES[3], row, &mut secrets);
        assert!(!converted.contains_key("password"));
        assert_eq!(converted["agent_waiting_period"], 5);
        assert_eq!(secrets, vec![(SecretKey::AgentPassword(12), "p4ss".to_owned())]);
    }
}
