// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The pass of the cleaner that keeps every tenant within its storage quota
//! (`repositories::storage`). It counts again what each tenant stores; a tenant above
//! [`ROOM_PERCENT`] of its quota loses its oldest runs, of the new test cases and of Alyvix 4,
//! until it is back there; then the pictures that no run shows any more are swept and the tenants
//! are counted again. The archives of the revisions and the files of a tenant are never removed.

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

use chrono::{DateTime, Duration, Utc};
use sea_orm::{DatabaseConnection, DbErr, EntityTrait, QuerySelect};

use crate::alpha::retention;
use crate::db::performances;
use crate::entities::tenants::{self, Column};
use crate::repositories::storage::{self, Full, MIB, Usage, effective_quota_mb};

/// A tenant above this part of its quota, in percent, loses its oldest runs until it is at it.
const ROOM_PERCENT: i64 = 90;
/// The most times a pass trims and counts again; the next pass goes on.
const ROUNDS: usize = 3;

/// The tenants whose measures lost their pictures since the last pass: each one is logged once a
/// pass.
static PICTURES_DROPPED: Mutex<BTreeSet<i32>> = Mutex::new(BTreeSet::new());

/// Logs that the measures of the agents of a tenant are stored without their pictures, once until
/// the next pass.
pub fn pictures_dropped(tenant_id: i32, full: Full) {
    if PICTURES_DROPPED.lock().unwrap_or_else(PoisonError::into_inner).insert(tenant_id) {
        tracing::warn!(
            "Tenant {tenant_id} has no room left on the server ({}): the measures of its agents are stored without their screenshots until the cleaner makes room or an administrator raises its storage quota",
            full.numbers()
        );
    }
}

/// Counts what every tenant stores and trims the tenants above [`ROOM_PERCENT`] of their quota.
/// `alpha`: the schema of the new test cases exists. It logs its own failure.
pub async fn pass(db: &DatabaseConnection, alpha: bool, default_mb: u32, now: DateTime<Utc>) {
    PICTURES_DROPPED.lock().unwrap_or_else(PoisonError::into_inner).clear();
    if let Err(error) = make_room(db, alpha, default_mb, now).await {
        tracing::error!("The storage of the tenants could not be counted or trimmed: {error}");
    }
}

async fn make_room(db: &DatabaseConnection, alpha: bool, default_mb: u32, now: DateTime<Utc>) -> Result<(), DbErr> {
    let mut usage = storage::count(db, alpha).await?;
    let tenants: Vec<(i32, String, Option<i32>)> = tenants::Entity::find().select_only().columns([Column::Id, Column::Name, Column::StorageQuotaMb]).into_tuple().all(db).await?;
    for round in 0..ROUNDS {
        let mut trimmed = false;
        for (tenant_id, name, own) in &tenants {
            let quota_mb = effective_quota_mb(*own, default_mb);
            let used = usage.get(tenant_id).copied().unwrap_or_default();
            let target = quota_mb.saturating_mul(MIB) / 100 * ROOM_PERCENT;
            if quota_mb == 0 || used.total() <= target {
                continue;
            }
            if used.kept >= target {
                if round == 0 {
                    tracing::warn!(
                        "Tenant {tenant_id} ({name}) uses {} of its {quota_mb} MiB with its test cases and files alone, which are never removed: no run was removed. Raise its storage quota.",
                        used.kept / MIB
                    );
                }
                continue;
            }
            let Some(oldest) = oldest_run(db, alpha, *tenant_id).await? else {
                continue;
            };
            let before = cutoff(now, oldest, target, used);
            let runs = if alpha { retention::delete_runs_before(db, *tenant_id, before).await? } else { 0 };
            let mut measures = 0;
            for table in performances::tables(db).await? {
                measures += performances::delete_runs_before(db, &table, *tenant_id, before.timestamp_nanos_opt().unwrap_or(i64::MIN)).await?;
            }
            if runs + measures > 0 {
                trimmed = true;
                tracing::info!(
                    "Tenant {tenant_id} ({name}) used {} of its {quota_mb} MiB: {runs} runs and {measures} measures of Alyvix 4 that started before {before} were removed to bring it to {ROOM_PERCENT} %",
                    used.total() / MIB
                );
            }
        }
        if !trimmed {
            break;
        }
        if alpha {
            retention::sweep_blobs(db, now).await?;
        }
        usage = storage::count(db, alpha).await?;
    }
    Ok(())
}

/// When the oldest run of the tenant started, of the new test cases or of Alyvix 4.
async fn oldest_run(db: &DatabaseConnection, alpha: bool, tenant_id: i32) -> Result<Option<DateTime<Utc>>, DbErr> {
    let mut oldest: Option<DateTime<Utc>> = None;
    if alpha {
        oldest = retention::oldest_run(db, tenant_id).await?;
    }
    for table in performances::tables(db).await? {
        let taken = performances::oldest_of_tenant(db, &table, tenant_id).await?.map(DateTime::from_timestamp_nanos);
        oldest = oldest.into_iter().chain(taken).min();
    }
    Ok(oldest)
}

/// The start before which the runs of a tenant are removed: the newest part of the time since
/// `oldest` stays, in proportion to the room that its runs may take under `target`. It counts the
/// bytes of the runs as spread evenly over the time; the next round, or the next pass, goes on
/// when they are not.
fn cutoff(now: DateTime<Utc>, oldest: DateTime<Utc>, target: i64, used: Usage) -> DateTime<Utc> {
    let window = i128::from((now - oldest).num_milliseconds().max(0));
    let room = i128::from((target - used.kept).max(0));
    let kept = window * room / i128::from(used.runs.max(1));
    now - Duration::milliseconds(i64::try_from(kept).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use alyvix_format::Limits;
    use chrono::TimeZone;
    use sea_orm::{ActiveModelTrait, ActiveValue, ConnectionTrait, Value};
    use serde_json::{Map, json};
    use uuid::Uuid;

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::alpha::db::tests::{run, tenant, testcase};
    use crate::alpha::entities::enums::RunTrigger;
    use crate::alpha::entities::testcases;
    use crate::alpha::ingest::report::read;
    use crate::alpha::ingest::store::{Origin, store};
    use crate::alpha::repositories::files::{self, NewFile};
    use crate::alpha::repositories::partitions::{Month, ensure_month};
    use crate::alpha::repositories::testcases::{self as editor, NewRevision};
    use crate::db::statement;
    use crate::repositories::storage::{count, room, set_quota};
    use crate::services::measures;

    /// The now of the tests, in December 2026, after the start of the report of the fixtures.
    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap()
    }

    async fn used(db: &DatabaseConnection, tenant_id: i32) -> i64 {
        tenants::Entity::find_by_id(tenant_id).one(db).await.unwrap().unwrap().storage_used_bytes
    }

    async fn execute(db: &DatabaseConnection, sql: &str, values: Vec<Value>) {
        db.execute_raw(statement(sql, values)).await.unwrap();
    }

    async fn texts(db: &DatabaseConnection, sql: &str, values: Vec<Value>) -> Vec<String> {
        db.query_all_raw(statement(sql, values)).await.unwrap().iter().map(|row| row.try_get_by(0_usize).unwrap()).collect()
    }

    /// A run of Alyvix 4 of the tenant in the measures of the test case 7, `hours` before now: two
    /// measures, each with a picture of 100 characters.
    async fn measures_of(db: &DatabaseConnection, tenant_id: i32, hours: i64) {
        let taken = (now() - Duration::hours(hours)).timestamp_nanos_opt().unwrap();
        let measure = |offset: i64| {
            let columns = [("timestamp_epoch", json!(taken + offset)), ("test_case_execution_code", json!(format!("{tenant_id}-{hours}"))), ("transaction_screenshot", json!("p".repeat(100))), ("tenant_id", json!(tenant_id))];
            columns.into_iter().map(|(name, value)| (name.to_owned(), value)).collect::<Map<String, serde_json::Value>>()
        };
        assert!(measures::ingest(db, 7, Some(tenant_id), 51_200, &[measure(0), measure(1)]).await.unwrap());
    }

    /// The runs of the tenant, as the hours before now when they started.
    async fn hours_of_runs(db: &DatabaseConnection, tenant_id: i32) -> Vec<String> {
        let sql = "SELECT (extract(epoch FROM $2::timestamptz - started_at) / 3600)::int::text FROM alpha.runs WHERE tenant_id = $1 ORDER BY started_at DESC";
        texts(db, sql, vec![tenant_id.into(), now().into()]).await
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn every_write_adds_what_it_stores_and_the_pass_counts_the_same_from_the_tables() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (ours, others) = (tenant(db, "ours").await, tenant(db, "others").await);

        // A test case, a new revision of it, and its first content again, which adds nothing.
        let revision = |content: u8| NewRevision { logic_sha256: [content; 32], content_sha256: [content; 32], archive: vec![content; 1000], graph: json!({}), required_capabilities: Vec::new(), requirements: None };
        let login = Uuid::new_v4();
        editor::create(db, ours, login, "login", revision(1)).await.unwrap();
        assert_eq!(used(db, ours).await, 1000);
        editor::save_head(db, ours, login, &[1; 32], revision(2)).await.unwrap();
        editor::save_head(db, ours, login, &[2; 32], revision(1)).await.unwrap();
        assert_eq!(used(db, ours).await, 2000);

        // A file, then a smaller one in its place.
        let file = |size: usize| NewFile { name: "customers".to_owned(), file_name: "customers.csv".to_owned(), sha256: [0; 32], content: vec![1; size] };
        files::put(db, ours, file(500)).await.unwrap();
        files::put(db, ours, file(200)).await.unwrap();
        assert_eq!(used(db, ours).await, 2200);

        // A report, whose test case becomes a revision, with its pictures and its log.
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../alyvix-alpha/alyvix/spec/fixtures/archives/portal_login_timeout.report.alyvix");
        let report = read(&std::fs::read(path).unwrap(), &Limits::default()).unwrap();
        let portal = testcases::ActiveModel { id: ActiveValue::Set(report.manifest.testcase_id), tenant_id: ActiveValue::Set(ours), name: ActiveValue::Set("portal_login".to_owned()), ..Default::default() };
        portal.insert(db).await.unwrap();
        let origin = Origin { tenant_id: ours, trigger: RunTrigger::Upload, schedule_id: None, server_id: "server-1", runner_id: None, location: None };
        store(db, &origin, None, report, now() - Duration::days(30)..=now()).await.unwrap();
        let written = used(db, ours).await;
        assert!(written > 2200 + 1000, "{written}");

        // The pictures of the measures of Alyvix 4, as they were sent.
        measures_of(db, ours, 1).await;
        assert_eq!(used(db, ours).await, written + 200);

        // The pass finds the same bytes in the tables; a picture of the measures as the database
        // keeps it, with the header of one byte of a short text.
        let counted = count(db, true).await.unwrap();
        assert_eq!((used(db, ours).await, counted[&ours].total()), (written + 202, written + 202));
        assert!(!counted.contains_key(&others) && used(db, others).await == 0);
        // A count that went wrong is set right by the next pass.
        execute(db, "UPDATE tenants SET storage_used_bytes = 5", Vec::new()).await;
        pass(db, true, 51_200, now()).await;
        assert_eq!((used(db, ours).await, used(db, others).await), (written + 202, 0));
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_tenant_above_ninety_percent_loses_its_oldest_runs_and_the_others_lose_nothing() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        for month in [now() - Duration::days(1), now()] {
            ensure_month(db, Month::of(month).unwrap()).await.unwrap();
        }
        // `acme` takes the default of the server, 1 MiB; `other` has 100 MiB of its own and
        // `unlimited` no limit.
        let (acme, other, unlimited) = (tenant(db, "acme").await, tenant(db, "other").await, tenant(db, "unlimited").await);
        set_quota(db, other, Some(100)).await.unwrap();
        set_quota(db, unlimited, Some(0)).await.unwrap();
        for tenant_id in [acme, other, unlimited] {
            let login = testcase(db, tenant_id, "login").await;
            for hours in 1..=10 {
                run(db, tenant_id, login, now() - Duration::hours(hours)).await;
            }
            measures_of(db, tenant_id, 9).await;
            measures_of(db, tenant_id, 2).await;
        }
        // Each run has an artifact of 200 000 bytes, and its picture is out of the margin of the
        // sweep: 2 MB of runs for a quota of 1 MiB.
        execute(db, "UPDATE alpha.run_artifacts SET size_bytes = 200000", Vec::new()).await;
        execute(db, "UPDATE alpha.blobs SET created_at = $1", vec![(now() - Duration::days(1)).into()]).await;
        count(db, true).await.unwrap();
        assert_eq!(room(db, acme, 1).await.unwrap(), Err(Full { used_bytes: 2_000_000 + 10 * 16 + 4 * 101 + 7, quota_mb: 1 }));
        assert_eq!(room(db, unlimited, 1).await.unwrap(), Ok(()));

        pass(db, true, 1, now()).await;
        // The newest runs of `acme` stay, and its measures of two hours ago; its pictures of the
        // runs that went are swept in the same pass.
        assert_eq!(hours_of_runs(db, acme).await, ["1", "2", "3", "4"]);
        let codes = "SELECT DISTINCT test_case_execution_code FROM performances_7 WHERE tenant_id = $1 ORDER BY 1";
        assert_eq!(texts(db, codes, vec![acme.into()]).await, [format!("{acme}-2")]);
        let pictures = texts(db, "SELECT count(*)::text FROM alpha.blobs WHERE tenant_id = $1", vec![acme.into()]).await;
        assert_eq!(pictures, ["4"]);
        let left = used(db, acme).await;
        assert!(left <= MIB / 100 * ROOM_PERCENT && left == 4 * 200_016 + 2 * 101 + 7, "{left}");
        assert_eq!(room(db, acme, 1).await.unwrap(), Ok(()));
        // The other tenants keep everything.
        let all: Vec<String> = (1..=10).map(|hours: i32| hours.to_string()).collect();
        for tenant_id in [other, unlimited] {
            assert_eq!(hours_of_runs(db, tenant_id).await, all);
            assert_eq!(texts(db, codes, vec![tenant_id.into()]).await.len(), 2);
        }
        // A second pass finds nothing more to remove.
        pass(db, true, 1, now()).await;
        assert_eq!((hours_of_runs(db, acme).await.len(), used(db, acme).await), (4, left));
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_tenant_whose_test_cases_alone_fill_its_quota_loses_no_run() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        ensure_month(db, Month::of(now()).unwrap()).await.unwrap();
        let acme = tenant(db, "acme").await;
        let login = testcase(db, acme, "login").await;
        for hours in 1..=3 {
            run(db, acme, login, now() - Duration::hours(hours)).await;
        }
        // The revisions take more than the quota of 1 MiB.
        execute(db, "UPDATE alpha.testcase_revisions SET size_bytes = 1100000", Vec::new()).await;
        set_quota(db, acme, Some(1)).await.unwrap();

        pass(db, true, 51_200, now()).await;
        assert_eq!(hours_of_runs(db, acme).await, ["1", "2", "3"]);
        let used_bytes = 1_100_000 + 3 * (16 + 3);
        assert_eq!(room(db, acme, 51_200).await.unwrap(), Err(Full { used_bytes, quota_mb: 1 }));
        // Its measures of Alyvix 4 are kept, without their pictures, which alone would count.
        measures_of(db, acme, 1).await;
        let bare = "SELECT count(*)::text FROM performances_7 WHERE tenant_id = $1 AND transaction_screenshot IS NULL";
        assert_eq!((texts(db, bare, vec![acme.into()]).await, used(db, acme).await), (vec!["2".to_owned()], used_bytes));
        // Without the schema of the new test cases only the measures count.
        pass(db, false, 51_200, now()).await;
        assert_eq!(used(db, acme).await, 0);
        database.drop().await;
    }

    #[test]
    fn the_newest_part_of_the_runs_stays_in_proportion_to_their_room() {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();
        let oldest = now - Duration::days(10);
        // The runs take 100 bytes and may take 60: the newest six days stay.
        assert_eq!(cutoff(now, oldest, 80, Usage { kept: 20, runs: 100 }), now - Duration::days(6));
        // No room for the runs: every run goes.
        assert_eq!(cutoff(now, oldest, 80, Usage { kept: 80, runs: 100 }), now);
        // A run that started after now, as a clock of a runner can say, is not a window.
        assert_eq!(cutoff(now, now + Duration::hours(1), 80, Usage { kept: 20, runs: 100 }), now);
    }
}
