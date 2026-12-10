// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Application logging.
//!
//! Events of this crate are persisted in the `log` table by a background task, so no request or
//! job ever waits for the INSERT. When the database is not attached yet, unreachable, or the queue
//! is full, the row is appended to `<log_dir>/YYYYMMDD_AlyvixService.log` by a dedicated thread.

use std::fmt::{self, Write as _};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use chrono::{DateTime, FixedOffset, Local};
use sea_orm::{ActiveValue, DatabaseConnection, EntityTrait};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

use crate::config::LogLevel;
use crate::entities::log;

const CRATE_TARGET: &str = env!("CARGO_CRATE_NAME");
/// One line per HTTP request. Kept out of the `log` table; the console shows it only on request.
const ACCESS_TARGET: &str = "alyvix_server::access";
/// Access lines would flood the table; the writer's own failures would loop back into the queue.
const NOT_PERSISTED: [&str; 2] = [ACCESS_TARGET, "alyvix_server::logging"];
const QUEUE_CAPACITY: usize = 10_000;
const BATCH_SIZE: usize = 100;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct LogRow {
    pub log_level: &'static str,
    pub date: DateTime<FixedOffset>,
    pub message: String,
    pub domain: Option<String>,
    pub username: Option<String>,
    pub line_number: Option<i32>,
    pub function_name: Option<String>,
    pub class_name: Option<String>,
    pub exception_type: Option<String>,
    pub filename: Option<String>,
}

impl LogRow {
    fn into_active_model(self) -> log::ActiveModel {
        log::ActiveModel {
            id: ActiveValue::NotSet,
            log_level: ActiveValue::Set(self.log_level.to_owned()),
            date: ActiveValue::Set(self.date),
            message: ActiveValue::Set(self.message),
            domain: ActiveValue::Set(self.domain),
            username: ActiveValue::Set(self.username),
            line_number: ActiveValue::Set(self.line_number),
            line_text: ActiveValue::Set(None),
            function_name: ActiveValue::Set(self.function_name),
            class_name: ActiveValue::Set(self.class_name),
            exception_type: ActiveValue::Set(self.exception_type),
            filename: ActiveValue::Set(self.filename),
        }
    }
}

fn or_none(value: Option<&str>) -> &str {
    value.unwrap_or("None")
}

impl fmt::Display for LogRow {
    /// `key:value` pairs separated by `, `, as in the previous versions.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let line_number = self
            .line_number
            .map_or_else(|| "None".to_owned(), |line| line.to_string());
        write!(
            f,
            "log_level:{}, date:{}, message:{}, domain:{}, username:{}, line_number:{}, \
             line_text:None, function_name:{}, class_name:{}, exception_type:{}, filename:{}",
            self.log_level,
            self.date.format("%Y-%m-%d %H:%M:%S%.6f%:z"),
            self.message,
            or_none(self.domain.as_deref()),
            or_none(self.username.as_deref()),
            line_number,
            or_none(self.function_name.as_deref()),
            or_none(self.class_name.as_deref()),
            or_none(self.exception_type.as_deref()),
            or_none(self.filename.as_deref()),
        )
    }
}

/// Appends rows to the daily fallback file on its own thread.
#[derive(Clone)]
struct FallbackWriter {
    tx: std::sync::mpsc::Sender<LogRow>,
}

impl FallbackWriter {
    fn start(log_dir: PathBuf) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<LogRow>();
        let spawned = std::thread::Builder::new()
            .name("log-fallback".to_owned())
            .spawn(move || {
                for row in rx {
                    if let Err(err) = append_fallback(&log_dir, &row) {
                        eprintln!("{row} (cannot write the log file: {err})");
                    }
                }
            });
        if let Err(err) = spawned {
            eprintln!("cannot start the log fallback thread: {err}");
        }
        Self { tx }
    }

    fn write(&self, row: LogRow) {
        if let Err(err) = self.tx.send(row) {
            eprintln!("{}", err.0);
        }
    }
}

fn append_fallback(log_dir: &std::path::Path, row: &LogRow) -> std::io::Result<()> {
    std::fs::create_dir_all(log_dir)?;
    let path = log_dir.join(format!("{}_AlyvixService.log", Local::now().format("%Y%m%d")));
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let newline = if cfg!(windows) { "\r\n" } else { "\n" };
    write!(file, "{row}{newline}")
}

/// Shared between the tracing layer and the database writer task.
pub struct LogPipeline {
    db_tx: ArcSwapOption<mpsc::Sender<LogRow>>,
    fallback: FallbackWriter,
    writer: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl LogPipeline {
    fn submit(&self, row: LogRow) {
        let guard = self.db_tx.load();
        let Some(tx) = guard.as_ref() else {
            self.fallback.write(row);
            return;
        };
        if let Err(err) = tx.try_send(row) {
            let row = match err {
                mpsc::error::TrySendError::Full(row) | mpsc::error::TrySendError::Closed(row) => {
                    row
                }
            };
            self.fallback.write(row);
        }
    }

    /// Start persisting the rows in the `log` table.
    pub async fn attach_database(self: &Arc<Self>, db: DatabaseConnection) {
        let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
        let fallback = self.fallback.clone();
        let handle = tokio::spawn(write_batches(rx, db, fallback));
        self.db_tx.store(Some(Arc::new(tx)));
        *self.writer.lock().await = Some(handle);
    }

    /// Stop the database writer after it has written the queued rows.
    pub async fn detach_database(&self) {
        self.db_tx.store(None);
        let Some(handle) = self.writer.lock().await.take() else {
            return;
        };
        if tokio::time::timeout(DRAIN_TIMEOUT, handle).await.is_err() {
            eprintln!("the log writer did not stop in time");
        }
    }
}

async fn write_batches(
    mut rx: mpsc::Receiver<LogRow>,
    db: DatabaseConnection,
    fallback: FallbackWriter,
) {
    let mut batch = Vec::with_capacity(BATCH_SIZE);
    while rx.recv_many(&mut batch, BATCH_SIZE).await > 0 {
        let rows: Vec<log::ActiveModel> = batch
            .iter()
            .cloned()
            .map(LogRow::into_active_model)
            .collect();
        if log::Entity::insert_many(rows)
            .exec_without_returning(&db)
            .await
            .is_err()
        {
            for row in batch.drain(..) {
                fallback.write(row);
            }
        }
        batch.clear();
    }
}

#[derive(Default)]
struct RowVisitor {
    message: String,
    error: Option<String>,
    domain: Option<String>,
    username: Option<String>,
    class_name: Option<String>,
    exception_type: Option<String>,
    extra: String,
}

impl RowVisitor {
    fn store(&mut self, field: &Field, value: String) {
        match field.name() {
            "message" => self.message = value,
            "error" => self.error = Some(value),
            "domain" => self.domain = Some(value),
            "username" => self.username = Some(value),
            "class_name" => self.class_name = Some(value),
            "exception_type" => self.exception_type = Some(value),
            name => {
                let _ = write!(self.extra, " {name}={value}");
            }
        }
    }
}

impl Visit for RowVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.store(field, value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.store(field, format!("{value:?}"));
    }
}

/// Persists the events of this crate up to `level`. The level is checked here rather than with a
/// per-layer filter, because per-layer filters can lose the event that follows one rejected by
/// every filter.
struct DatabaseLayer {
    pipeline: Arc<LogPipeline>,
    level: LevelFilter,
}

impl<S: Subscriber> Layer<S> for DatabaseLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        let target = metadata.target();
        if self.level < *metadata.level()
            || !target.starts_with(CRATE_TARGET)
            || NOT_PERSISTED.iter().any(|excluded| target.starts_with(excluded))
        {
            return;
        }
        let mut visitor = RowVisitor::default();
        event.record(&mut visitor);
        let mut message = visitor.message;
        message.push_str(&visitor.extra);
        if let Some(error) = visitor.error {
            message = if message.is_empty() {
                error
            } else {
                format!("{message}: {error}")
            };
        }
        let log_level = if *metadata.level() <= Level::WARN {
            "ERROR"
        } else {
            "DEBUG"
        };
        self.pipeline.submit(LogRow {
            log_level,
            date: Local::now().fixed_offset(),
            message,
            domain: visitor.domain,
            username: visitor.username,
            line_number: metadata.line().and_then(|line| i32::try_from(line).ok()),
            function_name: metadata.module_path().map(str::to_owned),
            class_name: visitor.class_name,
            exception_type: visitor.exception_type,
            filename: metadata.file().map(str::to_owned),
        });
    }
}

fn level_filter(level: LogLevel) -> LevelFilter {
    match level {
        LogLevel::Off => LevelFilter::OFF,
        LogLevel::Error => LevelFilter::ERROR,
        LogLevel::Debug => LevelFilter::DEBUG,
    }
}

/// Console-only subscriber for the debugging commands: this crate at DEBUG, the dependencies at
/// WARN.
pub fn init_console() {
    let filter = Targets::new()
        .with_target(CRATE_TARGET, LevelFilter::DEBUG)
        .with_default(LevelFilter::WARN);
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .try_init();
}

/// Install the global subscriber: console output plus the `log` table pipeline.
///
/// The console shows the same events of this crate as the `log` table (`log_level`); the
/// dependencies follow the same level, but never below WARN. `access_log` adds the HTTP lines
/// (`alyvix_server::access`) whatever the level; `log_level` `debug` shows them too.
pub fn init(level: LogLevel, access_log: bool, log_dir: PathBuf) -> Arc<LogPipeline> {
    let pipeline = Arc::new(LogPipeline {
        db_tx: ArcSwapOption::empty(),
        fallback: FallbackWriter::start(log_dir),
        writer: tokio::sync::Mutex::new(None),
    });
    let level = level_filter(level);
    // The access target is more specific, so it can be enabled on its own.
    let mut console = Targets::new()
        .with_target(CRATE_TARGET, level)
        .with_default(level.min(LevelFilter::WARN));
    if access_log {
        console = console.with_target(ACCESS_TARGET, LevelFilter::DEBUG);
    }
    let installed = tracing_subscriber::registry()
        .with(console)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(DatabaseLayer {
            pipeline: Arc::clone(&pipeline),
            level,
        })
        .try_init();
    if let Err(err) = installed {
        eprintln!("cannot install the log subscriber: {err}");
    }
    pipeline
}
