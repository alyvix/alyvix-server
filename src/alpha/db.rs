// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The schema `alpha` of the database: made and upgraded by the orchestrator, and only while
//! `alpha.enabled` is true. The web server waits until it is current, as it does for the public
//! schema.

use migration::MigratorTrait;
use migration::alpha::{Migrator, SCHEMA};
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbErr, TransactionTrait};

use crate::db::statement;

/// A transaction where a name without a schema is a name of `alpha`. The migration library
/// writes the table of the applied migrations without a schema: here it is the one of `alpha`,
/// not the one of the public schema, which belongs to the other list of migrations.
async fn in_schema(db: &DatabaseConnection) -> Result<DatabaseTransaction, DbErr> {
    let transaction = db.begin().await?;
    transaction.execute_unprepared(&format!("SET LOCAL search_path TO {SCHEMA}, public")).await?;
    Ok(transaction)
}

/// Makes the schema when it is missing and applies its pending migrations, all or none.
pub async fn migrate(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_unprepared(&format!("CREATE SCHEMA IF NOT EXISTS {SCHEMA}")).await?;
    let transaction = in_schema(db).await?;
    Migrator::up(&transaction, None).await?;
    transaction.commit().await
}

/// The tables whose rows keep their tenant: their key to the tenant refuses its delete.
const KEEPING_THE_TENANT: [&str; 5] = ["testcases", "schedules", "runners", "blobs", "runs"];

async fn schema_exists(db: &impl ConnectionTrait) -> Result<bool, DbErr> {
    Ok(db.query_one_raw(statement("SELECT 1 FROM pg_namespace WHERE nspname = $1", [SCHEMA.into()])).await?.is_some())
}

/// The schema is there and none of its migrations is pending. Nothing is written.
pub async fn schema_is_current(db: &DatabaseConnection) -> Result<bool, DbErr> {
    if !schema_exists(db).await? {
        return Ok(false);
    }
    let transaction = in_schema(db).await?;
    Ok(Migrator::get_pending_migrations_read_only(&transaction).await?.is_empty())
}

/// The tenant has rows in the schema that keep it: a delete of the tenant would fail. `false`
/// when there is no schema, as when the switch was never on.
pub async fn keeps_tenant(db: &impl ConnectionTrait, tenant_id: i32) -> Result<bool, DbErr> {
    if !schema_exists(db).await? {
        return Ok(false);
    }
    let any = KEEPING_THE_TENANT.map(|table| format!("EXISTS (SELECT 1 FROM {SCHEMA}.{table} WHERE tenant_id = $1)")).join(" OR ");
    let row = db.query_one_raw(statement(format!("SELECT {any}"), [tenant_id.into()])).await?;
    row.map_or(Ok(false), |row| row.try_get_by_index(0))
}

/// A database of its own for one test, on the PostgreSQL server of `ALYVIX_TEST_DATABASE_URL`.
#[cfg(test)]
pub mod testing {
    use std::str::FromStr;

    use migration::MigratorTrait;
    use sea_orm::sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use sea_orm::{ConnectionTrait, DatabaseConnection};

    use crate::db::{SEARCH_PATH, quote_identifier};

    /// Why a test that needs a database is not run with the others.
    pub const NEEDS_SERVER: &str = "ALYVIX_TEST_DATABASE_URL must name a PostgreSQL server for tests";

    pub struct TestDatabase {
        pub db: DatabaseConnection,
        server: DatabaseConnection,
        name: String,
    }

    async fn connect(options: PgConnectOptions) -> DatabaseConnection {
        DatabaseConnection::from(PgPoolOptions::new().max_connections(2).connect_with(options).await.unwrap())
    }

    impl TestDatabase {
        /// A new database with the public schema of Alyvix 4 and nothing else.
        pub async fn create() -> Self {
            let options = PgConnectOptions::from_str(&std::env::var("ALYVIX_TEST_DATABASE_URL").expect(NEEDS_SERVER)).unwrap();
            let server = connect(options.clone()).await;
            let name = format!("alyvix_test_{}", uuid::Uuid::new_v4().simple());
            server.execute_unprepared(&format!("CREATE DATABASE {}", quote_identifier(&name))).await.unwrap();
            let db = connect(options.database(&name).options([("search_path", SEARCH_PATH)])).await;
            migration::Migrator::up(&db, None).await.unwrap();
            Self { db, server, name }
        }

        /// The same, with the schema `alpha`.
        pub async fn with_alpha() -> Self {
            let database = Self::create().await;
            super::migrate(&database.db).await.unwrap();
            database
        }

        pub async fn drop(self) {
            self.db.close().await.unwrap();
            self.server.execute_unprepared(&format!("DROP DATABASE {}", quote_identifier(&self.name))).await.unwrap();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use chrono::{TimeZone, Utc};
    use sea_orm::{ActiveEnum, ActiveModelTrait, ActiveValue, ColumnTrait, EntityTrait, Iterable, QueryFilter, Value};
    use serde_json::json;
    use uuid::Uuid;

    use super::testing::TestDatabase;
    use super::*;
    use crate::alpha::entities::enums::{
        ArtifactKind, BlobCodec, BlobKind, BrowserEngine, Platform, RevisionOrigin, RunExit, RunTrigger, ScreenshotRole,
        SpanKind, SpanStatus, TimingSource, TokenRole, ValueKind,
    };
    use crate::alpha::entities::{
        access_tokens, blobs, edit_leases, runners, schedules, tenant_packages, testcase_revisions, testcases,
    };
    use crate::alpha::repositories::partitions::{self, Month};
    use crate::db::bootstrap;
    use crate::entities::tenants;

    async fn count(db: &DatabaseConnection, sql: &str, values: Vec<Value>) -> i64 {
        let row = db.query_one_raw(statement(sql, values)).await.unwrap().unwrap();
        row.try_get_by_index(0).unwrap()
    }

    pub(crate) async fn tenant(db: &DatabaseConnection, name: &str) -> i32 {
        let tenant = tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() };
        tenant.insert(db).await.unwrap().id
    }

    /// A test case with one revision, which is its head.
    pub(crate) async fn testcase(db: &DatabaseConnection, tenant_id: i32, name: &str) -> (Uuid, Uuid) {
        let (id, revision) = (Uuid::new_v4(), Uuid::new_v4());
        testcases::ActiveModel {
            id: ActiveValue::Set(id),
            tenant_id: ActiveValue::Set(tenant_id),
            name: ActiveValue::Set(name.to_owned()),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        testcase_revisions::ActiveModel {
            id: ActiveValue::Set(revision),
            testcase_id: ActiveValue::Set(id),
            logic_sha256: ActiveValue::Set(vec![1; 32]),
            content_sha256: ActiveValue::Set(vec![2; 32]),
            archive: ActiveValue::Set(b"archive".to_vec()),
            graph: ActiveValue::Set(json!({"nodes": []})),
            required_capabilities: ActiveValue::Set(vec!["web".to_owned(), "vision".to_owned()]),
            size_bytes: ActiveValue::Set(7),
            origin: ActiveValue::Set(RevisionOrigin::Editor),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        let mut head: testcases::ActiveModel = testcases::Entity::find_by_id(id).one(db).await.unwrap().unwrap().into();
        head.head_revision_id = ActiveValue::Set(Some(revision));
        head.update(db).await.unwrap();
        (id, revision)
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn the_schema_is_made_on_request_and_keeps_its_own_list_of_migrations() {
        let database = TestDatabase::create().await;
        let db = &database.db;
        let schemas = "SELECT count(*) FROM pg_namespace WHERE nspname = 'alpha'";
        let public = "SELECT count(*) FROM public.seaql_migrations";

        // Without the switch nobody calls `migrate`: the database is the one of Alyvix 4.
        assert!(!schema_is_current(db).await.unwrap());
        assert_eq!(count(db, schemas, vec![]).await, 0);
        let applied = count(db, public, vec![]).await;

        migrate(db).await.unwrap();
        assert!(schema_is_current(db).await.unwrap());
        // A second start changes nothing.
        migrate(db).await.unwrap();
        assert_eq!(count(db, "SELECT count(*) FROM alpha.seaql_migrations", vec![]).await, 10);
        // The list of the public schema did not see the new migrations, and is still current.
        assert_eq!(count(db, public, vec![]).await, applied);
        assert!(bootstrap::schema_is_current(db).await.unwrap());

        // The whole schema goes away in one statement, and comes back at the next start.
        db.execute_unprepared("DROP SCHEMA alpha CASCADE").await.unwrap();
        assert!(!schema_is_current(db).await.unwrap());
        migrate(db).await.unwrap();
        assert!(schema_is_current(db).await.unwrap());
        database.drop().await;
    }

    async fn labels(db: &DatabaseConnection, name: &str) -> Vec<String> {
        let sql = "SELECT e.enumlabel FROM pg_enum e JOIN pg_type t ON t.oid = e.enumtypid \
                   JOIN pg_namespace n ON n.oid = t.typnamespace \
                   WHERE n.nspname = 'alpha' AND t.typname = $1 ORDER BY e.enumsortorder";
        let rows = db.query_all_raw(statement(sql, [name.into()])).await.unwrap();
        rows.iter().map(|row| row.try_get_by_index(0).unwrap()).collect()
    }

    async fn same_values<E>(db: &DatabaseConnection)
    where
        E: ActiveEnum<Value = String> + Iterable,
    {
        let name = E::name().to_string();
        let ours: Vec<String> = E::iter().map(|variant| variant.to_value()).collect();
        assert_eq!(labels(db, &name).await, ours, "{name}");
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn the_rust_enums_have_the_values_of_the_database() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        same_values::<RevisionOrigin>(db).await;
        same_values::<TokenRole>(db).await;
        same_values::<BlobKind>(db).await;
        same_values::<BlobCodec>(db).await;
        same_values::<RunTrigger>(db).await;
        same_values::<RunExit>(db).await;
        same_values::<Platform>(db).await;
        same_values::<BrowserEngine>(db).await;
        same_values::<SpanKind>(db).await;
        same_values::<SpanStatus>(db).await;
        same_values::<TimingSource>(db).await;
        same_values::<ValueKind>(db).await;
        same_values::<ScreenshotRole>(db).await;
        same_values::<ArtifactKind>(db).await;
        // No type of the database is without its enum above.
        let types = "SELECT count(*) FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
                     WHERE n.nspname = 'alpha' AND t.typtype = 'e'";
        assert_eq!(count(db, types, vec![]).await, 14);
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn the_entities_write_and_read_the_static_tables() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let tenant_id = tenant(db, "acme").await;
        let (testcase_id, revision_id) = testcase(db, tenant_id, "login").await;
        let later = Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap();

        let revision = testcase_revisions::Entity::find_by_id(revision_id).one(db).await.unwrap().unwrap();
        assert_eq!(revision.origin, RevisionOrigin::Editor);
        assert_eq!(revision.required_capabilities, ["web", "vision"]);
        assert_eq!(revision.archive, b"archive");
        assert_eq!(revision.graph, json!({"nodes": []}));
        let by_origin = testcase_revisions::Entity::find()
            .filter(testcase_revisions::Column::Origin.eq(RevisionOrigin::Editor))
            .all(db)
            .await
            .unwrap();
        assert_eq!(by_origin.len(), 1);

        let schedule = schedules::ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            testcase_id: ActiveValue::Set(testcase_id),
            interval_minutes: ActiveValue::Set(5),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        assert!(schedule.enabled && schedule.revision_id.is_none());
        assert_eq!(schedule.parameters, json!({}));

        edit_leases::ActiveModel {
            testcase_id: ActiveValue::Set(testcase_id),
            holder: ActiveValue::Set("ada".to_owned()),
            client_id: ActiveValue::Set("studio-1".to_owned()),
            expires_at: ActiveValue::Set(later),
        }
        .insert(db)
        .await
        .unwrap();

        let token = access_tokens::ActiveModel {
            tenant_id: ActiveValue::Set(Some(tenant_id)),
            role: ActiveValue::Set(TokenRole::Uploader),
            name: ActiveValue::Set("pipeline".to_owned()),
            token_sha256: ActiveValue::Set(vec![3; 32]),
            created_by: ActiveValue::Set("ada".to_owned()),
            expires_at: ActiveValue::Set(later),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        assert_eq!((token.role, token.expires_at, token.revoked_at), (TokenRole::Uploader, later, None));

        tenant_packages::ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            name: ActiveValue::Set("requests".to_owned()),
            version: ActiveValue::Set("2.32.0".to_owned()),
            hashes: ActiveValue::Set(vec![vec![4; 32], vec![5; 32]]),
        }
        .insert(db)
        .await
        .unwrap();
        assert!(tenant_packages::Entity::find_by_id((tenant_id, "requests".to_owned())).one(db).await.unwrap().is_some());

        let runner = runners::ActiveModel { name: ActiveValue::Set("r1".to_owned()), tenant_id: ActiveValue::Set(tenant_id), ..Default::default() }
            .insert(db)
            .await
            .unwrap();
        assert_eq!((runner.location.as_str(), runner.slots, runner.tenant_id), ("default", 1, tenant_id));
        assert!(runner.capabilities.is_empty());

        let key = blobs::ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            sha256: ActiveValue::Set(vec![5; 32]),
            kind: ActiveValue::Set(BlobKind::KeyFrame),
            width: ActiveValue::Set(1280),
            height: ActiveValue::Set(720),
            codec: ActiveValue::Set(BlobCodec::WebpLossless),
            pixels_sha256: ActiveValue::Set(vec![6; 32]),
            data: ActiveValue::Set(vec![0; 64]),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        let delta = blobs::ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            sha256: ActiveValue::Set(vec![7; 32]),
            kind: ActiveValue::Set(BlobKind::DeltaFrame),
            base_blob_id: ActiveValue::Set(Some(key.id)),
            width: ActiveValue::Set(1280),
            height: ActiveValue::Set(720),
            codec: ActiveValue::Set(BlobCodec::WebpLossless),
            pixels_sha256: ActiveValue::Set(vec![8; 32]),
            data: ActiveValue::Set(vec![0; 8]),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        assert_eq!(delta.base_blob_id, Some(key.id));
        // A key frame stays while a delta frame is the difference from it.
        assert!(blobs::Entity::delete_by_id(key.id).exec(db).await.is_err());

        // A package without a hash, or with more than 256, is refused by the table itself.
        for hashes in [Vec::new(), vec![vec![4; 32]; 257]] {
            let wrong = tenant_packages::ActiveModel {
                tenant_id: ActiveValue::Set(tenant_id),
                name: ActiveValue::Set("wrong".to_owned()),
                version: ActiveValue::Set("1".to_owned()),
                hashes: ActiveValue::Set(hashes),
            };
            assert!(wrong.insert(db).await.is_err());
        }
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn the_hash_of_a_package_of_before_is_carried_over_to_its_list_of_hashes() {
        let database = TestDatabase::create().await;
        let db = &database.db;
        db.execute_unprepared(&format!("CREATE SCHEMA {SCHEMA}")).await.unwrap();
        let transaction = in_schema(db).await.unwrap();
        Migrator::up(&transaction, Some(4)).await.unwrap();
        transaction.commit().await.unwrap();
        let tenant_id = tenant(db, "ours").await;
        let before = "INSERT INTO alpha.tenant_packages (tenant_id, name, version, sha256) VALUES ($1, 'requests', '2.32.0', $2)";
        db.execute_raw(statement(before, [tenant_id.into(), vec![4_u8; 32].into()])).await.unwrap();

        migrate(db).await.unwrap();
        let row = tenant_packages::Entity::find_by_id((tenant_id, "requests".to_owned())).one(db).await.unwrap().unwrap();
        assert_eq!(row.hashes, [vec![4; 32]]);
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_name_is_unique_among_the_living_test_cases_of_a_tenant() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (acme, other) = (tenant(db, "acme").await, tenant(db, "other").await);
        let (first, _) = testcase(db, acme, "login").await;
        testcase(db, other, "login").await;
        let same_name = testcases::ActiveModel {
            id: ActiveValue::Set(Uuid::new_v4()),
            tenant_id: ActiveValue::Set(acme),
            name: ActiveValue::Set("login".to_owned()),
            ..Default::default()
        };
        assert!(same_name.clone().insert(db).await.is_err());

        // A tenant with test cases is not deleted under them.
        assert!(tenants::Entity::delete_by_id(acme).exec(db).await.is_err());

        // After the soft delete the name is free; the deleted test case keeps its revisions.
        let mut deleted: testcases::ActiveModel = testcases::Entity::find_by_id(first).one(db).await.unwrap().unwrap().into();
        deleted.deleted_at = ActiveValue::Set(Some(Utc::now()));
        deleted.update(db).await.unwrap();
        same_name.insert(db).await.unwrap();
        let revisions = "SELECT count(*) FROM alpha.testcase_revisions WHERE testcase_id = $1";
        assert_eq!(count(db, revisions, vec![first.into()]).await, 1);

        // A real delete takes the revisions with it.
        testcases::Entity::delete_by_id(first).exec(db).await.unwrap();
        assert_eq!(count(db, revisions, vec![first.into()]).await, 0);
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_tenant_with_rows_in_the_schema_is_kept() {
        let database = TestDatabase::create().await;
        let db = &database.db;
        let acme = tenant(db, "acme").await;
        // Without the schema nothing keeps a tenant.
        assert!(!keeps_tenant(db, acme).await.unwrap());
        migrate(db).await.unwrap();
        let (other, free) = (tenant(db, "other").await, tenant(db, "free").await);
        assert!(!keeps_tenant(db, acme).await.unwrap());

        // A test case and a runner keep their tenant.
        testcase(db, acme, "login").await;
        runners::ActiveModel { name: ActiveValue::Set("r1".to_owned()), tenant_id: ActiveValue::Set(other), ..Default::default() }.insert(db).await.unwrap();
        assert!(keeps_tenant(db, acme).await.unwrap() && keeps_tenant(db, other).await.unwrap());
        assert!(!keeps_tenant(db, free).await.unwrap());
        assert!(tenants::Entity::delete_by_id(free).exec(db).await.is_ok());
        database.drop().await;
    }

    /// One run with a row in each of the other six tables, written as the ingest will write them.
    pub(crate) async fn run(db: &DatabaseConnection, tenant_id: i32, testcase: (Uuid, Uuid), started_at: chrono::DateTime<Utc>) -> Uuid {
        let (id, artifact) = (Uuid::new_v4(), Uuid::new_v4());
        let blob = blobs::ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            sha256: ActiveValue::Set(id.as_bytes().repeat(2)),
            kind: ActiveValue::Set(BlobKind::KeyFrame),
            width: ActiveValue::Set(1280),
            height: ActiveValue::Set(720),
            codec: ActiveValue::Set(BlobCodec::Png),
            pixels_sha256: ActiveValue::Set(vec![9; 32]),
            data: ActiveValue::Set(vec![0; 16]),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        let statements: [(&str, Vec<Value>); 7] = [
            (
                "INSERT INTO alpha.runs (id, tenant_id, testcase_id, revision_id, trigger, server_id, hostname, \
                 started_at, duration_us, exit, state, platform, browser, viewport_width, viewport_height, scale_factor) \
                 VALUES ($1, $2, $3, $4, $5::alpha.run_trigger, 'server-1', 'host-1', $6, 1500000, $7::alpha.run_exit, 2, \
                 $8::alpha.platform, $9::alpha.browser_engine, 1280, 720, 1)",
                vec![
                    id.into(),
                    tenant_id.into(),
                    testcase.0.into(),
                    testcase.1.into(),
                    RunTrigger::Schedule.to_value().into(),
                    started_at.into(),
                    RunExit::Critical.to_value().into(),
                    Platform::Linux.to_value().into(),
                    BrowserEngine::Chromium.to_value().into(),
                ],
            ),
            (
                "INSERT INTO alpha.run_spans (run_id, span_id, kind, graph_ref, item_ref, name, iteration, start_offset_us, \
                 wall_us, duration_us, timing_source, status, critical_ms, attributes, started_at) \
                 VALUES ($1, 1, $2::alpha.span_kind, 'main', 'main/node/n1', 'Open the portal', $3, 0, 1500000, 1400000, \
                 $4::alpha.timing_source, $5::alpha.span_status, 1000, $6, $7)",
                vec![
                    id.into(),
                    SpanKind::Node.to_value().into(),
                    vec!["2".to_owned(), "eu".to_owned()].into(),
                    TimingSource::Browser.to_value().into(),
                    SpanStatus::Critical.to_value().into(),
                    json!({"url": "https://example.com"}).into(),
                    started_at.into(),
                ],
            ),
            (
                "INSERT INTO alpha.run_span_metrics (run_id, span_id, name, value, started_at) \
                 VALUES ($1, 1, 'transfer_bytes.script', 20480, $2)",
                vec![id.into(), started_at.into()],
            ),
            (
                "INSERT INTO alpha.run_values (run_id, seq, span_id, kind, name, data_type, value, offset_us, started_at) \
                 VALUES ($1, 1, 1, $2::alpha.value_kind, 'title', 'string', $3, 1200, $4)",
                vec![id.into(), ValueKind::Text.to_value().into(), json!("Portal").into(), started_at.into()],
            ),
            (
                "INSERT INTO alpha.run_span_screenshots (run_id, span_id, role, blob_id, control_rect, started_at) \
                 VALUES ($1, 1, $2::alpha.screenshot_role, $3, ARRAY[10, 20, 300, 40], $4)",
                vec![id.into(), ScreenshotRole::Failure.to_value().into(), blob.id.into(), started_at.into()],
            ),
            (
                "INSERT INTO alpha.run_artifacts (id, run_id, kind, content_type, size_bytes, sha256, started_at) \
                 VALUES ($1, $2, $3::alpha.artifact_kind, 'video/webm', 3, $4, $5)",
                vec![artifact.into(), id.into(), ArtifactKind::Video.to_value().into(), vec![1_u8; 32].into(), started_at.into()],
            ),
            (
                "INSERT INTO alpha.run_artifact_chunks (artifact_id, seq, data, started_at) VALUES ($1, 0, $2, $3)",
                vec![artifact.into(), vec![1_u8, 2, 3].into(), started_at.into()],
            ),
        ];
        for (sql, values) in statements {
            db.execute_raw(statement(sql, values)).await.unwrap();
        }
        id
    }

    /// How many rows the seven tables hold, in the order of their list.
    pub(crate) async fn rows(db: &DatabaseConnection) -> [i64; 7] {
        let mut found = [0; 7];
        let tables =
            ["runs", "run_spans", "run_span_metrics", "run_values", "run_span_screenshots", "run_artifacts", "run_artifact_chunks"];
        for (index, table) in tables.iter().enumerate() {
            found[index] = count(db, &format!("SELECT count(*) FROM alpha.{table}"), vec![]).await;
        }
        found
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_run_lives_in_the_partitions_of_its_month_and_leaves_with_them() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let tenant_id = tenant(db, "acme").await;
        let login = testcase(db, tenant_id, "login").await;
        // The last second of November and the first of December, in UTC.
        let november = Utc.with_ymd_and_hms(2026, 11, 30, 23, 59, 59).unwrap();
        let december = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();

        // No partition, no place for the run.
        let nowhere = "INSERT INTO alpha.runs (id, tenant_id, testcase_id, revision_id, trigger, server_id, hostname, \
                       started_at, duration_us, exit, state) VALUES ($1, $2, $3, $4, 'manual', 's', 'h', $5, 0, 'ok', 0)";
        let values = vec![Uuid::new_v4().into(), tenant_id.into(), login.0.into(), login.1.into(), november.into()];
        assert!(db.execute_raw(statement(nowhere, values)).await.is_err());

        for month in [november, december] {
            let month = Month::of(month).unwrap();
            partitions::ensure_month(db, month).await.unwrap();
            // Asking again is not an error.
            partitions::ensure_month(db, month).await.unwrap();
        }
        let old = run(db, tenant_id, login, november).await;
        let new = run(db, tenant_id, login, december).await;
        let second = run(db, tenant_id, login, december).await;
        assert_eq!(rows(db).await, [3; 7]);
        let place = "SELECT count(*) FROM alpha.run_spans_y2026m11 WHERE run_id = $1";
        assert_eq!(count(db, place, vec![old.into()]).await, 1);
        assert_eq!(count(db, place, vec![new.into()]).await, 0);

        // A test case with runs is not deleted under them: it is deleted softly.
        assert!(testcases::Entity::delete_by_id(login.0).exec(db).await.is_err());

        // Deleting one run takes its rows in the other six tables, and only them.
        db.execute_raw(statement("DELETE FROM alpha.runs WHERE id = $1", [second.into()])).await.unwrap();
        assert_eq!(rows(db).await, [2; 7]);

        // A month goes away as a whole; the other month is not touched.
        partitions::drop_month(db, Month::of(november).unwrap()).await.unwrap();
        assert_eq!(rows(db).await, [1; 7]);
        assert_eq!(count(db, "SELECT count(*) FROM alpha.runs WHERE id = $1", vec![new.into()]).await, 1);
        // The pictures stay: another job deletes the ones that no run shows any more.
        assert_eq!(count(db, "SELECT count(*) FROM alpha.blobs", vec![]).await, 3);
        // Dropping a month that is not there changes nothing.
        assert!(partitions::drop_month(db, Month::of(november).unwrap()).await.is_err());
        assert_eq!(rows(db).await, [1; 7]);
        database.drop().await;
    }
}
