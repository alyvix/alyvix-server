// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use sea_orm::{ConnectionTrait, DbErr, EntityTrait, FromQueryResult, Value};

use crate::db;
use crate::entities::testcases;
use crate::schemas::catalog::TestcaseOut;

const LIST_WITH_TAGS: &str = "\
SELECT t.id, t.name, t.filename, t.arguments, t.compression, t.timeperiod_id, t.tenant_id, \
COALESCE(jsonb_agg(jsonb_build_object('id', g.id, 'name', g.name)) FILTER (WHERE g.id IS NOT NULL), '[]'::jsonb) AS tags \
FROM testcases t \
LEFT OUTER JOIN tags_testcases tt ON tt.testcase_id = t.id \
LEFT OUTER JOIN tags g ON tt.tag_id = g.id AND t.tenant_id = g.tenant_id \
WHERE ($1::integer IS NULL OR t.tenant_id = $1) AND ($2::integer IS NULL OR t.id = $2) \
GROUP BY t.id ORDER BY t.id";

impl FromQueryResult for TestcaseOut {
    fn from_query_result(row: &sea_orm::QueryResult, pre: &str) -> Result<Self, DbErr> {
        Ok(Self {
            id: row.try_get(pre, "id")?,
            name: row.try_get(pre, "name")?,
            filename: row.try_get(pre, "filename")?,
            arguments: row.try_get(pre, "arguments")?,
            compression: row.try_get(pre, "compression")?,
            timeperiod_id: row.try_get(pre, "timeperiod_id")?,
            tenant_id: row.try_get(pre, "tenant_id")?,
            tags: row.try_get(pre, "tags")?,
        })
    }
}

/// Test cases with their tags as `[{id, name}]`; `tenant_id = None` means every tenant.
pub async fn list_with_tags(
    db: &impl ConnectionTrait,
    tenant_id: Option<i32>,
    testcase_id: Option<i32>,
) -> Result<Vec<TestcaseOut>, DbErr> {
    let statement = db::statement(LIST_WITH_TAGS, [Value::from(tenant_id), Value::from(testcase_id)]);
    let rows = db.query_all_raw(statement).await?;
    rows.iter().map(|row| TestcaseOut::from_query_result(row, "")).collect()
}

pub async fn get(db: &impl ConnectionTrait, testcase_id: i32) -> Result<Option<testcases::Model>, DbErr> {
    testcases::Entity::find_by_id(testcase_id).one(db).await
}
