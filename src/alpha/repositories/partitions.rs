// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The month partitions of the seven tables of the runs.
//!
//! Every row of those tables holds `started_at` of its run, so the rows of a run are in the
//! partitions of one month, and a month is dropped as seven tables. The migrations make no
//! partition: the code that stores a run asks for the month of the run first.

use chrono::{DateTime, Datelike, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, TransactionTrait};

use crate::db::statement;

/// The partitioned tables; a table comes after the ones it points to, which is also the order in
/// which a run is written.
const TABLES: [&str; 7] = [
    "runs",
    "run_spans",
    "run_span_metrics",
    "run_values",
    "run_span_screenshots",
    "run_artifacts",
    "run_artifact_chunks",
];

/// How long dropping a month waits for the locks of the seven tables before it gives up.
const DROP_LOCK_TIMEOUT: &str = "5s";

/// A month of the calendar, in UTC. The older month is the smaller one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Month {
    year: i32,
    month: u32,
}

impl Month {
    /// The month of `instant`; `None` for a year that no run can have.
    pub fn of(instant: DateTime<Utc>) -> Option<Self> {
        // The names of the partitions hold the year in four digits.
        (2000..=9999).contains(&instant.year()).then(|| Self { year: instant.year(), month: instant.month() })
    }

    /// The month of a partition of `alpha.runs`, from its name; `None` for another name.
    fn of_partition(name: &str) -> Option<Self> {
        let (year, month) = name.strip_prefix("runs_y")?.split_once('m')?;
        let (year, month) = (year.parse().ok()?, month.parse().ok()?);
        ((2000..=9999).contains(&year) && (1..=12).contains(&month)).then_some(Self { year, month })
    }

    fn next(self) -> Self {
        if self.month == 12 { Self { year: self.year + 1, month: 1 } } else { Self { month: self.month + 1, ..self } }
    }

    /// The first instant of the month, as PostgreSQL reads it whatever the time zone of the session.
    fn start(self) -> String {
        format!("{:04}-{:02}-01 00:00:00+00", self.year, self.month)
    }

    fn partition(self, table: &str) -> String {
        format!("alpha.{table}_y{:04}m{:02}", self.year, self.month)
    }
}

/// Makes the partitions of `month` that are missing, in the seven tables.
pub async fn ensure_month(db: &impl ConnectionTrait, month: Month) -> Result<(), DbErr> {
    for table in TABLES {
        // A statement that makes a table takes no parameter: the names and the bounds are built
        // from the two numbers of the month, which `Month::of` checked.
        db.execute_unprepared(&format!(
            "CREATE TABLE IF NOT EXISTS {} PARTITION OF alpha.{table} FOR VALUES FROM ('{}') TO ('{}')",
            month.partition(table),
            month.start(),
            month.next().start(),
        ))
        .await?;
    }
    Ok(())
}

/// The months that have a partition of the runs, the oldest first.
pub async fn months(db: &impl ConnectionTrait) -> Result<Vec<Month>, DbErr> {
    let sql = "SELECT c.relname::text FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid WHERE i.inhparent = 'alpha.runs'::regclass";
    let mut months = Vec::new();
    for row in db.query_all_raw(statement(sql, [])).await? {
        months.extend(Month::of_partition(&row.try_get_by::<String, _>(0_usize)?));
    }
    months.sort_unstable();
    Ok(months)
}

/// Drops the partitions of `month`, with every row in them, or nothing when one is missing.
///
/// A partition that rows of another table may point to cannot be dropped while it is a partition,
/// so each one is detached first, the tables that point to others before the ones they point to.
/// A detach locks the whole table it is detached from. So the seven tables are locked first, in
/// the order in which a run is written, and a run that is being stored waits instead of meeting
/// the drop in a deadlock; and the drop gives up after [`DROP_LOCK_TIMEOUT`] instead of making
/// every reader wait behind it.
pub async fn drop_month(db: &DatabaseConnection, month: Month) -> Result<(), DbErr> {
    let transaction = db.begin().await?;
    transaction.execute_unprepared(&format!("SET LOCAL lock_timeout = '{DROP_LOCK_TIMEOUT}'")).await?;
    let tables = TABLES.map(|table| format!("alpha.{table}")).join(", ");
    transaction.execute_unprepared(&format!("LOCK TABLE {tables} IN ACCESS EXCLUSIVE MODE")).await?;
    for table in TABLES.iter().rev() {
        let partition = month.partition(table);
        transaction.execute_unprepared(&format!("ALTER TABLE alpha.{table} DETACH PARTITION {partition}")).await?;
        transaction.execute_unprepared(&format!("DROP TABLE {partition}")).await?;
    }
    transaction.commit().await
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn month(year: i32, month: u32) -> Month {
        Month::of(Utc.with_ymd_and_hms(year, month, 15, 12, 0, 0).unwrap()).unwrap()
    }

    #[test]
    fn a_partition_holds_one_month_of_utc() {
        let december = month(2026, 12);
        assert_eq!(december.partition("run_spans"), "alpha.run_spans_y2026m12");
        assert_eq!(december.start(), "2026-12-01 00:00:00+00");
        assert_eq!(december.next().start(), "2027-01-01 00:00:00+00");
        assert_eq!(month(2026, 1).next(), month(2026, 2));
    }

    #[test]
    fn the_month_is_the_one_of_utc_and_of_a_year_with_four_digits() {
        // 23:30 of the last day of November at UTC-1 is already December in UTC.
        let late = chrono::FixedOffset::west_opt(3600).unwrap().with_ymd_and_hms(2026, 11, 30, 23, 30, 0).unwrap();
        assert_eq!(Month::of(late.with_timezone(&Utc)), Some(month(2026, 12)));
        assert_eq!(Month::of(Utc.with_ymd_and_hms(1999, 12, 31, 23, 59, 59).unwrap()), None);
        assert_eq!(Month::of(Utc.with_ymd_and_hms(10000, 1, 1, 0, 0, 0).unwrap()), None);
    }

    #[test]
    fn the_name_of_a_partition_of_the_runs_gives_its_month_and_months_are_in_calendar_order() {
        assert_eq!(Month::of_partition("runs_y2026m12"), Some(month(2026, 12)));
        for other in ["run_spans_y2026m12", "runs_y2026m13", "runs_y1999m12", "runs_y2026", "runs_default"] {
            assert_eq!(Month::of_partition(other), None, "{other}");
        }
        assert!(month(2025, 12) < month(2026, 1) && month(2026, 1) < month(2026, 2));
    }
}
