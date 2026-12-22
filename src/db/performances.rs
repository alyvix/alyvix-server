// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Per-test-case measures tables (`performances_<testcase_id>`).
//!
//! These tables are created on demand when the first measures of a test case arrive, so they have
//! no SeaORM entity: DDL and inserts are built with sea-query, and every value is a bound parameter.

use sea_orm::sea_query::{Alias, ColumnDef, Index, IndexCreateStatement, Query, Table};
use sea_orm::{
    ConnectionTrait, DbErr, FromQueryResult, JsonValue, QueryResult, Statement, TryGetable, Value,
};
use serde::Serialize;
use serde_json::Map;

use super::{quote_identifier, statement};

pub const TABLE_PREFIX: &str = "performances_";

const ID_COLUMN: &str = "id";
const EXIT_COLUMN: &str = "test_case_exit";
const SCALING_FACTOR_COLUMN: &str = "transaction_scaling_factor";
const INVALID_SCALING_FACTOR: i32 = 999;
const INSERT_BATCH_ROWS: usize = 500;

pub const SCREENSHOT_COLUMNS: [&str; 3] = [
    "transaction_screenshot",
    "transaction_annotation",
    "transaction_definition",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    BigInt,
    Int,
    Text,
}

/// Columns of a measures table, `id` excluded.
pub const COLUMNS: &[(&str, Kind)] = &[
    ("timestamp_epoch", Kind::BigInt),
    ("hostname", Kind::Text),
    ("user_id", Kind::Int),
    ("domain", Kind::Text),
    ("username", Kind::Text),
    ("test_case_name", Kind::Text),
    ("test_case_filename", Kind::Text),
    ("test_case_arguments", Kind::Text),
    ("test_case_alias", Kind::Text),
    ("test_case_execution_code", Kind::Text),
    ("test_case_duration_ms", Kind::Int),
    ("test_case_exit", Kind::Text),
    ("test_case_state", Kind::Int),
    ("transaction_name", Kind::Text),
    ("transaction_alias", Kind::Text),
    ("transaction_group", Kind::Text),
    ("transaction_detection_type", Kind::Text),
    ("transaction_timeout_ms", Kind::Int),
    ("transaction_warning_ms", Kind::Int),
    ("transaction_critical_ms", Kind::Int),
    ("transaction_performance_ms", Kind::Int),
    ("transaction_accuracy_ms", Kind::Int),
    ("transaction_exit", Kind::Text),
    ("transaction_state", Kind::Int),
    ("transaction_record_text", Kind::Text),
    ("transaction_record_extract", Kind::Text),
    ("transaction_resolution_width", Kind::Int),
    ("transaction_resolution_height", Kind::Int),
    ("transaction_scaling_factor", Kind::Int),
    ("transaction_screenshot", Kind::Text),
    ("transaction_annotation", Kind::Text),
    ("transaction_definition", Kind::Text),
    ("tenant_id", Kind::Int),
];

pub fn table_name(testcase_id: i32) -> String {
    format!("{TABLE_PREFIX}{testcase_id}")
}

fn quoted_table(testcase_id: i32) -> String {
    quote_identifier(&table_name(testcase_id))
}

/// `performances_<digits>`.
pub fn is_measures_table(name: &str) -> bool {
    name.strip_prefix(TABLE_PREFIX)
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

pub fn null_value(kind: Kind) -> Value {
    match kind {
        Kind::BigInt => Value::BigInt(None),
        Kind::Int => Value::Int(None),
        Kind::Text => Value::String(None),
    }
}

/// Positional parameters of a raw statement.
#[derive(Default)]
struct Params(Vec<Value>);

impl Params {
    fn bind(&mut self, value: impl Into<Value>) -> String {
        self.0.push(value.into());
        format!("${}", self.0.len())
    }
}

async fn scalar<T: TryGetable>(
    db: &impl ConnectionTrait,
    stmt: Statement,
) -> Result<Option<T>, DbErr> {
    match db.query_one_raw(stmt).await? {
        Some(row) => row.try_get_by::<Option<T>, _>(0usize),
        None => Ok(None),
    }
}

pub async fn exists(db: &impl ConnectionTrait, testcase_id: i32) -> Result<bool, DbErr> {
    let name = format!("public.{}", table_name(testcase_id));
    let found = scalar::<bool>(
        db,
        statement("SELECT to_regclass($1) IS NOT NULL", [name.into()]),
    )
    .await?;
    Ok(found.unwrap_or(false))
}

pub fn create_statements(
    testcase_id: i32,
) -> (
    sea_orm::sea_query::TableCreateStatement,
    [IndexCreateStatement; 2],
) {
    let name = table_name(testcase_id);
    let mut table = Table::create();
    table.table(Alias::new(&name)).if_not_exists().col(
        ColumnDef::new(Alias::new(ID_COLUMN))
            .integer()
            .not_null()
            .auto_increment()
            .primary_key(),
    );
    for (column, kind) in COLUMNS {
        let mut definition = ColumnDef::new(Alias::new(*column));
        match kind {
            Kind::BigInt => definition.big_integer(),
            Kind::Int => definition.integer(),
            Kind::Text => definition.string(),
        };
        table.col(definition);
    }
    let index = |column: &str| {
        Index::create()
            .if_not_exists()
            .name(format!("{name}_{column}_idx"))
            .table(Alias::new(&name))
            .col(Alias::new(column))
            .to_owned()
    };
    (
        table.to_owned(),
        [
            index("timestamp_epoch"),
            index("test_case_execution_code"),
        ],
    )
}

/// Create the table of the test case when missing. Must run in a transaction: the advisory lock
/// serialises concurrent first inserts of the same test case.
pub async fn ensure_table(db: &impl ConnectionTrait, testcase_id: i32) -> Result<(), DbErr> {
    if exists(db, testcase_id).await? {
        return Ok(());
    }
    db.execute_raw(statement(
        "SELECT pg_advisory_xact_lock(hashtext($1))",
        [table_name(testcase_id).into()],
    ))
    .await?;
    let (table, indexes) = create_statements(testcase_id);
    db.execute(&table).await?;
    for index in &indexes {
        db.execute(index).await?;
    }
    Ok(())
}

/// One measure, with a value for every entry of [`COLUMNS`].
pub type Row = Vec<Value>;

fn to_int(value: &JsonValue) -> Option<i64> {
    let float = match value {
        JsonValue::Bool(flag) => return Some(i64::from(*flag)),
        JsonValue::Number(number) => {
            if let Some(int) = number.as_i64() {
                return Some(int);
            }
            number.as_f64()?
        }
        JsonValue::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    float
        .is_finite()
        .then(|| float.round_ties_even())
        .filter(|rounded| *rounded >= i64::MIN as f64 && *rounded <= i64::MAX as f64)
        .map(|rounded| rounded as i64)
}

fn to_text(value: &JsonValue) -> String {
    match value {
        JsonValue::Bool(flag) => if *flag { "true" } else { "false" }.to_owned(),
        JsonValue::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn scaling_factor(value: &JsonValue) -> i32 {
    let value = match value {
        JsonValue::Array(items) if items.len() == 1 => &items[0],
        JsonValue::Array(_) => return INVALID_SCALING_FACTOR,
        other => other,
    };
    to_int(value)
        .and_then(|int| i32::try_from(int).ok())
        .unwrap_or(INVALID_SCALING_FACTOR)
}

fn is_empty(value: &JsonValue) -> bool {
    matches!(value, JsonValue::Null) || matches!(value, JsonValue::String(text) if text.is_empty() || text == "null")
}

/// Map a measure sent by the agent to the table columns, as the legacy server cast it.
///
/// Unknown keys are dropped; `null`, `""` and `"null"` become NULL.
pub fn coerce_row(measure: &Map<String, JsonValue>) -> Row {
    COLUMNS
        .iter()
        .map(|(column, kind)| {
            let Some(value) = measure.get(*column).filter(|value| !is_empty(value)) else {
                return null_value(*kind);
            };
            if *column == SCALING_FACTOR_COLUMN {
                return Value::Int(Some(scaling_factor(value)));
            }
            match kind {
                Kind::Text => Value::String(Some(to_text(value))),
                Kind::BigInt => Value::BigInt(to_int(value)),
                Kind::Int => Value::Int(to_int(value).and_then(|int| i32::try_from(int).ok())),
            }
        })
        .collect()
}

pub async fn insert_rows(
    db: &impl ConnectionTrait,
    testcase_id: i32,
    rows: Vec<Row>,
) -> Result<(), DbErr> {
    let columns: Vec<&str> = COLUMNS.iter().map(|(column, _)| *column).collect();
    insert_values(db, &table_name(testcase_id), &columns, rows).await
}

/// Insert `rows` (aligned with `columns`) into a measures table, in chunks.
pub async fn insert_values(
    db: &impl ConnectionTrait,
    table: &str,
    columns: &[&str],
    rows: Vec<Row>,
) -> Result<(), DbErr> {
    let mut rows = rows.into_iter().peekable();
    while rows.peek().is_some() {
        let mut insert = Query::insert();
        insert
            .into_table(Alias::new(table))
            .columns(columns.iter().map(|column| Alias::new(*column)));
        for row in rows.by_ref().take(INSERT_BATCH_ROWS) {
            insert
                .values(row.into_iter().map(Into::into))
                .map_err(|err| DbErr::Custom(err.to_string()))?;
        }
        db.execute(&insert).await?;
    }
    Ok(())
}

/// The measures tables of the database, by name.
pub async fn tables(db: &impl ConnectionTrait) -> Result<Vec<String>, DbErr> {
    let rows = db
        .query_all_raw(statement(
            "SELECT table_name::text FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_name LIKE $1 ORDER BY table_name",
            [format!("{TABLE_PREFIX}%").into()],
        ))
        .await?;
    let mut tables = Vec::new();
    for row in rows {
        let table: String = row.try_get_by(0usize)?;
        if is_measures_table(&table) {
            tables.push(table);
        }
    }
    Ok(tables)
}

/// The bytes of the pictures of a measure as it is stored: what a new row adds to the storage of
/// its tenant.
pub fn picture_bytes(row: &Row) -> i64 {
    COLUMNS
        .iter()
        .zip(row)
        .filter(|((column, _), _)| SCREENSHOT_COLUMNS.contains(column))
        .map(|(_, value)| match value {
            Value::String(Some(text)) => i64::try_from(text.len()).unwrap_or(i64::MAX),
            _ => 0,
        })
        .sum()
}

/// Takes the pictures out of a measure: how it is stored for a tenant without room.
pub fn drop_pictures(row: &mut Row) {
    for ((column, kind), value) in COLUMNS.iter().zip(row) {
        if SCREENSHOT_COLUMNS.contains(column) {
            *value = null_value(*kind);
        }
    }
}

/// The bytes that the pictures of the measures of each tenant take in a measures table, as the
/// database keeps them (`pg_column_size`, after its compression), so the pictures are not read.
pub async fn picture_bytes_by_tenant(db: &impl ConnectionTrait, table: &str) -> Result<Vec<(i32, i64)>, DbErr> {
    let sizes = SCREENSHOT_COLUMNS
        .iter()
        .map(|column| format!("COALESCE(pg_column_size({}), 0)", quote_identifier(column)))
        .collect::<Vec<_>>()
        .join(" + ");
    let sql = format!(
        "SELECT tenant_id, SUM({sizes})::BIGINT FROM {} WHERE tenant_id IS NOT NULL GROUP BY tenant_id",
        quote_identifier(table)
    );
    db.query_all_raw(statement(sql, []))
        .await?
        .iter()
        .map(|row| Ok((row.try_get_by(0usize)?, row.try_get_by(1usize)?)))
        .collect()
}

/// When the oldest measure of the tenant in a measures table was taken, in nanoseconds of Unix
/// time.
pub async fn oldest_of_tenant(db: &impl ConnectionTrait, table: &str, tenant_id: i32) -> Result<Option<i64>, DbErr> {
    let sql = format!("SELECT MIN(timestamp_epoch) FROM {} WHERE tenant_id = $1", quote_identifier(table));
    scalar::<i64>(db, statement(sql, [tenant_id.into()])).await
}

/// Deletes the measures of the tenant in a measures table taken before `before_ns`, with the
/// other measures of their runs; answers how many rows.
pub async fn delete_runs_before(db: &impl ConnectionTrait, table: &str, tenant_id: i32, before_ns: i64) -> Result<u64, DbErr> {
    let name = quote_identifier(table);
    let sql = format!(
        "DELETE FROM {name} WHERE tenant_id = $1 AND (timestamp_epoch < $2 OR test_case_execution_code IN \
         (SELECT test_case_execution_code FROM {name} WHERE tenant_id = $1 AND timestamp_epoch < $2))"
    );
    Ok(db.execute_raw(statement(sql, [tenant_id.into(), before_ns.into()])).await?.rows_affected())
}

/// Type of a measures table column, `id` included.
pub fn column_kind(column: &str) -> Option<Kind> {
    if column == ID_COLUMN {
        return Some(Kind::Int);
    }
    COLUMNS
        .iter()
        .find(|(name, _)| *name == column)
        .map(|(_, kind)| *kind)
}

/// All the columns of a measures table, `id` first.
pub fn all_columns() -> impl Iterator<Item = &'static str> {
    std::iter::once(ID_COLUMN).chain(COLUMNS.iter().map(|(column, _)| *column))
}

fn selected_columns(include_screenshots: bool) -> impl Iterator<Item = &'static str> {
    all_columns().filter(move |column| include_screenshots || !SCREENSHOT_COLUMNS.contains(column))
}

fn select_list(include_screenshots: bool) -> String {
    selected_columns(include_screenshots)
        .map(|column| {
            if column == EXIT_COLUMN {
                format!("CAST({0} AS BOOLEAN) AS {0}", quote_identifier(column))
            } else {
                quote_identifier(column)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn size_expression(include_screenshots: bool) -> String {
    let sizes = selected_columns(include_screenshots)
        .map(|column| format!("SUM(COALESCE(pg_column_size({}), 0))", quote_identifier(column)))
        .collect::<Vec<_>>()
        .join(" + ");
    format!("COALESCE({sizes}, 0)::BIGINT")
}

/// Measures matching a query: their storage size is known before they are fetched.
pub struct MeasureSelection {
    pub size_bytes: i64,
    sql: String,
    values: Vec<Value>,
}

impl MeasureSelection {
    pub async fn fetch(self, db: &impl ConnectionTrait) -> Result<Vec<JsonValue>, DbErr> {
        db.query_all_raw(statement(self.sql, self.values))
            .await?
            .iter()
            .map(|row| JsonValue::from_query_result(row, ""))
            .collect()
    }
}

async fn select_measures(
    db: &impl ConnectionTrait,
    testcase_id: i32,
    conditions: &str,
    params: Params,
    order_by: &str,
    include_screenshots: bool,
) -> Result<MeasureSelection, DbErr> {
    let table = quoted_table(testcase_id);
    let size_sql = format!(
        "SELECT {} FROM {table} WHERE {conditions}",
        size_expression(include_screenshots)
    );
    let size_bytes = scalar::<i64>(db, statement(size_sql, params.0.clone()))
        .await?
        .unwrap_or(0);
    let sql = format!(
        "SELECT {} FROM {table} WHERE {conditions} ORDER BY {}",
        select_list(include_screenshots),
        quote_identifier(order_by)
    );
    Ok(MeasureSelection {
        size_bytes,
        sql,
        values: params.0,
    })
}

pub async fn by_runcode(
    db: &impl ConnectionTrait,
    testcase_id: i32,
    runcode: &str,
    include_screenshots: bool,
) -> Result<MeasureSelection, DbErr> {
    let mut params = Params::default();
    let conditions = format!("test_case_execution_code = {}", params.bind(runcode));
    select_measures(
        db,
        testcase_id,
        &conditions,
        params,
        ID_COLUMN,
        include_screenshots,
    )
    .await
}

/// All the runs overlapping `[timestamp_from, timestamp_to]`, extended to whole runs.
pub async fn by_time_range(
    db: &impl ConnectionTrait,
    testcase_id: i32,
    timestamp_from: i64,
    timestamp_to: i64,
    include_screenshots: bool,
) -> Result<Option<MeasureSelection>, DbErr> {
    let table = quoted_table(testcase_id);
    let edge_runcode = |direction: &str| {
        format!(
            "SELECT test_case_execution_code FROM {table} \
             WHERE timestamp_epoch >= $1 AND timestamp_epoch <= $2 ORDER BY id {direction} LIMIT 1"
        )
    };
    let range = || [timestamp_from.into(), timestamp_to.into()];
    let Some(first) = scalar::<String>(db, statement(edge_runcode("ASC"), range())).await? else {
        return Ok(None);
    };
    let last = scalar::<String>(db, statement(edge_runcode("DESC"), range())).await?;

    let edge_timestamp = |direction: &str| {
        format!(
            "SELECT timestamp_epoch FROM {table} WHERE test_case_execution_code = $1 \
             ORDER BY id {direction} LIMIT 1"
        )
    };
    let start = scalar::<i64>(db, statement(edge_timestamp("ASC"), [first.into()])).await?;
    let end = scalar::<i64>(db, statement(edge_timestamp("DESC"), [last.into()])).await?;

    let mut params = Params::default();
    let conditions = format!(
        "timestamp_epoch >= {} AND timestamp_epoch <= {}",
        params.bind(start),
        params.bind(end)
    );
    select_measures(
        db,
        testcase_id,
        &conditions,
        params,
        ID_COLUMN,
        include_screenshots,
    )
    .await
    .map(Some)
}

/// The last run of every given agent.
pub async fn last_runs(
    db: &impl ConnectionTrait,
    testcase_id: i32,
    agent_ids: &[i32],
    tenant_id: i32,
    include_screenshots: bool,
) -> Result<Option<MeasureSelection>, DbErr> {
    let table = quoted_table(testcase_id);
    let sql = format!(
        "SELECT test_case_execution_code FROM {table} WHERE user_id = $1 AND tenant_id = $2 \
         ORDER BY timestamp_epoch DESC LIMIT 1"
    );
    let mut runcodes = Vec::new();
    for agent_id in agent_ids {
        let runcode = scalar::<String>(
            db,
            statement(sql.clone(), [(*agent_id).into(), tenant_id.into()]),
        )
        .await?;
        runcodes.extend(runcode);
    }
    if runcodes.is_empty() {
        return Ok(None);
    }
    let mut params = Params::default();
    let placeholders = runcodes
        .into_iter()
        .map(|runcode| params.bind(runcode))
        .collect::<Vec<_>>()
        .join(", ");
    let conditions = format!(
        "test_case_execution_code IN ({placeholders}) AND tenant_id = {}",
        params.bind(tenant_id)
    );
    select_measures(
        db,
        testcase_id,
        &conditions,
        params,
        "test_case_execution_code",
        include_screenshots,
    )
    .await
    .map(Some)
}

#[derive(Debug, FromQueryResult, Serialize, utoipa::ToSchema)]
pub struct RunRow {
    pub runcode: Option<String>,
    pub timestamp: Option<i64>,
    pub node: Option<String>,
    pub session: Option<String>,
    pub success: Option<bool>,
    pub screenshot_available: bool,
}

pub struct RunsFilter {
    pub failures_only: bool,
    pub agent_id: Option<i32>,
    pub tenant_id: i32,
}

fn run_filters(alias: &str, filter: &RunsFilter, params: &mut Params) -> String {
    let prefix = if alias.is_empty() {
        String::new()
    } else {
        format!("{alias}.")
    };
    let mut clauses = Vec::new();
    if let Some(agent_id) = filter.agent_id {
        clauses.push(format!(
            "lower({prefix}domain) = lower((SELECT domain FROM agents WHERE id = {}))",
            params.bind(agent_id)
        ));
        clauses.push(format!(
            "lower({prefix}username) = lower((SELECT username FROM agents WHERE id = {}))",
            params.bind(agent_id)
        ));
    }
    if filter.failures_only {
        clauses.push(format!("CAST({prefix}test_case_exit AS BOOLEAN) = false"));
    }
    if clauses.is_empty() {
        return String::new();
    }
    clauses.push(format!(
        "{prefix}tenant_id = {}",
        params.bind(filter.tenant_id)
    ));
    format!(" WHERE {}", clauses.join(" AND "))
}

/// Return `(number of runs, runs of the page)`, newest first. `page` starts from 1.
pub async fn runs_page(
    db: &impl ConnectionTrait,
    testcase_id: i32,
    page: i64,
    pagelen: i64,
    filter: &RunsFilter,
) -> Result<(i64, Vec<RunRow>), DbErr> {
    let table = quoted_table(testcase_id);

    let mut count_params = Params::default();
    let count_sql = format!(
        "SELECT COUNT(*) FROM (SELECT DISTINCT test_case_execution_code, domain, username \
         FROM {table}{}) AS tmp",
        run_filters("", filter, &mut count_params)
    );
    let total = scalar::<i64>(db, statement(count_sql, count_params.0))
        .await?
        .unwrap_or(0);

    let mut params = Params::default();
    let limit = params.bind(pagelen);
    let offset = params.bind((page - 1).max(0).saturating_mul(pagelen));
    let filters = run_filters("m", filter, &mut params);
    let page_sql = format!(
        r"SELECT DISTINCT
            m.test_case_execution_code AS runcode,
            t.mx AS timestamp,
            m.hostname AS node,
            CONCAT_WS('\', m.domain, m.username) AS session,
            CAST(m.test_case_exit AS BOOLEAN) AS success,
            (b.id IS NOT NULL) AS screenshot_available
        FROM (
            SELECT MIN(timestamp_epoch) AS mx, test_case_execution_code
            FROM {table}
            GROUP BY test_case_execution_code
            ORDER BY mx DESC
            LIMIT {limit} OFFSET {offset}
        ) t
        JOIN {table} m ON t.mx = m.timestamp_epoch
        LEFT JOIN {table} b ON b.test_case_execution_code = t.test_case_execution_code
            AND (b.transaction_screenshot IS NOT NULL
                 OR b.transaction_annotation IS NOT NULL
                 OR b.transaction_definition IS NOT NULL)
        {filters}
        ORDER BY timestamp DESC"
    );
    let rows = db
        .query_all_raw(statement(page_sql, params.0))
        .await?
        .iter()
        .map(|row: &QueryResult| RunRow::from_query_result(row, ""))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((total, rows))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn value_of(row: &Row, column: &str) -> Value {
        let index = COLUMNS
            .iter()
            .position(|(name, _)| *name == column)
            .unwrap();
        row[index].clone()
    }

    #[test]
    fn coerce_row_casts_like_the_legacy_server() {
        let measure = json!({
            "timestamp_epoch": 1_700_000_000_123_456_789_i64,
            "test_case_exit": true,
            "transaction_performance_ms": 12.5,
            "transaction_timeout_ms": "1500",
            "transaction_scaling_factor": [125],
            "transaction_group": "",
            "transaction_alias": "null",
            "domain": "DOM",
            "unknown": 1
        });
        let row = coerce_row(measure.as_object().unwrap());
        assert_eq!(row.len(), COLUMNS.len());
        assert_eq!(
            value_of(&row, "timestamp_epoch"),
            Value::BigInt(Some(1_700_000_000_123_456_789))
        );
        assert_eq!(
            value_of(&row, "test_case_exit"),
            Value::String(Some("true".into()))
        );
        assert_eq!(
            value_of(&row, "transaction_performance_ms"),
            Value::Int(Some(12))
        );
        assert_eq!(
            value_of(&row, "transaction_timeout_ms"),
            Value::Int(Some(1500))
        );
        assert_eq!(
            value_of(&row, "transaction_scaling_factor"),
            Value::Int(Some(125))
        );
        assert_eq!(value_of(&row, "transaction_group"), Value::String(None));
        assert_eq!(value_of(&row, "transaction_alias"), Value::String(None));
        assert_eq!(value_of(&row, "user_id"), Value::Int(None));
    }

    #[test]
    fn invalid_scaling_factor_becomes_999() {
        let row = coerce_row(
            json!({"transaction_scaling_factor": [1, 2]})
                .as_object()
                .unwrap(),
        );
        assert_eq!(
            value_of(&row, "transaction_scaling_factor"),
            Value::Int(Some(999))
        );
        let row = coerce_row(
            json!({"transaction_scaling_factor": "abc"})
                .as_object()
                .unwrap(),
        );
        assert_eq!(
            value_of(&row, "transaction_scaling_factor"),
            Value::Int(Some(999))
        );
    }

    #[test]
    fn measures_table_names() {
        assert!(is_measures_table("performances_12"));
        assert!(!is_measures_table("performances_"));
        assert!(!is_measures_table("performances_1a"));
        assert!(!is_measures_table("sessions"));
    }
}
