// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The retention of the runs of the new test cases, of their pictures and of the editing leases.
//!
//! [`pass`] is a step of the cleaner (`services/cleaner.rs`): it runs when the cleaner runs, on
//! every tenant, with the two retention periods of the settings row. A run is successful when its
//! exit is `ok`, `warning` or `critical`, and failed when its exit is `failed`, as `test_case_exit`
//! of Alyvix 4 is `true` or `false`. A run is expired when it started longer ago than the period of
//! its kind. The rows of a run are written only when it has ended, so no run is in progress here.

use chrono::{DateTime, Duration, Utc};
use futures_util::future::BoxFuture;
use sea_orm::{ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbErr, EntityTrait, QueryFilter, TransactionTrait, Value};

use crate::alpha::entities::edit_leases;
use crate::alpha::ingest::within_retention;
use crate::alpha::repositories::partitions::{self, Month};
use crate::db::statement;
use crate::entities::settings;

/// A month is dropped only when it ended this long before the oldest start that an upload may
/// name: an upload that was let in a moment ago is still being stored into its month.
const DROP_MARGIN: Duration = Duration::hours(1);
/// A picture younger than this is never deleted, whatever refers to it.
const BLOB_MARGIN: Duration = Duration::hours(1);
/// Runs deleted by one statement, with everything of theirs.
const RUNS_PER_BATCH: u32 = 500;
/// Pictures deleted by one statement.
const BLOBS_PER_BATCH: u32 = 1000;
/// Each batch gives up instead of waiting long for a lock or running long; the next pass goes on.
const BATCH_LIMITS: &str = "SET LOCAL lock_timeout = '5s'; SET LOCAL statement_timeout = '2min'";

/// The expired runs that one statement deletes: successful ones that started before `$1`, failed
/// ones that started before `$2`, at most `$3`. The foreign keys take their other rows.
const EXPIRED_RUNS: &str = "DELETE FROM alpha.runs WHERE (id, started_at) IN ( \
     SELECT id, started_at FROM alpha.runs \
     WHERE (exit <> 'failed' AND started_at < $1) OR (exit = 'failed' AND started_at < $2) LIMIT $3)";

/// The runs of the tenant `$1` that started before `$2`, at most `$3`, that one statement deletes
/// to make room under the storage quota of the tenant.
const RUNS_OF_TENANT_BEFORE: &str = "DELETE FROM alpha.runs WHERE (id, started_at) IN ( \
     SELECT id, started_at FROM alpha.runs WHERE tenant_id = $1 AND started_at < $2 LIMIT $3)";

/// The pictures that one statement deletes: older than `$2`, below the id `$1`, the newest first,
/// at most `$3`, that no screenshot of a run shows and that are not the base of another picture.
/// These are the two foreign keys to `alpha.blobs`. A picture that the ingest holds is skipped.
const UNUSED_BLOBS: &str = "DELETE FROM alpha.blobs WHERE id IN ( \
     SELECT b.id FROM alpha.blobs b \
     WHERE b.id < $1 AND b.created_at < $2 \
     AND NOT EXISTS (SELECT 1 FROM alpha.run_span_screenshots s WHERE s.blob_id = b.id) \
     AND NOT EXISTS (SELECT 1 FROM alpha.blobs d WHERE d.base_blob_id = b.id) \
     ORDER BY b.id DESC LIMIT $3 FOR UPDATE OF b SKIP LOCKED) \
     RETURNING id";

/// Deletes what the retention lets go, in four steps that each log their own failure. When the
/// database does not answer, the pass ends; the next pass of the cleaner tries again.
pub async fn pass(db: &DatabaseConnection, now: DateTime<Utc>) {
    let row = match settings::Entity::find_by_id(settings::SETTINGS_ROW_ID).one(db).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            tracing::error!("The retention of the new test cases did not run: the settings row is missing");
            return;
        }
        Err(error) => {
            tracing::error!("The retention of the new test cases did not run: {error}");
            return;
        }
    };
    let longer = row.successful_retention_period.max(row.failed_retention_period);
    let steps: [(&str, BoxFuture<'_, Result<u64, DbErr>>); 4] = [
        ("the months of runs that expired", Box::pin(drop_months(db, now, longer))),
        ("the runs that expired", Box::pin(delete_runs(db, now, &row))),
        ("the pictures that no run shows", Box::pin(sweep_blobs(db, now))),
        ("the editing leases that ended", Box::pin(delete_leases(db, now))),
    ];
    let mut deleted = [0; 4];
    for ((what, step), count) in steps.into_iter().zip(&mut deleted) {
        match step.await {
            Ok(done) => *count = done,
            Err(error) => {
                tracing::error!("The retention of the new test cases could not delete {what}: {error}");
                if db.ping().await.is_err() {
                    return;
                }
            }
        }
    }
    if deleted != [0; 4] {
        let [months, runs, blobs, leases] = deleted;
        tracing::info!("The retention of the new test cases deleted {months} months of runs, {runs} runs, {blobs} pictures and {leases} editing leases");
    }
}

/// The instant before which a run of a retention of `hours` started is expired. A negative
/// retention counts as zero, as for an upload. No run started before 1970, so a longer retention
/// deletes nothing, with an instant that PostgreSQL can read.
fn cutoff(now: DateTime<Utc>, hours: i32) -> DateTime<Utc> {
    (*within_retention(now, hours).start()).max(DateTime::UNIX_EPOCH)
}

/// The oldest month whose partitions stay: the one of [`DROP_MARGIN`] before the oldest start that
/// an upload may name. Each month before it ended before that start, so every run in it is expired
/// and no upload can name it. It is never after the month of now. `None`: no month is that old.
fn first_kept_month(now: DateTime<Utc>, longer_hours: i32) -> Option<Month> {
    Month::of(*within_retention(now, longer_hours).start() - DROP_MARGIN)
}

/// A transaction whose statements are bounded by [`BATCH_LIMITS`].
async fn bounded(db: &DatabaseConnection) -> Result<DatabaseTransaction, DbErr> {
    let transaction = db.begin().await?;
    transaction.execute_unprepared(BATCH_LIMITS).await?;
    Ok(transaction)
}

/// Drops the partitions of the months in which every run is expired; answers how many months.
async fn drop_months(db: &DatabaseConnection, now: DateTime<Utc>, longer_hours: i32) -> Result<u64, DbErr> {
    let Some(first_kept) = first_kept_month(now, longer_hours) else {
        return Ok(0);
    };
    let mut dropped = 0;
    for month in partitions::months(db).await?.into_iter().filter(|month| *month < first_kept) {
        partitions::drop_month(db, month).await?;
        dropped += 1;
    }
    Ok(dropped)
}

/// Deletes the expired runs of the months that stay, a batch at a time, each batch in a
/// transaction of its own; answers how many runs.
async fn delete_runs(db: &DatabaseConnection, now: DateTime<Utc>, row: &settings::Model) -> Result<u64, DbErr> {
    let (successful, failed) = (cutoff(now, row.successful_retention_period), cutoff(now, row.failed_retention_period));
    delete_batches(db, EXPIRED_RUNS, &[successful.into(), failed.into()]).await
}

/// Deletes the runs of the tenant that started before `before`, with everything of theirs but
/// their pictures, which the next sweep takes; answers how many runs. This makes room under the
/// storage quota of the tenant (`services::storage`).
pub(crate) async fn delete_runs_before(db: &DatabaseConnection, tenant_id: i32, before: DateTime<Utc>) -> Result<u64, DbErr> {
    delete_batches(db, RUNS_OF_TENANT_BEFORE, &[tenant_id.into(), before.into()]).await
}

/// When the oldest run of the tenant started.
pub(crate) async fn oldest_run(db: &DatabaseConnection, tenant_id: i32) -> Result<Option<DateTime<Utc>>, DbErr> {
    let row = db.query_one_raw(statement("SELECT min(started_at) FROM alpha.runs WHERE tenant_id = $1", [tenant_id.into()])).await?;
    Ok(row.map(|row| row.try_get_by::<Option<DateTime<Utc>>, _>(0_usize)).transpose()?.flatten())
}

/// Deletes runs with `sql`, whose last parameter is the most runs of a batch after `values`, a
/// batch at a time, each batch in a transaction of its own; answers how many runs.
async fn delete_batches(db: &DatabaseConnection, sql: &str, values: &[Value]) -> Result<u64, DbErr> {
    let mut deleted = 0;
    loop {
        let transaction = bounded(db).await?;
        let bound = values.iter().cloned().chain([i64::from(RUNS_PER_BATCH).into()]);
        let batch = transaction.execute_raw(statement(sql, bound)).await?.rows_affected();
        transaction.commit().await?;
        deleted += batch;
        if batch < u64::from(RUNS_PER_BATCH) {
            return Ok(deleted);
        }
    }
}

/// Deletes the pictures that nothing refers to any more, a batch at a time; answers how many.
///
/// The ingest writes a run with its new pictures and the links to them in one transaction, so a
/// new picture is either not seen here or seen with its links. A picture that the tenant had
/// already is the one case left: the ingest takes a shared lock on it before it links it, and a
/// locked picture is skipped. [`BLOB_MARGIN`] keeps the young pictures anyway, so a writer that
/// stores a picture before its link, in another transaction, has that much time.
pub(crate) async fn sweep_blobs(db: &DatabaseConnection, now: DateTime<Utc>) -> Result<u64, DbErr> {
    let older_than = now - BLOB_MARGIN;
    let mut deleted = 0;
    // A round goes from the newest picture to the oldest. A delta frame is newer than its base, so
    // the base of a frame deleted in a round is mostly found later in the same round; one that is
    // not, because both were in one batch, is found by the next round.
    loop {
        let (mut below, mut round) = (i64::MAX, 0);
        loop {
            let transaction = bounded(db).await?;
            let rows = transaction.query_all_raw(statement(UNUSED_BLOBS, [below.into(), older_than.into(), i64::from(BLOBS_PER_BATCH).into()])).await?;
            transaction.commit().await?;
            let ids = rows.iter().map(|row| row.try_get_by::<i64, _>(0_usize)).collect::<Result<Vec<i64>, DbErr>>()?;
            round += ids.len() as u64;
            match ids.iter().min() {
                Some(lowest) if ids.len() == BLOBS_PER_BATCH as usize => below = *lowest,
                _ => break,
            }
        }
        if round == 0 {
            return Ok(deleted);
        }
        deleted += round;
    }
}

/// Deletes the editing leases that have ended: nothing reads them any more, and a new lease of the
/// same test case takes the place of the row. Answers how many.
async fn delete_leases(db: &DatabaseConnection, now: DateTime<Utc>) -> Result<u64, DbErr> {
    Ok(edit_leases::Entity::delete_many().filter(edit_leases::Column::ExpiresAt.lte(now)).exec(db).await?.rows_affected)
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use sea_orm::{ActiveModelTrait, ActiveValue};
    use uuid::Uuid;

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::alpha::db::tests::{rows, run, tenant, testcase};
    use crate::alpha::entities::blobs;
    use crate::alpha::entities::enums::{BlobCodec, BlobKind};
    use crate::alpha::repositories::partitions::ensure_month;

    /// The now of the tests: the month of now is December 2026.
    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap()
    }

    fn month(year: i32, month: u32) -> Month {
        Month::of(Utc.with_ymd_and_hms(year, month, 15, 12, 0, 0).unwrap()).unwrap()
    }

    #[test]
    fn a_month_is_dropped_only_when_it_ended_before_the_oldest_start_of_an_upload_less_the_margin() {
        // 228 hours before now is 1 December at midnight, the end of November: the margin keeps
        // November one hour more.
        assert_eq!(*within_retention(now(), 228).start(), Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap());
        assert_eq!(first_kept_month(now(), 228), Some(month(2026, 11)));
        assert_eq!(first_kept_month(now(), 227), Some(month(2026, 12)));
        // Whatever the retention, a dropped month ended at least the margin before the oldest
        // start of an upload, and the month of now stays.
        for hours in [-5, 0, 1, 24, 227, 228, 229, 24 * 365] {
            let first_kept = first_kept_month(now(), hours).unwrap();
            let oldest_upload = *within_retention(now(), hours).start();
            assert!(Month::of(oldest_upload - DROP_MARGIN).unwrap() <= first_kept && first_kept <= month(2026, 12), "{hours}");
        }
        // In the first hour of a month the month before stays too.
        assert_eq!(first_kept_month(Utc.with_ymd_and_hms(2026, 12, 1, 0, 30, 0).unwrap(), 0), Some(month(2026, 11)));
        // A retention longer than every possible run drops nothing.
        assert_eq!(first_kept_month(now(), i32::MAX), None);
    }

    #[test]
    fn a_negative_retention_counts_as_zero_and_a_very_long_one_keeps_every_run() {
        assert_eq!(cutoff(now(), 48), now() - Duration::hours(48));
        assert_eq!(cutoff(now(), 0), now());
        assert_eq!(cutoff(now(), -5), now());
        assert_eq!(cutoff(now(), i32::MAX), DateTime::UNIX_EPOCH);
    }

    async fn retention(db: &DatabaseConnection, successful: i32, failed: i32) {
        let sql = "UPDATE settings SET successful_retention_period = $1, failed_retention_period = $2";
        db.execute_raw(statement(sql, [successful.into(), failed.into()])).await.unwrap();
    }

    async fn texts(db: &DatabaseConnection, sql: &str) -> Vec<String> {
        db.query_all_raw(statement(sql, [])).await.unwrap().iter().map(|row| row.try_get_by(0_usize).unwrap()).collect()
    }

    /// Everything that the retention may delete: the rows of the seven tables, the months, the
    /// runs, the pictures and the leases.
    async fn state(db: &DatabaseConnection) -> ([i64; 7], Vec<Month>, Vec<String>, Vec<String>, Vec<String>) {
        (
            rows(db).await,
            partitions::months(db).await.unwrap(),
            texts(db, "SELECT id::text FROM alpha.runs ORDER BY id").await,
            texts(db, "SELECT id::text AS blob FROM alpha.blobs ORDER BY id").await,
            texts(db, "SELECT testcase_id::text FROM alpha.edit_leases ORDER BY testcase_id").await,
        )
    }

    /// A run of the test case that started `hours` before now, with the exit given and a row in
    /// each of the other six tables.
    async fn run_with_exit(db: &DatabaseConnection, tenant_id: i32, testcase: (Uuid, Uuid), hours: i64, exit: &str) -> String {
        let id = run(db, tenant_id, testcase, now() - Duration::hours(hours)).await;
        db.execute_raw(statement("UPDATE alpha.runs SET exit = $1::alpha.run_exit WHERE id = $2", [exit.into(), id.into()])).await.unwrap();
        id.to_string()
    }

    /// Every picture was stored a day before now, out of the margin.
    async fn age_pictures(db: &DatabaseConnection) {
        db.execute_raw(statement("UPDATE alpha.blobs SET created_at = $1", [(now() - Duration::days(1)).into()])).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn only_the_expired_runs_go_with_every_row_of_theirs_in_every_tenant() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (acme, other) = (tenant(db, "acme").await, tenant(db, "other").await);
        let (login, search) = (testcase(db, acme, "login").await, testcase(db, other, "search").await);
        for month in [month(2026, 11), month(2026, 12)] {
            ensure_month(db, month).await.unwrap();
        }
        // Two days for the successful runs, ten for the failed ones: 240 hours before now is
        // 30 November at noon.
        let kept = [
            run_with_exit(db, acme, login, 47, "critical").await,
            run_with_exit(db, acme, login, 239, "failed").await,
            run_with_exit(db, other, search, 100, "failed").await,
        ];
        for (tenant_id, testcase, hours, exit) in [(acme, login, 49, "ok"), (acme, login, 241, "failed"), (other, search, 480, "warning"), (other, search, 241, "failed")] {
            run_with_exit(db, tenant_id, testcase, hours, exit).await;
        }
        age_pictures(db).await;

        // A retention longer than every run changes nothing.
        let before = state(db).await;
        retention(db, 1_000_000, 1_000_000).await;
        pass(db, now()).await;
        assert_eq!(state(db).await, before);

        retention(db, 48, 240).await;
        pass(db, now()).await;
        let after = state(db).await;
        let mut expected = kept.to_vec();
        expected.sort();
        assert_eq!(after.2, expected);
        // Spans, metrics, values, screenshot links, artifacts and their chunks went with them, and
        // so did the pictures that only they showed. November is only partly expired: it stays.
        assert_eq!((after.0, after.1.clone(), after.3.len()), ([3; 7], vec![month(2026, 11), month(2026, 12)], 3));
        // A second pass finds nothing more.
        pass(db, now()).await;
        assert_eq!(state(db).await, after);
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_month_is_dropped_when_every_run_in_it_is_expired_and_the_month_of_now_stays() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let acme = tenant(db, "acme").await;
        let login = testcase(db, acme, "login").await;
        for month in [month(2026, 9), month(2026, 10), month(2026, 11), month(2026, 12)] {
            ensure_month(db, month).await.unwrap();
        }
        // 228 hours: the oldest start of an upload is 1 December at midnight, the end of November.
        retention(db, 228, 228).await;
        run_with_exit(db, acme, login, 24 * 80, "failed").await;
        // The last hour of November.
        run_with_exit(db, acme, login, 229, "ok").await;
        let december = run_with_exit(db, acme, login, 1, "ok").await;
        age_pictures(db).await;

        pass(db, now()).await;
        // September and October are dropped. November ended less than the margin before the
        // oldest start of an upload: it stays, without its expired run.
        let (counts, months, runs, ..) = state(db).await;
        assert_eq!((counts, months, runs), ([1; 7], vec![month(2026, 11), month(2026, 12)], vec![december]));

        // One hour later November is out of the margin.
        pass(db, now() + Duration::hours(1)).await;
        assert_eq!(state(db).await.1, [month(2026, 12)]);

        // A retention of zero deletes every run, and drops every month but the one of now.
        retention(db, 0, -5).await;
        pass(db, now()).await;
        let (counts, months, runs, blobs, _) = state(db).await;
        assert_eq!((counts, months, runs.len(), blobs.len()), ([0; 7], vec![month(2026, 12)], 0, 0));
        database.drop().await;
    }

    /// A picture of the tenant, on top of `base` when it is a delta frame, stored at `created_at`.
    async fn picture(db: &DatabaseConnection, tenant_id: i32, base: Option<i64>, created_at: DateTime<Utc>) -> i64 {
        blobs::ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            sha256: ActiveValue::Set(Uuid::new_v4().as_bytes().repeat(2)),
            kind: ActiveValue::Set(if base.is_some() { BlobKind::DeltaFrame } else { BlobKind::KeyFrame }),
            base_blob_id: ActiveValue::Set(base),
            width: ActiveValue::Set(1280),
            height: ActiveValue::Set(720),
            codec: ActiveValue::Set(BlobCodec::WebpLossless),
            pixels_sha256: ActiveValue::Set(vec![9; 32]),
            data: ActiveValue::Set(vec![0; 16]),
            created_at: ActiveValue::Set(created_at),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
        .id
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_picture_goes_when_nothing_refers_to_it_and_a_young_or_locked_one_stays() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let (acme, other) = (tenant(db, "acme").await, tenant(db, "other").await);
        let login = testcase(db, acme, "login").await;
        ensure_month(db, month(2026, 12)).await.unwrap();
        retention(db, 48, 48).await;
        let shown_run = run_with_exit(db, acme, login, 1, "ok").await;
        age_pictures(db).await;
        let old = now() - Duration::days(1);

        // A delta frame on a delta frame on a key frame, which a screenshot of the run shows.
        let key = picture(db, acme, None, old).await;
        let first = picture(db, acme, Some(key), old).await;
        let shown_delta = picture(db, acme, Some(first), old).await;
        let link = "INSERT INTO alpha.run_span_screenshots (run_id, span_id, role, blob_id, started_at) \
                    SELECT id, 1, 'success', $1, started_at FROM alpha.runs WHERE id = $2::uuid";
        db.execute_raw(statement(link, [shown_delta.into(), shown_run.clone().into()])).await.unwrap();
        // The same chain that nothing shows, the newest frame first in the sweep.
        let unused_key = picture(db, acme, None, old).await;
        let unused_first = picture(db, acme, Some(unused_key), old).await;
        picture(db, acme, Some(unused_first), old).await;
        // A key frame of another tenant that nothing shows, a young one, and one that a run being
        // stored holds.
        picture(db, other, None, old).await;
        let young = picture(db, acme, None, now() - Duration::minutes(30)).await;
        let held = picture(db, acme, None, old).await;

        let ingest = db.begin().await.unwrap();
        ingest.execute_raw(statement("SELECT id FROM alpha.blobs WHERE id = $1 FOR KEY SHARE", [held.into()])).await.unwrap();
        pass(db, now()).await;
        let mut expected: Vec<i64> = vec![key, first, shown_delta, young, held];
        let shown_by_the_run: Vec<i64> = texts(db, "SELECT blob_id::text FROM alpha.run_span_screenshots WHERE role = 'failure'").await.iter().map(|id| id.parse().unwrap()).collect();
        expected.extend(shown_by_the_run);
        expected.sort_unstable();
        let ids = |state: Vec<String>| state.iter().map(|id| id.parse().unwrap()).collect::<Vec<i64>>();
        assert_eq!(ids(state(db).await.3), expected);

        // Once the run is stored, the picture it held is free again, if nothing shows it.
        ingest.commit().await.unwrap();
        pass(db, now()).await;
        expected.retain(|id| *id != held);
        let after = state(db).await;
        assert_eq!(ids(after.3.clone()), expected);
        pass(db, now()).await;
        assert_eq!(state(db).await, after);
        database.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn an_ended_lease_goes_and_a_living_one_stays() {
        let database = TestDatabase::with_alpha().await;
        let db = &database.db;
        let acme = tenant(db, "acme").await;
        let (ended, living) = (testcase(db, acme, "login").await.0, testcase(db, acme, "search").await.0);
        for (testcase_id, expires_at) in [(ended, now() - Duration::seconds(1)), (living, now() + Duration::minutes(5))] {
            let lease = edit_leases::ActiveModel { testcase_id: ActiveValue::Set(testcase_id), holder: ActiveValue::Set("anna".to_owned()), client_id: ActiveValue::Set("studio-1".to_owned()), expires_at: ActiveValue::Set(expires_at) };
            lease.insert(db).await.unwrap();
        }
        pass(db, now()).await;
        assert_eq!(state(db).await.4, [living.to_string()]);
        pass(db, now()).await;
        assert_eq!(state(db).await.4, [living.to_string()]);
        database.drop().await;
    }
}
