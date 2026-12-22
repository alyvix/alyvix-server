// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The role `runner` of this executable: a place outside the server that executes runs and
//! nothing else. It dials the runner endpoint of the orchestrator and never listens.
//!
//! A runner holds the runtime, the certificate of the internal authority of the server, and its
//! own key and client certificate. It holds no database address, no secrets store and no token
//! of the API. For each run it makes a new folder with the test case file and the files of the
//! file parameters, which come with the run and are checked against the limits of a run before
//! they are read, starts the runtime there with a clean
//! environment and copies the bytes of the session both ways; it has its own time limit for the
//! run, kills every process of the run at the end and removes the folder. Before a run whose test
//! case asks for Python packages, it has the runtime install them, checked by their hashes; the
//! lists that the schedules of its tenant need are installed already when it connects. When it
//! starts it checks once whether the browser starts with its sandbox, and asks the runtime which
//! browser engines are installed; `hello` says both.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use alyvix_format::Sha256Digest;
use anyhow::{Context, Result, anyhow, bail};
use figment::Figment;
use figment::providers::{Env, Format, Json};
use futures_util::future::join_all;
use rustls::pki_types::ServerName;
use sea_orm::{ActiveEnum, Iterable};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use serde_json::json;
use tokio::io::{AsyncBufRead, AsyncReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_util::sync::CancellationToken;

use crate::alpha::entities::enums::{BrowserEngine, Platform};
use crate::alpha::repositories::files::{COUNT_MAX, FILE_MAX_BYTES, TOTAL_MAX_BYTES};
use crate::alpha::runs::local::{self, PACKAGES_VARIABLE, Place, SHUTDOWN_GRACE};
use crate::alpha::runs::pool::BROWSER_ENGINE;
use crate::alpha::runs::process::{Limits, Pipes, Process, Spec};
use crate::alpha::runs::run::{RUNNER_ENDED, RunFile};
use crate::alpha::runs::wire::{self, Certificate, Ended, FileHeader, FromOrchestrator, FromRunner, INSTALL_TIME_LIMIT, NotPrepared, Package};
use crate::alpha::schemas::PackageHashes;
use crate::alpha::session::framing;
use crate::integrations::core_version;
use crate::pki;
use crate::platform::files::write_atomic;
use crate::version::SERVER_VERSION;

/// What a runner with the runtime can give to a run: the capabilities of a headless process.
const CAPABILITIES: [&str; 3] = ["browser", "network", "filesystem"];
/// The certificate is renewed when it has less than this left.
const RENEW_BEFORE: Duration = Duration::from_secs(10 * 24 * 3600);
/// How long connecting and each answer of the orchestrator may take.
const ANSWER_WAIT: Duration = Duration::from_secs(20);
/// The longest pause before the runner dials again.
const LONGEST_PAUSE: Duration = Duration::from_secs(30);
/// The system of this runner, as the registry of the orchestrator names it.
const PLATFORM: Platform = if cfg!(windows) {
    Platform::Windows
} else if cfg!(target_os = "macos") {
    Platform::Macos
} else {
    Platform::Linux
};
/// The largest test case file that a runner takes.
const MAX_ARCHIVE_BYTES: u64 = framing::MAX_MESSAGE_BYTES;
/// How long `alyvix browsers check` may take: the start of a browser and its end.
const BROWSER_CHECK_TIME_LIMIT: Duration = Duration::from_secs(120);
/// The kernel setting of Ubuntu 23.10 and later by which AppArmor gives user namespaces, which
/// the sandbox of the browser needs, only to programs that a profile allows. Absent elsewhere.
const USERNS_RESTRICTION: &str = "/proc/sys/kernel/apparmor_restrict_unprivileged_userns";
/// How long `alyvix browsers installed` may take for one engine: the runtime gives the installer
/// of the browsers 60 seconds to list their folders.
const ENGINE_CHECK_TIME_LIMIT: Duration = Duration::from_secs(90);

fn default_processes() -> u32 {
    200
}
fn default_memory_mb() -> u64 {
    2048
}
fn default_report_mb() -> u64 {
    64
}

/// The settings of a runner: the file `runner.json` of the configuration folder, and variables
/// `ALYVIX_RUNNER_<KEY>` over it.
#[derive(Debug, Clone, Deserialize)]
pub struct RunnerSettings {
    /// The runner endpoint of the orchestrator, `host:port`.
    pub orchestrator: String,
    /// The certificate of the internal authority of the server, which the administrator copies
    /// to the runner.
    pub authority_file: PathBuf,
    /// The file with the one-time enrolment token. It is read only while the runner has no
    /// certificate.
    pub token_file: Option<PathBuf>,
    /// Where the runner keeps its key and its certificate, and the Python packages of the test
    /// cases in `packages`. Only its account may read it.
    pub state_dir: PathBuf,
    /// Folder of the Python executable of the runtime.
    pub runtime_home: PathBuf,
    /// Folder of the browsers of the runtime.
    pub browsers: PathBuf,
    /// Where the folder of each run is made. Nothing else is kept there.
    pub work_dir: PathBuf,
    #[serde(default = "default_processes")]
    pub max_processes: u32,
    #[serde(default = "default_memory_mb")]
    pub max_memory_mb: u64,
    #[serde(default = "default_report_mb")]
    pub max_report_mb: u64,
}

impl RunnerSettings {
    pub fn load(file: &Path) -> Result<Self> {
        Figment::new()
            .merge(Json::file(file))
            .merge(Env::prefixed("ALYVIX_RUNNER_"))
            .extract()
            .with_context(|| format!("invalid runner settings ({} and the ALYVIX_RUNNER_ variables)", file.display()))
    }

    fn place(&self) -> Result<Place> {
        // The runtime takes only an absolute folder.
        let packages = std::path::absolute(self.state_dir.join("packages")).context("find the folder of the Python packages")?;
        Ok(Place {
            runtime_home: self.runtime_home.clone(),
            browsers: self.browsers.clone(),
            packages: Some(packages),
            work_root: self.work_dir.clone(),
            limits: Limits { processes: self.max_processes, memory_bytes: self.max_memory_mb.saturating_mul(1024 * 1024) },
            report_max_bytes: self.max_report_mb.saturating_mul(1024 * 1024),
        })
    }
}

/// How the Python packages of a run were made ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Packages {
    Ready,
    /// The installer failed: no package index, a package that the index does not have as a built
    /// package, or an installer that could not start.
    Unavailable,
    /// A file has none of the SHA-256 values of the allow list.
    HashMismatch,
    /// The installation did not end in time.
    TimeLimit,
}

impl Packages {
    /// What the exit code of `alyvix packages install` says.
    fn of_exit(code: Option<u32>) -> Self {
        match code {
            Some(0) => Self::Ready,
            Some(3) => Self::HashMismatch,
            Some(4) => Self::TimeLimit,
            _ => Self::Unavailable,
        }
    }

    /// Why the list was not installed; `None`: it is.
    fn not_prepared(self) -> Option<NotPrepared> {
        match self {
            Self::Ready => None,
            Self::Unavailable => Some(NotPrepared::Unavailable),
            Self::HashMismatch => Some(NotPrepared::HashMismatch),
            Self::TimeLimit => Some(NotPrepared::TimeLimit),
        }
    }

    /// The answer to the orchestrator for a run that cannot start without its packages.
    fn refusal(self) -> Option<FromRunner> {
        let code = self.not_prepared()?;
        let message = match code {
            NotPrepared::Unavailable => "The runner could not install the Python packages of the test case: its package index cannot be reached, or does not have them as built packages.",
            NotPrepared::HashMismatch => "A Python package of the test case was not installed: its file from the package index of the runner has none of the SHA-256 values of the allow list of the tenant.",
            NotPrepared::TimeLimit => "The Python packages of the test case were not installed on the runner within the time of the run.",
        };
        Some(FromRunner::Failed { code: code.code().to_owned(), message: message.to_owned() })
    }
}

/// The installations of package lists in progress, by list, and how each one ended.
type Installing = Arc<Mutex<HashMap<String, watch::Receiver<Option<Packages>>>>>;

/// The key and the certificate of the runner, in one file of its state folder. It has no
/// `Debug`: it holds the private key.
#[derive(Clone, Serialize, Deserialize)]
struct Identity {
    certificate_pem: String,
    key_pem: String,
    /// The end of the life of the certificate, in seconds of Unix time.
    not_after: i64,
}

impl Identity {
    fn with(certificate: Certificate, key_pem: String) -> Self {
        Self { certificate_pem: certificate.certificate_pem, key_pem, not_after: certificate.not_after }
    }

    fn renewal_is_due(&self) -> bool {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        self.not_after.saturating_sub(now) < i64::try_from(RENEW_BEFORE.as_secs()).unwrap_or(i64::MAX)
    }
}

type Reader = BufReader<ReadHalf<TlsStream<TcpStream>>>;
type Writer = WriteHalf<TlsStream<TcpStream>>;

struct Runner {
    settings: RunnerSettings,
    place: Place,
    authority_pem: String,
    runtime_version: Option<String>,
    /// What `alyvix browsers check` said when the runner started.
    browser_sandbox: Option<bool>,
    /// What `hello` states: the capabilities of a headless process and the browser engines that
    /// were installed when the runner started.
    capabilities: Vec<String>,
    identity: Mutex<Identity>,
    /// One connection at a time asks a new certificate.
    renewing: tokio::sync::Mutex<()>,
    /// How many connections the orchestrator wants, as its last `welcome` said.
    slots: watch::Sender<u32>,
    /// Runs with the same packages wait for one installation.
    installing: Installing,
}

/// Runs the role until `shutdown`.
pub async fn run(settings: RunnerSettings, shutdown: CancellationToken) -> Result<()> {
    // A runner without a certificate waits here for its orchestrator.
    let runner = tokio::select! {
        () = shutdown.cancelled() => return Ok(()),
        prepared = Runner::prepare(settings) => Arc::new(prepared?),
    };
    let mut wanted = runner.slots.subscribe();
    let mut connections = JoinSet::new();
    let mut started = 0;
    loop {
        // One connection is always kept: its `welcome` says how many the runner may open.
        while started < (*wanted.borrow_and_update()).max(1) {
            connections.spawn(Arc::clone(&runner).keep_connected(started));
            started += 1;
        }
        tokio::select! {
            () = shutdown.cancelled() => return Ok(()),
            changed = wanted.changed() => changed.context("the runner stopped")?,
            // A connection above the number that is wanted now ended for good.
            Some(_) = connections.join_next() => started -= 1,
        }
    }
}

impl Runner {
    /// Reads what the runner needs, and enrols it when it has no certificate yet.
    async fn prepare(settings: RunnerSettings) -> Result<Self> {
        let authority_pem = tokio::fs::read_to_string(&settings.authority_file)
            .await
            .with_context(|| format!("read the certificate of the server authority, {}", settings.authority_file.display()))?;
        let runtime_version = core_version::installed_version(&settings.runtime_home.to_string_lossy(), core_version::RUNTIME).await;
        if runtime_version.is_none() {
            tracing::error!("The Alyvix runtime is not installed in {}: this runner can execute nothing", settings.runtime_home.display());
        }
        tokio::fs::create_dir_all(&settings.work_dir).await.with_context(|| format!("create {}", settings.work_dir.display()))?;
        remove_leftovers(&settings.work_dir).await;
        let place = settings.place()?;
        let (browser_sandbox, engines) = if runtime_version.is_some() { (check_browser(&place).await, installed_engines(&place, ENGINE_CHECK_TIME_LIMIT).await) } else { (None, Vec::new()) };
        let capabilities = CAPABILITIES.map(str::to_owned).into_iter().chain(engines).collect();

        let identity_file = settings.state_dir.join("identity.json");
        let identity = match tokio::fs::read(&identity_file).await {
            Ok(stored) => serde_json::from_slice(&stored).with_context(|| format!("{} is damaged: remove it and enrol the runner again", identity_file.display()))?,
            Err(_) => {
                let identity = enrol(&settings, &authority_pem).await?;
                store(&identity_file, &identity).await?;
                tracing::info!("The runner is enrolled");
                identity
            }
        };
        Ok(Self {
            place,
            settings,
            authority_pem,
            runtime_version,
            browser_sandbox,
            capabilities,
            identity: Mutex::new(identity),
            renewing: tokio::sync::Mutex::new(()),
            slots: watch::Sender::new(0),
            installing: Installing::default(),
        })
    }

    fn identity(&self) -> Identity {
        self.identity.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Keeps one connection open for ever: after a run or a failure it dials again. It ends when
    /// the orchestrator wants fewer connections than `index` + 1.
    async fn keep_connected(self: Arc<Self>, index: u32) {
        let mut pause = Duration::from_secs(1);
        loop {
            match self.one_connection().await {
                Ok(()) => pause = Duration::from_secs(1),
                Err(error) => {
                    tracing::warn!("A connection to the orchestrator ended: {error:#}");
                    pause = (pause * 2).min(LONGEST_PAUSE);
                }
            }
            if index >= (*self.slots.borrow()).max(1) {
                return;
            }
            tokio::time::sleep(pause).await;
        }
    }

    /// One connection: `hello`, the package lists that the orchestrator sends, the wait for a run,
    /// and the run.
    async fn one_connection(&self) -> Result<()> {
        let identity = self.identity();
        let (mut reader, mut writer) = dial(&self.settings.orchestrator, &self.authority_pem, Some(&identity)).await?;
        let hello = FromRunner::Hello {
            protocol_version: wire::PROTOCOL_VERSION,
            executable_version: SERVER_VERSION.to_owned(),
            runtime_version: self.runtime_version.clone(),
            platform: PLATFORM,
            capabilities: self.capabilities.clone(),
            browser_sandbox: self.browser_sandbox,
        };
        wire::send(&mut writer, &hello).await?;
        let heartbeat = match answer(&mut reader).await? {
            FromOrchestrator::Welcome { name, slots, heartbeat_seconds } => {
                if self.slots.send_replace(slots) != slots {
                    tracing::info!("Connected to the orchestrator as the runner \"{name}\" with {slots} slots");
                }
                Duration::from_secs(u64::from(heartbeat_seconds))
            }
            FromOrchestrator::Refused { code, message } => bail!("the orchestrator refused the runner ({code}): {message}"),
            _ => bail!("the orchestrator did not answer the first message as the protocol says"),
        };
        loop {
            // An orchestrator that asks nothing for three heartbeats is gone.
            let message = tokio::time::timeout(heartbeat * 3 + ANSWER_WAIT, wire::receive::<FromOrchestrator>(&mut reader))
                .await
                .map_err(|_| anyhow!("the orchestrator is silent"))??;
            match message {
                FromOrchestrator::Ping => self.pong(&mut reader, &mut writer).await?,
                FromOrchestrator::Prepare { packages } => self.prepare_packages(&mut writer, packages).await?,
                FromOrchestrator::Start { time_limit_ms, archive_bytes, packages, files } => {
                    return self.one_run(reader, writer, Duration::from_millis(time_limit_ms), archive_bytes, packages, files).await;
                }
                _ => bail!("the orchestrator sent a message that an idle runner does not expect"),
            }
        }
    }

    /// Answers a heartbeat, and asks a new certificate with the answer when the one in use is
    /// near its end.
    async fn pong(&self, reader: &mut Reader, writer: &mut Writer) -> Result<()> {
        let renewing = if self.identity().renewal_is_due() { self.renewing.try_lock().ok() } else { None };
        let Some(_renewing) = renewing else {
            return Ok(wire::send(writer, &FromRunner::Pong { renew: None }).await?);
        };
        let (key_pem, request_pem) = pki::runner_request()?;
        wire::send(writer, &FromRunner::Pong { renew: Some(request_pem) }).await?;
        let FromOrchestrator::Renewed(certificate) = answer(reader).await? else {
            bail!("the orchestrator did not renew the certificate");
        };
        let identity = Identity::with(certificate, key_pem.expose().to_owned());
        // The file first: a certificate that is only in memory is lost with the process.
        store(&self.settings.state_dir.join("identity.json"), &identity).await?;
        *self.identity.lock().unwrap_or_else(PoisonError::into_inner) = identity;
        tracing::info!("The certificate of the runner was renewed");
        Ok(())
    }

    /// One run: its files, its packages, the folder, the process, the relay of the session, the
    /// report, the cleanup.
    async fn one_run(&self, mut reader: Reader, mut writer: Writer, time_limit: Duration, archive_bytes: u64, packages: Vec<Package>, files: Vec<FileHeader>) -> Result<()> {
        // The timer of the orchestrator started with `start`: the packages take time of the run.
        let begun = Instant::now();
        if archive_bytes > MAX_ARCHIVE_BYTES {
            bail!("the orchestrator sent a test case file of {archive_bytes} bytes");
        }
        if !files_fit(&files) {
            bail!("the orchestrator sent {} files for a run, over the limits of a run", files.len());
        }
        let archive = read_exactly(&mut reader, archive_bytes).await.context("the connection ended inside the test case file")?;
        let mut run_files = Vec::with_capacity(files.len());
        for file in files {
            let content = read_exactly(&mut reader, file.size_bytes).await.context("the connection ended inside a file of the run")?;
            run_files.push(RunFile { file_name: file.file_name, content });
        }
        let place = if packages.is_empty() {
            self.place.clone()
        } else {
            let (place, list) = self.with_packages(&packages);
            if let Some(refusal) = self.packages_ready(&place, list, packages, time_limit).await.refusal() {
                wire::send(&mut writer, &refusal).await?;
                let _ = writer.shutdown().await;
                return Ok(());
            }
            place
        };
        let time_limit = time_limit.saturating_sub(begun.elapsed());
        let folder = place.new_folder();
        let outcome = match local::start(&place, &folder, &archive, &run_files).await {
            Ok(started) => self.run_in(started, &folder, time_limit, &mut reader, &mut writer).await,
            Err(error) => {
                tracing::error!("A run could not start: {error}");
                let failed = FromRunner::Failed { code: "run_start_failed".to_owned(), message: "The runner could not start the run.".to_owned() };
                wire::send(&mut writer, &failed).await.map_err(Into::into)
            }
        };
        local::remove_folder(&folder).await;
        let _ = writer.shutdown().await;
        outcome
    }

    async fn run_in(&self, (process, mut pipes): (Process, Pipes), folder: &Path, time_limit: Duration, reader: &mut Reader, writer: &mut Writer) -> Result<()> {
        wire::send(writer, &FromRunner::Started).await?;

        // The bytes of the session, both ways, until the runtime closes its output.
        let relayed = tokio::time::timeout(time_limit, async {
            tokio::select! {
                from_runtime = tokio::io::copy(&mut pipes.stdout, writer) => from_runtime.is_ok(),
                // The end of what the orchestrator sends: it gave the run up. An error is a
                // runtime that reads no more, and the other copy says how it ended.
                to_runtime = tokio::io::copy(reader, &mut pipes.stdin) => to_runtime.is_err(),
            }
        })
        .await;
        let timed_out = relayed.is_err();
        let orchestrator_is_there = relayed.unwrap_or(true);
        // After a time limit or without the orchestrator nothing is waited for.
        let grace = if timed_out || !orchestrator_is_there { Duration::ZERO } else { SHUTDOWN_GRACE };
        drop(pipes);
        let ended = process.end(grace).await?;
        if timed_out {
            tracing::warn!("A run was killed at its time limit of {time_limit:?}");
        }
        if !orchestrator_is_there {
            bail!("the orchestrator closed the connection during a run, which was killed: {}", ended.stderr.trim());
        }

        // Every process of the run is dead: the report cannot change any more.
        let (report_folder, max_bytes) = (folder.to_owned(), self.place.report_max_bytes);
        let report = match tokio::task::spawn_blocking(move || local::open_report(&report_folder, max_bytes)).await? {
            Ok(report) => report.filter(|_| !timed_out),
            Err(failure) => {
                tracing::warn!("The report of a run is not sent: {failure}");
                None
            }
        };
        let ended = Ended { timed_out, report_bytes: report.as_ref().map(|(_, size)| *size) };
        let event = json!({"jsonrpc": "2.0", "method": RUNNER_ENDED, "params": ended}).to_string();
        framing::write_message(writer, event.as_bytes()).await?;
        if let Some((file, size)) = report
            && matches!(answer(reader).await?, FromOrchestrator::SendReport)
        {
            tokio::io::copy(&mut tokio::fs::File::from_std(file).take(size), writer).await?;
            writer.flush().await?;
        }
        Ok(())
    }

    /// The place of a run with the folder of its package list, and the list with its hashes as the
    /// map of the installations knows it.
    fn with_packages(&self, packages: &[Package]) -> (Place, String) {
        let hashes = |package: &Package| package.hashes.as_slice().iter().map(ToString::to_string).collect::<Vec<String>>().join(",");
        let list = packages.iter().map(|package| format!("{}=={} {}", package.name.as_str(), package.version.as_str(), hashes(package))).collect::<Vec<String>>().join("\n");
        // The folder of the packages is named after the list with its hashes: a run never finds
        // files that were installed for other hashes. Half of the digest keeps the paths of the
        // package files short.
        let named = Sha256Digest(Sha256::digest(&list).into()).to_string();
        let mut place = self.place.clone();
        place.packages = place.packages.map(|root| root.join(&named[..32]));
        (place, list)
    }

    /// Installs a package list that the orchestrator sends before the connection takes a run, as
    /// for a run, and says how it went.
    async fn prepare_packages(&self, writer: &mut Writer, packages: Vec<Package>) -> Result<()> {
        let (place, list) = self.with_packages(&packages);
        let outcome = self.packages_ready(&place, list, packages, INSTALL_TIME_LIMIT).await;
        Ok(wire::send(writer, &FromRunner::Prepared { code: outcome.not_prepared() }).await?)
    }

    /// Makes sure that the folder of a package list is there. `list` names the packages with
    /// their hashes: a run or a preparation whose list is being installed already waits for that
    /// installation. It waits at most `wait`; the installation goes on after it, for the next run.
    async fn packages_ready(&self, place: &Place, list: String, packages: Vec<Package>, wait: Duration) -> Packages {
        let mut ended = {
            let mut installing = self.installing.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(ended) = installing.get(&list) {
                ended.clone()
            } else {
                let (done, ended) = watch::channel(None);
                installing.insert(list.clone(), ended.clone());
                let (place, installing) = (place.clone(), Arc::clone(&self.installing));
                tokio::spawn(async move {
                    let outcome = install(&place, &packages).await;
                    // The next run with this list installs again: the runtime finds the folder at once.
                    installing.lock().unwrap_or_else(PoisonError::into_inner).remove(&list);
                    done.send_replace(Some(outcome));
                });
                ended
            }
        };
        match tokio::time::timeout(wait, ended.wait_for(Option::is_some)).await {
            Ok(Ok(outcome)) => outcome.unwrap_or(Packages::Unavailable),
            // The task of the installation ended without an answer.
            Ok(Err(_)) => Packages::Unavailable,
            Err(_) => Packages::TimeLimit,
        }
    }
}

/// Installs a package list with the runtime of the runner, in a folder of the runner that no run
/// sees. The details of a failure go to the log.
async fn install(place: &Place, packages: &[Package]) -> Packages {
    let folder = place.new_folder();
    let outcome = install_in(place, &folder, packages).await;
    local::remove_folder(&folder).await;
    outcome.unwrap_or_else(|error| {
        tracing::error!("A list of Python packages could not be installed: {error:#}");
        Packages::Unavailable
    })
}

/// `python -m alyvix packages install --hashes` with the list, in the environment of the runner,
/// so pip takes the package index that the account of the runner is set up with. The runtime
/// installs the packages that the file of the hashes names, into the folder that a run of a test
/// case with that list finds. Every process of the installer is in a job, which is killed at the
/// time limit.
async fn install_in(place: &Place, folder: &Path, packages: &[Package]) -> Result<Packages> {
    // Every hash of a package: pip installs the file of the index that has one of them.
    let hashes: BTreeMap<String, &PackageHashes> = packages.iter().map(|package| (format!("{}=={}", package.name.as_str(), package.version.as_str()), &package.hashes)).collect();
    let hashes_file = folder.join("hashes.json");
    tokio::fs::create_dir(folder).await.context("create the folder of the installation")?;
    tokio::fs::write(&hashes_file, serde_json::to_vec(&hashes)?).await.context("write the file of the hashes")?;

    let text = |path: &Path| path.to_str().map(str::to_owned).context("a path of the installation is not text");
    let target = place.packages.as_deref().context("the runner has no folder for the Python packages")?;
    let mut environment: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, _)| !name.eq_ignore_ascii_case(PACKAGES_VARIABLE))
        .collect();
    environment.push((PACKAGES_VARIABLE.to_owned(), text(target)?));
    let arguments = vec!["-I".to_owned(), "-m".to_owned(), "alyvix".to_owned(), "packages".to_owned(), "install".to_owned(), "--hashes".to_owned(), text(&hashes_file)?];
    let spec = Spec { program: place.runtime_home.join(local::PYTHON), arguments, folder: folder.to_owned(), environment, limits: place.limits };
    let (process, Pipes { stdin, mut stdout }) = Process::spawn(spec).await.context("start the installer")?;
    drop(stdin);
    // The standard output only says what the installer does; its errors are on the standard error.
    let drained = tokio::time::timeout(INSTALL_TIME_LIMIT, tokio::io::copy(&mut stdout, &mut tokio::io::sink())).await;
    drop(stdout);
    let timed_out = drained.is_err();
    let ended = process.end(if timed_out { Duration::ZERO } else { SHUTDOWN_GRACE }).await.context("end the installer")?;
    let outcome = if timed_out { Packages::TimeLimit } else { Packages::of_exit(ended.exit_code) };
    if outcome != Packages::Ready {
        // The runtime made the folder of the list for its work: it stays only with packages in it.
        let _ = tokio::fs::remove_dir(target).await;
        let names: Vec<&String> = hashes.keys().collect();
        tracing::warn!("The Python packages {names:?} were not installed ({outcome:?}): {}", ended.stderr.trim());
    }
    Ok(outcome)
}

/// Whether the browser of the test cases starts with its sandbox on this runner, as `alyvix
/// browsers check` finds it in a folder like the one of a run, with the limits of a run. `None`:
/// it does not start. A warning says when it starts only without its sandbox, or not at all.
async fn check_browser(place: &Place) -> Option<bool> {
    match ask_runtime(place, &["browsers", "check"], BROWSER_CHECK_TIME_LIMIT).await {
        Ok((Some(0), _)) => Some(true),
        Ok((Some(3), _)) => {
            let restricted = tokio::fs::read_to_string(USERNS_RESTRICTION).await.is_ok_and(|value| value.trim() == "1");
            tracing::warn!("The browser of the test cases starts only without its sandbox on this runner, so a page that takes the browser over reaches the account of the runner. {}", no_sandbox_remedy(restricted));
            Some(false)
        }
        Ok((_, stderr)) => {
            tracing::warn!("The browser of the test cases does not start on this runner: {}", stderr.trim());
            None
        }
        Err(error) => {
            tracing::warn!("The browser of the test cases could not be checked on this runner: {error:#}");
            None
        }
    }
}

/// What to do when the browser starts only without its sandbox. `userns_restricted`: the kernel
/// setting of [`USERNS_RESTRICTION`] is 1, the cause on Ubuntu 23.10 and later.
fn no_sandbox_remedy(userns_restricted: bool) -> &'static str {
    if userns_restricted {
        "Here the kernel setting kernel.apparmor_restrict_unprivileged_userns = 1 gives the user namespaces of the sandbox only to a browser under an AppArmor profile that allows them. On a host, install the AppArmor profile of the browsers (wiki page \"Add a runner\", section \"The sandbox of the browser on Linux\"); in a container, give the runner the system call filter of its image and run it under the AppArmor profile of the container runtime."
    } else {
        "In a container, give the runner the system call filter of its image."
    }
}

/// The browser engines that are installed on this runner, as `alyvix browsers installed <engine>`
/// says it for each engine, as capabilities `browser:<engine>`. When one answer is neither
/// "installed" (exit code 0) nor "not installed" (1), the runner does not know its engines and
/// states none: the orchestrator then counts it as a place that may have any of them.
async fn installed_engines(place: &Place, time_limit: Duration) -> Vec<String> {
    let engines: Vec<String> = BrowserEngine::iter().map(|engine| engine.to_value()).collect();
    let questions: Vec<[&str; 3]> = engines.iter().map(|engine| ["browsers", "installed", engine.as_str()]).collect();
    let answers = join_all(questions.iter().map(|question| ask_runtime(place, question, time_limit))).await;
    let mut installed = Vec::new();
    for (engine, answer) in engines.iter().zip(answers) {
        match answer {
            Ok((Some(0), _)) => installed.push(format!("{BROWSER_ENGINE}{engine}")),
            Ok((Some(1), _)) => {}
            Ok((code, stderr)) => {
                let code = code.map_or_else(|| "none: it did not end in time".to_owned(), |code| code.to_string());
                tracing::warn!("The runtime did not say whether the browser {engine} is installed on this runner (exit code {code}), so the runner states no browser engine: {}", stderr.trim());
                return Vec::new();
            }
            Err(error) => {
                tracing::warn!("The browser engines of this runner could not be checked, so the runner states none: {error:#}");
                return Vec::new();
            }
        }
    }
    installed
}

/// `python -I -m alyvix <arguments>` in a new folder with the environment and the limits of a run;
/// the folder is removed after it. The exit code, `None` when the program was stopped at
/// `time_limit`, and the end of its standard error.
async fn ask_runtime(place: &Place, arguments: &[&str], time_limit: Duration) -> Result<(Option<u32>, String)> {
    let folder = place.new_folder();
    let asked = ask_runtime_in(place, &folder, arguments, time_limit).await;
    local::remove_folder(&folder).await;
    asked
}

async fn ask_runtime_in(place: &Place, folder: &Path, arguments: &[&str], time_limit: Duration) -> Result<(Option<u32>, String)> {
    for made in [folder, &folder.join("tmp"), &folder.join("home")] {
        tokio::fs::create_dir(made).await.context("create the folder of the check")?;
    }
    let arguments = ["-I", "-m", "alyvix"].iter().chain(arguments).map(|argument| (*argument).to_owned()).collect();
    let spec = Spec { program: place.runtime_home.join(local::PYTHON), arguments, folder: folder.to_owned(), environment: local::environment(place, folder)?, limits: place.limits };
    let (process, Pipes { stdin, mut stdout }) = Process::spawn(spec).await.context("start the check")?;
    drop(stdin);
    let drained = tokio::time::timeout(time_limit, tokio::io::copy(&mut stdout, &mut tokio::io::sink())).await;
    drop(stdout);
    let ended = process.end(if drained.is_err() { Duration::ZERO } else { SHUTDOWN_GRACE }).await.context("end the check")?;
    Ok((ended.exit_code, ended.stderr))
}

/// Whether the files of a run are within the limits of a run. They are checked before they are
/// read, so a message cannot make the runner take more memory.
fn files_fit(files: &[FileHeader]) -> bool {
    let total = files.iter().try_fold(0_u64, |total, file| (file.size_bytes <= FILE_MAX_BYTES).then(|| total.saturating_add(file.size_bytes)));
    files.len() <= COUNT_MAX && total.is_some_and(|total| total <= TOTAL_MAX_BYTES)
}

/// The next `size` bytes of the connection, which must all come.
async fn read_exactly(reader: &mut Reader, size: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    (&mut *reader).take(size).read_to_end(&mut bytes).await?;
    if bytes.len() as u64 != size {
        bail!("{} bytes of {size} came", bytes.len());
    }
    Ok(bytes)
}

/// The next message of the orchestrator, which must come soon.
async fn answer(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<FromOrchestrator> {
    Ok(tokio::time::timeout(ANSWER_WAIT, wire::receive(reader)).await.map_err(|_| anyhow!("the orchestrator did not answer in time"))??)
}

/// Opens a connection to the runner endpoint. The orchestrator is known by the certificate of
/// the internal authority, under its fixed name, whatever address is dialled.
async fn dial(address: &str, authority_pem: &str, identity: Option<&Identity>) -> Result<(Reader, Writer)> {
    let client = identity.map(|identity| (identity.certificate_pem.as_str(), identity.key_pem.as_str()));
    let config = pki::client_config_from_pem(authority_pem, client)?;
    let name = ServerName::try_from(pki::ORCHESTRATOR_NAME)?;
    let connected = async {
        let stream = TcpStream::connect(address).await?;
        TlsConnector::from(Arc::new(config)).connect(name, stream).await
    };
    let stream = tokio::time::timeout(ANSWER_WAIT, connected)
        .await
        .map_err(|_| anyhow!("the orchestrator at {address} did not answer in time"))?
        .with_context(|| format!("connect to the orchestrator at {address}"))?;
    let (reader, writer) = tokio::io::split(stream);
    Ok((BufReader::new(reader), writer))
}

/// Dials until the orchestrator answers: a runner that starts with its machine may be up before
/// its orchestrator, and a service that ended would stay down.
async fn dial_until_answered(address: &str, authority_pem: &str) -> (Reader, Writer) {
    let mut pause = Duration::from_secs(1);
    loop {
        match dial(address, authority_pem, None).await {
            Ok(connection) => return connection,
            Err(error) => tracing::warn!("The runner cannot enrol yet: {error:#}"),
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(LONGEST_PAUSE);
    }
}

/// Makes a key pair and gets a certificate for it with the one-time token. While the server
/// answers that the runner may enrol later (its tenant does not exist yet), it tries again.
async fn enrol(settings: &RunnerSettings, authority_pem: &str) -> Result<Identity> {
    let token_file = settings.token_file.as_ref().context("the runner has no certificate and no token_file to enrol with")?;
    let token = tokio::fs::read_to_string(token_file).await.with_context(|| format!("read the enrolment token, {}", token_file.display()))?;
    let (key_pem, request_pem) = pki::runner_request()?;
    let enrol = FromRunner::Enrol { protocol_version: wire::PROTOCOL_VERSION, token: token.trim().to_owned(), request_pem };
    let mut pause = Duration::from_secs(1);
    let mut said = None;
    loop {
        let (mut reader, mut writer) = dial_until_answered(&settings.orchestrator, authority_pem).await;
        wire::send(&mut writer, &enrol).await?;
        match answer(&mut reader).await? {
            FromOrchestrator::Enrolled(certificate) => return Ok(Identity::with(certificate, key_pem.expose().to_owned())),
            FromOrchestrator::Refused { code, message } if code == wire::ENROLMENT_WAITING => {
                if said.as_ref() != Some(&message) {
                    tracing::warn!("The runner cannot enrol yet: {message}");
                    said = Some(message);
                }
            }
            FromOrchestrator::Refused { code, message } => bail!("the orchestrator refused the enrolment ({code}): {message}"),
            _ => bail!("the orchestrator did not answer the enrolment as the protocol says"),
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(LONGEST_PAUSE);
    }
}

async fn store(file: &Path, identity: &Identity) -> Result<()> {
    let (file, content) = (file.to_owned(), serde_json::to_vec(identity)?);
    // On Windows the file takes the permissions of the state folder, which
    // `--install-runner-service` gives to the account of the service and the administrators only.
    tokio::task::spawn_blocking(move || {
        if let Some(folder) = file.parent() {
            std::fs::create_dir_all(folder).with_context(|| format!("create {}", folder.display()))?;
        }
        write_atomic(&file, &content)
    })
    .await?
}

/// Removes the folders of runs that a runner which was stopped left behind.
async fn remove_leftovers(work_dir: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(work_dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry.file_name().to_string_lossy().starts_with("run-") {
            local::remove_folder(&entry.path()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use sea_orm::sea_query::Expr;
    use sea_orm::{ActiveModelTrait, ActiveValue, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
    use serde_json::Value;
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::alpha::entities::enums::RunExit;
    use crate::alpha::entities::{runners, schedules, testcase_revisions};
    use crate::alpha::repositories::packages;
    use crate::alpha::repositories::runners::{Change, NewRunner, by_id, change, declare, id_by_name, retire, revoke, token_sha256};
    use crate::alpha::runs::declared::{Declarations, new_token};
    use crate::alpha::runs::endpoint::{Endpoint, Places, execute_on};
    use crate::alpha::runs::local::tests::{data_file, left_in, request};
    use crate::alpha::runs::pool::{ConnectedRunner, Need, RunnerPool, Slot};
    use crate::alpha::runs::run::{Executed, Failure, REPORT_MAX_BYTES, Request};
    use crate::alpha::schemas::RunnerInfo;
    use crate::alpha::session::testing;
    use crate::entities::tenants;
    use crate::pki::InternalCa;

    const HEARTBEAT: Duration = Duration::from_millis(300);
    const SOON: Duration = Duration::from_secs(30);

    #[test]
    fn a_browser_without_sandbox_is_explained_by_the_apparmor_setting_only_when_it_is_on() {
        let restricted = no_sandbox_remedy(true);
        assert!(restricted.contains("kernel.apparmor_restrict_unprivileged_userns = 1"));
        assert!(restricted.contains("The sandbox of the browser on Linux"));
        assert!(!no_sandbox_remedy(false).contains("apparmor"));
        assert!(no_sandbox_remedy(false).contains("system call filter"));
    }

    /// An orchestrator as far as runners see it: the registry in a new database, the authority,
    /// `runners.json` with the pass that reads it, and the endpoint on a free port of the
    /// loopback address. The pass runs when a test changes the file.
    struct Server {
        database: TestDatabase,
        ca: Arc<InternalCa>,
        endpoint: Arc<Endpoint>,
        pool: Places,
        address: String,
        root: PathBuf,
        shutdown: CancellationToken,
        /// The tenant `first`, for the runners of the tests that need only one.
        tenant: i32,
        /// The runners of `runners.json`, and the pass.
        declared: tokio::sync::Mutex<(Vec<Value>, Declarations)>,
    }

    impl Server {
        async fn start() -> Self {
            let database = TestDatabase::with_alpha().await;
            let ca = Arc::new(InternalCa::for_tests());
            let root = std::env::temp_dir().join(format!("alyvix-runner-test-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(root.join("spool")).unwrap();
            std::fs::write(root.join("ca.crt"), ca.certificate_pem()).unwrap();
            let pool: Places = RunnerPool::default();
            let endpoint = Endpoint::with_heartbeat(database.db.clone(), Arc::clone(&ca), pool.clone(), root.join("spool"), REPORT_MAX_BYTES, HEARTBEAT);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let tls = Arc::new(pki::runner_endpoint_config(&ca.issue_server().unwrap(), &ca).unwrap());
            let shutdown = CancellationToken::new();
            tokio::spawn(Arc::clone(&endpoint).serve(listener, tls, shutdown.clone()));
            let tenant = tenant(&database.db, "first").await;
            let mut declarations = Declarations::new(root.join("runners.json"), database.db.clone(), Arc::clone(&endpoint));
            declarations.pass().await;
            Self { database, ca, endpoint, pool, address, root, shutdown, tenant, declared: tokio::sync::Mutex::new((Vec::new(), declarations)) }
        }

        fn db(&self) -> &DatabaseConnection {
            &self.database.db
        }

        /// Changes `runners.json` and passes over it, as the orchestrator does every 15 seconds.
        async fn declare(&self, change: impl FnOnce(&mut Vec<Value>)) {
            let mut declared = self.declared.lock().await;
            change(&mut declared.0);
            std::fs::write(self.root.join("runners.json"), json!({"runners": declared.0}).to_string()).unwrap();
            declared.1.pass().await;
        }

        /// A runner in `runners.json` with a new token, and the settings to start it: each runner
        /// has its folders.
        async fn runner(&self, name: &str, tenant: &str, slots: i32) -> RunnerSettings {
            let home = self.root.join(name);
            std::fs::create_dir_all(&home).unwrap();
            let token_sha256 = self.new_token(&home.join("token"));
            self.declare(|runners| runners.push(json!({"name": name, "tenant": tenant, "slots": slots, "token_sha256": token_sha256}))).await;
            RunnerSettings {
                orchestrator: self.address.clone(),
                authority_file: self.root.join("ca.crt"),
                token_file: Some(home.join("token")),
                state_dir: home.join("state"),
                runtime_home: testing::runtime_home(),
                browsers: testing::browsers(),
                work_dir: home.join("work"),
                max_processes: default_processes(),
                max_memory_mb: default_memory_mb(),
                max_report_mb: default_report_mb(),
            }
        }

        /// A new token in `file`, and its hash for `runners.json`.
        fn new_token(&self, file: &Path) -> String {
            let (token, sha256) = new_token();
            std::fs::write(file, token.expose()).unwrap();
            sha256
        }

        /// The row of a runner in the registry.
        async fn row(&self, name: &str) -> runners::Model {
            by_id(self.db(), id_by_name(self.db(), name).await.unwrap().unwrap()).await.unwrap().unwrap()
        }

        async fn free_slots(&self, wanted: u32) {
            let reached = async {
                while self.pool.free() != wanted {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            };
            tokio::time::timeout(SOON, reached).await.unwrap_or_else(|_| panic!("the pool has {} free slots, not {wanted}", self.pool.free()));
        }

        fn take(&self, tenant: i32) -> Slot<tokio::sync::oneshot::Sender<crate::alpha::runs::endpoint::Job>> {
            self.pool.take(Need { tenant, capabilities: &["browser".to_owned()], location: None }).unwrap().expect("a free slot")
        }

        async fn execute(&self, tenant: i32, archive: Vec<u8>, time_limit: Duration) -> Result<Executed, Failure> {
            let mut slot = self.take(tenant);
            execute_on(slot.connection.take().unwrap(), request(archive, time_limit)).await
        }

        async fn stop(self) {
            self.shutdown.cancel();
            // A scanner or a child that just ended may still hold a file.
            local::remove_folder(&self.root).await;
            self.database.drop().await;
        }
    }

    #[tokio::test]
    async fn a_runner_without_a_certificate_waits_for_an_orchestrator_that_does_not_answer() {
        let root = std::env::temp_dir().join(format!("alyvix-runner-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("ca.crt"), InternalCa::for_tests().certificate_pem()).unwrap();
        std::fs::write(root.join("token"), "a token").unwrap();
        // A port that nothing listens on: it was free a moment ago.
        let nobody = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().to_string();
        let settings = RunnerSettings {
            orchestrator: nobody,
            authority_file: root.join("ca.crt"),
            token_file: Some(root.join("token")),
            state_dir: root.join("state"),
            runtime_home: root.join("no runtime"),
            browsers: root.join("browsers"),
            work_dir: root.join("work"),
            max_processes: default_processes(),
            max_memory_mb: default_memory_mb(),
            max_report_mb: default_report_mb(),
        };
        let (runner, shutdown) = start(settings);
        // Long enough for more than one try.
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!runner.is_finished(), "the runner ended instead of trying again");
        shutdown.cancel();
        tokio::time::timeout(SOON, runner).await.expect("the runner stops when it is asked to").unwrap().unwrap();
        local::remove_folder(&root).await;
    }

    fn start(settings: RunnerSettings) -> (JoinHandle<Result<()>>, CancellationToken) {
        let shutdown = CancellationToken::new();
        (tokio::spawn(run(settings, shutdown.clone())), shutdown)
    }

    async fn tenant(db: &DatabaseConnection, name: &str) -> i32 {
        tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(db).await.unwrap().id
    }

    fn stored_identity(settings: &RunnerSettings) -> Identity {
        serde_json::from_slice(&std::fs::read(settings.state_dir.join("identity.json")).unwrap()).unwrap()
    }

    fn fingerprint(certificate_pem: &str) -> Vec<u8> {
        use rustls::pki_types::pem::PemObject;
        Sha256::digest(rustls::pki_types::CertificateDer::from_pem_slice(certificate_pem.as_bytes()).unwrap()).to_vec()
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL and ALYVIX_TEST_RUNTIME_HOME"]
    async fn a_runner_enrols_and_executes_the_runs_of_its_tenant_only() {
        let server = Server::start().await;
        let (ours, others) = (tenant(server.db(), "ours").await, tenant(server.db(), "others").await);
        let settings = server.runner("rome-1", "ours", 2).await;
        let (runner, shutdown) = start(settings.clone());
        server.free_slots(2).await;
        let registered = server.row("rome-1").await;

        let known = runners::Entity::find_by_id(registered.id).one(server.db()).await.unwrap().unwrap();
        assert_eq!(known.certificate_sha256, Some(fingerprint(&stored_identity(&settings).certificate_pem)));
        // The capabilities of a headless process, and the engine that the runtime of the tests has.
        assert_eq!((known.executable_version.as_deref(), &known.capabilities[..3]), (Some(SERVER_VERSION), CAPABILITIES.map(str::to_owned).as_slice()));
        assert!(known.capabilities.contains(&"browser:chromium".to_owned()), "{:?}", known.capabilities);
        assert!(known.enrolment_used_at.is_some() && known.last_seen_at.is_some() && known.runtime_version.is_some());
        // The browser starts there: with its sandbox, or without it where the sandbox cannot start.
        assert!(known.browser_sandbox.is_some());

        // A run of another tenant never goes to this runner.
        let refused = server.pool.take(Need { tenant: others, capabilities: &[], location: None }).err().unwrap();
        assert_eq!(refused.code(), "no_runner_available");
        // A schedule that names a location runs only in places with that label.
        assert!(server.pool.take(Need { tenant: ours, capabilities: &[], location: Some("oslo") }).is_err());
        assert!(server.pool.take(Need { tenant: ours, capabilities: &[], location: Some("default") }).unwrap().is_some());
        // The slot that was taken and given back closed its connection: the runner dials again.
        server.free_slots(2).await;

        let page = testing::archive(testing::page("data:text/html,<title>ok</title><h1>ok</h1>")).await;
        let executed = server.execute(ours, page.clone(), Duration::from_secs(120)).await.unwrap();
        assert_eq!((executed.finished.exit, executed.finished.error_code.as_deref()), (RunExit::Ok, None));
        let report = executed.report.expect("the report of the run came back");
        assert!(report.starts_with(server.root.join("spool")) && std::fs::metadata(&report).unwrap().len() > 0);
        std::fs::remove_file(&report).unwrap();

        // The file of a file parameter comes with the run, and the test case gets it.
        server.free_slots(2).await;
        let giving = testing::archive(testing::giving_file("input.csv: from the server")).await;
        let mut slot = server.take(ours);
        let with_file = Request { files: vec![data_file("input.csv", b"from the server")], ..request(giving, Duration::from_secs(120)) };
        let executed = execute_on(slot.connection.take().unwrap(), with_file).await.unwrap();
        drop(slot);
        assert_eq!((executed.finished.exit, executed.finished.error_code.as_deref()), (RunExit::Ok, None), "{:?}", executed.finished.error_message);
        std::fs::remove_file(executed.report.unwrap()).unwrap();

        // After a run the runner is back with both slots, and its folder of runs is empty.
        server.free_slots(2).await;
        assert_eq!(left_in(&settings.work_dir), 0);

        // The time limit of the runner kills a run, and the orchestrator hears why.
        let failure = server.execute(ours, page, Duration::from_millis(50)).await.unwrap_err();
        assert_eq!(failure.code(), "run_time_limit", "{failure:?}");
        let failure = server.execute(ours, b"not an archive".to_vec(), Duration::from_secs(60)).await.unwrap_err();
        assert_eq!(failure.code(), "archive_invalid", "{failure:?}");
        server.free_slots(2).await;
        assert_eq!((left_in(&settings.work_dir), left_in(&server.root.join("spool"))), (0, 0));

        // The token worked once: a second runner with it is refused.
        let thief = RunnerSettings { state_dir: server.root.join("thief"), ..settings };
        let error = Runner::prepare(thief).await.err().expect("the token is used up");
        assert!(format!("{error:#}").contains("enrolment_refused"), "{error:#}");

        shutdown.cancel();
        runner.await.unwrap().unwrap();
        server.free_slots(0).await;
        server.stop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL and ALYVIX_TEST_RUNTIME_HOME"]
    async fn a_runner_that_is_killed_during_a_run_gives_a_run_that_is_lost() {
        let server = Server::start().await;
        let settings = server.runner("fragile", "first", 1).await;
        let (runner, _shutdown) = start(settings);
        server.free_slots(1).await;

        let page = testing::archive(testing::page("data:text/html,<h1>ok</h1>")).await;
        let run = server.execute(server.tenant, page, Duration::from_secs(120));
        let killed = async {
            // The runtime of the run is still starting.
            tokio::time::sleep(Duration::from_millis(700)).await;
            runner.abort();
        };
        let (outcome, ()) = tokio::join!(run, killed);
        let failure = outcome.unwrap_err();
        assert_eq!(failure.code(), "runner_lost", "{failure:?}");
        // The run is not repeated, and nothing of it is in the spool.
        assert_eq!((server.pool.free(), left_in(&server.root.join("spool"))), (0, 0));
        server.stop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL and ALYVIX_TEST_RUNTIME_HOME"]
    async fn a_runner_left_out_of_the_file_is_disconnected_and_comes_back_only_when_it_is_declared() {
        let server = Server::start().await;
        let settings = server.runner("leaving", "first", 2).await;
        let (runner, shutdown) = start(settings.clone());
        server.free_slots(2).await;

        // Out of runners.json: revoked with its certificate, and its connections are closed.
        let entry = server.declared.lock().await.0[0].clone();
        server.declare(Vec::clear).await;
        server.free_slots(0).await;
        let revoked = server.row("leaving").await;
        assert!(revoked.revoked_at.is_some() && revoked.certificate_sha256.is_some());

        // Its certificate is of the authority, so the handshake passes, and nothing more.
        let identity = stored_identity(&settings);
        let (mut reader, mut writer) = dial(&server.address, server.ca.certificate_pem(), Some(&identity)).await.unwrap();
        let hello = FromRunner::Hello { protocol_version: wire::PROTOCOL_VERSION, executable_version: "1".to_owned(), runtime_version: Some("1".to_owned()), platform: PLATFORM, capabilities: Vec::new(), browser_sandbox: Some(true) };
        let _ = wire::send(&mut writer, &hello).await;
        assert!(wire::receive::<FromOrchestrator>(&mut reader).await.is_err());
        // The runner keeps dialling and is not a place again, until it is declared again.
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(server.pool.free(), 0);
        server.declare(|runners| runners.push(entry.clone())).await;
        server.free_slots(2).await;

        // A revocation by the API forgets the certificate and the token: the same entry does not
        // bring the runner back.
        assert!(retire(server.db(), revoked.id).await.unwrap());
        server.endpoint.disconnect(revoked.id);
        server.free_slots(0).await;
        server.declare(|_| {}).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(server.pool.free(), 0);
        shutdown.cancel();
        runner.await.unwrap().unwrap();
        // A new token does: the runner enrols with it again.
        std::fs::remove_file(settings.state_dir.join("identity.json")).unwrap();
        std::fs::remove_file(settings.token_file.as_ref().unwrap()).unwrap();
        let token_sha256 = server.new_token(settings.token_file.as_ref().unwrap());
        server.declare(|runners| runners[0]["token_sha256"] = json!(token_sha256)).await;
        let (runner, shutdown) = start(settings);
        server.free_slots(2).await;

        shutdown.cancel();
        runner.await.unwrap().unwrap();
        server.stop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL and ALYVIX_TEST_RUNTIME_HOME"]
    async fn a_runner_whose_tenant_comes_later_enrols_by_itself() {
        let server = Server::start().await;
        let settings = server.runner("early", "later", 1).await;
        let (runner, shutdown) = start(settings.clone());
        // The runner is told to wait, and does not end.
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!runner.is_finished(), "the runner ended instead of waiting for its tenant");
        assert!(id_by_name(server.db(), "early").await.unwrap().is_none() && !settings.state_dir.join("identity.json").exists());

        let later = tenant(server.db(), "later").await;
        server.declare(|_| {}).await;
        server.free_slots(1).await;
        assert_eq!(server.row("early").await.tenant_id, later);

        shutdown.cancel();
        runner.await.unwrap().unwrap();
        server.stop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL and ALYVIX_TEST_RUNTIME_HOME"]
    async fn a_changed_runner_connects_again_and_the_pool_takes_the_new_values() {
        let server = Server::start().await;
        let settings = server.runner("moving", "first", 2).await;
        let (runner, shutdown) = start(settings);
        server.free_slots(2).await;
        let registered = server.row("moving").await;

        // The pass stores the values of runners.json, and closes the connections.
        let ours = server.tenant;
        server.declare(|runners| runners[0].as_object_mut().unwrap().extend([("location".to_owned(), json!("rome")), ("slots".to_owned(), json!(1))])).await;
        let connected = async |wanted: Vec<ConnectedRunner>| {
            let reached = async {
                while server.endpoint.capacity().runners != wanted {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            };
            tokio::time::timeout(SOON, reached).await.unwrap_or_else(|_| panic!("the pool has {:?}", server.endpoint.capacity()));
        };
        let moved = |location: &str| vec![ConnectedRunner { name: "moving".to_owned(), tenant_id: ours, location: location.to_owned(), slots: 1, free: 1, busy: 0 }];
        connected(moved("rome")).await;
        assert_eq!(server.pool.take(Need { tenant: ours + 1, capabilities: &[], location: None }).err().unwrap().code(), "no_runner_available");

        // When the message that closes the connections is lost, the next heartbeat sees the change.
        change(server.db(), registered.id, Change { location: "oslo", slots: 1 }).await.unwrap().unwrap();
        connected(moved("oslo")).await;
        assert!(revoke(server.db(), registered.id).await.unwrap());
        connected(Vec::new()).await;

        shutdown.cancel();
        runner.await.unwrap().unwrap();
        server.stop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL and ALYVIX_TEST_RUNTIME_HOME"]
    async fn a_certificate_near_its_end_is_renewed_and_the_new_one_takes_its_place() {
        let server = Server::start().await;
        let settings = server.runner("old", "first", 1).await;
        // The runner enrols, and then believes that its certificate ends tomorrow.
        let enrolled = Runner::prepare(settings.clone()).await.unwrap().identity();
        let registered = server.row("old").await;
        let first = fingerprint(&enrolled.certificate_pem);
        let soon = time::OffsetDateTime::now_utc().unix_timestamp() + 24 * 3600;
        store(&settings.state_dir.join("identity.json"), &Identity { not_after: soon, ..enrolled }).await.unwrap();

        let (runner, shutdown) = start(settings.clone());
        let renewed = async {
            loop {
                let now = fingerprint(&stored_identity(&settings).certificate_pem);
                if now != first {
                    break now;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let second = tokio::time::timeout(SOON, renewed).await.expect("the certificate is renewed at a heartbeat");
        assert!(!stored_identity(&settings).renewal_is_due());
        // Both certificates work until the runner connects with the new one.
        let row = runners::Entity::find_by_id(registered.id).one(server.db()).await.unwrap().unwrap();
        assert_eq!((row.certificate_sha256, row.next_certificate_sha256), (Some(first.clone()), Some(second.clone())));

        // The connection ends, and the runner dials again with its new certificate.
        drop(server.take(server.tenant));
        server.free_slots(1).await;
        let row = runners::Entity::find_by_id(registered.id).one(server.db()).await.unwrap().unwrap();
        assert_eq!((row.certificate_sha256, row.next_certificate_sha256), (Some(second), None));

        shutdown.cancel();
        runner.await.unwrap().unwrap();
        server.stop().await;
    }

    #[test]
    fn the_files_of_a_run_are_checked_against_the_limits_of_a_run_before_they_are_read() {
        let file = |size_bytes: u64| FileHeader { file_name: serde_json::from_value(json!("a.csv")).unwrap(), size_bytes };
        assert!(files_fit(&[]));
        assert!(files_fit(&vec![file(1); COUNT_MAX]));
        assert!(!files_fit(&vec![file(1); COUNT_MAX + 1]));
        assert!(files_fit(&[file(FILE_MAX_BYTES)]) && !files_fit(&[file(FILE_MAX_BYTES + 1)]));
        let rest = TOTAL_MAX_BYTES - 6 * FILE_MAX_BYTES;
        assert!(files_fit(&[vec![file(FILE_MAX_BYTES); 6], vec![file(rest)]].concat()));
        assert!(!files_fit(&[vec![file(FILE_MAX_BYTES); 6], vec![file(rest + 1)]].concat()));
        // Sizes that would overflow a sum do not pass either.
        assert!(!files_fit(&[file(u64::MAX), file(u64::MAX)]));
    }

    /// A small runtime that answers `alyvix browsers installed <engine>` as the file `answers.json`
    /// says: an exit code for each engine, or "sleep" for an answer that does not come. It is a
    /// virtual environment of the Python of the runtime with a package `alyvix` of its own. The
    /// folder of its Python, and the file of the answers.
    async fn answering_runtime(root: &Path) -> (PathBuf, PathBuf) {
        const MAIN: &str = r#"
import json, sys, time
from pathlib import Path
if sys.argv[1:3] != ["browsers", "installed"] or len(sys.argv) != 4:
    sys.exit(9)
answer = json.loads(Path(__file__).with_name("answers.json").read_text())[sys.argv[3]]
if answer == "sleep":
    time.sleep(600)
sys.exit(answer)
"#;
        let made = tokio::process::Command::new(testing::python()).args(["-I", "-m", "venv", "--without-pip"]).arg(root.join("venv")).status().await.unwrap();
        assert!(made.success());
        let home = root.join("venv").join(if cfg!(windows) { "Scripts" } else { "bin" });
        let site = tokio::process::Command::new(home.join(local::PYTHON)).args(["-I", "-c", "import sysconfig; print(sysconfig.get_path('purelib'))"]).output().await.unwrap();
        let package = PathBuf::from(String::from_utf8(site.stdout).unwrap().trim()).join("alyvix");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("__init__.py"), "").unwrap();
        std::fs::write(package.join("__main__.py"), MAIN).unwrap();
        (home, package.join("answers.json"))
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_RUNTIME_HOME"]
    async fn a_runner_states_its_browser_engines_only_when_the_runtime_answers_for_each_one() {
        let root = std::env::temp_dir().join(format!("alyvix-engines-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("work")).unwrap();
        let (runtime_home, answers) = answering_runtime(&root).await;
        let limits = Limits { processes: default_processes(), memory_bytes: default_memory_mb() * 1024 * 1024 };
        let place = Place { runtime_home, browsers: root.join("browsers"), packages: None, work_root: root.join("work"), limits, report_max_bytes: 0 };
        let answer = |codes: Value| std::fs::write(&answers, codes.to_string()).unwrap();

        // Installed (0) or not installed (1): the installed engines are stated.
        answer(json!({"chromium": 0, "firefox": 1, "webkit": 0}));
        assert_eq!(installed_engines(&place, SOON).await, ["browser:chromium", "browser:webkit"]);
        // Any other answer, or no answer in time: the runner does not know, and states none.
        answer(json!({"chromium": 0, "firefox": 2, "webkit": 0}));
        assert!(installed_engines(&place, SOON).await.is_empty());
        answer(json!({"chromium": 0, "firefox": 1, "webkit": "sleep"}));
        let asked = Instant::now();
        assert!(installed_engines(&place, Duration::from_secs(2)).await.is_empty());
        assert!(asked.elapsed() < SOON);
        // The folders of the questions are removed.
        assert_eq!(std::fs::read_dir(root.join("work")).unwrap().count(), 0);
        local::remove_folder(&root).await;
    }

    /// A built package with one module, as the package index would give it, made by the Python of
    /// the runtime. The SHA-256 of its file.
    async fn wheel(shelf: &Path, version: &str) -> Sha256Digest {
        const SCRIPT: &str = r#"
import sys, zipfile
shelf, version = sys.argv[1:3]
about = f"alyvix_test_extra-{version}.dist-info"
with zipfile.ZipFile(f"{shelf}/alyvix_test_extra-{version}-py3-none-any.whl", "w") as wheel:
    wheel.writestr("alyvix_test_extra.py", "ANSWER = 42\n")
    wheel.writestr(f"{about}/METADATA", f"Metadata-Version: 2.1\nName: alyvix_test_extra\nVersion: {version}\n")
    wheel.writestr(f"{about}/WHEEL", "Wheel-Version: 1.0\nGenerator: test\nRoot-Is-Purelib: true\nTag: py3-none-any\n")
    wheel.writestr(f"{about}/RECORD", "")
"#;
        let made = tokio::process::Command::new(testing::python()).args(["-I", "-c", SCRIPT]).arg(shelf).arg(version).status().await.unwrap();
        assert!(made.success());
        Sha256Digest(Sha256::digest(std::fs::read(shelf.join(format!("alyvix_test_extra-{version}-py3-none-any.whl"))).unwrap()).into())
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL and ALYVIX_TEST_RUNTIME_HOME"]
    async fn a_runner_installs_the_packages_of_its_tenant_when_it_connects_and_a_run_gets_them_by_any_of_their_hashes() {
        let logged = Logged::default();
        let writer = logged.clone();
        let subscriber = tracing_subscriber::fmt().with_max_level(tracing::Level::WARN).with_ansi(false).with_writer(move || writer.clone()).finish();
        // The test runs on one thread, with the endpoint and the runner.
        let _logging = tracing::subscriber::set_default(subscriber);
        let server = Server::start().await;
        let shelf = server.root.join("shelf");
        std::fs::create_dir(&shelf).unwrap();
        let digest = wheel(&shelf, "1.0").await;
        // The installer has the environment of the runner: the packages come from the shelf, and
        // the settings of pip on this machine stay out of the test.
        // SAFETY: no other test reads or writes these variables; only the installers that the
        // runner starts read them.
        unsafe {
            std::env::set_var("PIP_NO_INDEX", "1");
            std::env::set_var("PIP_FIND_LINKS", &shelf);
            std::env::set_var("PIP_CONFIG_FILE", server.root.join("no-settings.ini"));
        }
        // Two schedules of the tenant need packages: a list that the shelf has, by the second of
        // its two hashes (the first is of the file of another kind of runner), and one that it
        // does not have.
        let allowed = |name: &str| packages::Allowed { name: name.to_owned(), version: "1.0".to_owned(), hashes: vec![[0; 32], digest.0] };
        packages::replace(server.db(), server.tenant, vec![allowed("alyvix-test-extra"), allowed("alyvix-test-missing")]).await.unwrap();
        for name in ["alyvix-test-extra", "alyvix-test-missing"] {
            let (testcase_id, _) = crate::alpha::db::tests::testcase(server.db(), server.tenant, name).await;
            let requirements = Expr::value(Some(format!("{name}==1.0\n")));
            testcase_revisions::Entity::update_many().col_expr(testcase_revisions::Column::Requirements, requirements).filter(testcase_revisions::Column::TestcaseId.eq(testcase_id)).exec(server.db()).await.unwrap();
            let schedule = schedules::ActiveModel { tenant_id: ActiveValue::Set(server.tenant), testcase_id: ActiveValue::Set(testcase_id), interval_minutes: ActiveValue::Set(5), parameters: ActiveValue::Set(json!({})), ..Default::default() };
            schedule.insert(server.db()).await.unwrap();
        }
        let settings = server.runner("packaged", "first", 1).await;
        let (runner, shutdown) = start(settings.clone());

        // The first list is installed before the connection can take a run. The second one gives
        // a warning, and the connection still takes runs.
        server.free_slots(1).await;
        let installed = settings.state_dir.join("packages");
        assert_eq!(left_in(&installed), 1);
        let said = String::from_utf8_lossy(&logged.0.lock().unwrap()).into_owned();
        assert!(said.contains("The runner \"packaged\" could not install the Python packages alyvix-test-missing==1.0 (packages_unavailable)"), "{said}");

        let run = async |version: &str, hashes: &[Sha256Digest]| {
            let archive = testing::archive_requiring(testing::minimal(), &format!("alyvix-test-extra=={version}\n")).await;
            let package = serde_json::from_value(json!({"name": "alyvix-test-extra", "version": version, "hashes": hashes})).unwrap();
            let mut slot = server.take(server.tenant);
            let request = Request { packages: vec![package], ..request(archive, Duration::from_secs(300)) };
            let outcome = execute_on(slot.connection.take().unwrap(), request).await;
            drop(slot);
            server.free_slots(1).await;
            outcome
        };

        // A run of the first list finds it installed: the shelf does not have its package any more.
        let built = shelf.join("alyvix_test_extra-1.0-py3-none-any.whl");
        std::fs::rename(&built, server.root.join("away.whl")).unwrap();
        let executed = run("1.0", &[Sha256Digest([0; 32]), digest]).await.unwrap();
        assert_eq!((executed.finished.exit, executed.finished.error_code.as_deref()), (RunExit::Ok, None));
        std::fs::rename(server.root.join("away.whl"), &built).unwrap();
        assert_eq!(left_in(&installed), 1);
        let executed = server.execute(server.tenant, testing::archive(testing::minimal()).await, Duration::from_secs(120)).await.unwrap();
        assert_eq!((executed.finished.exit, executed.finished.error_code.as_deref()), (RunExit::Ok, None));
        server.free_slots(1).await;

        // The same package with only another hash in the allow list: the folder that is there is
        // not used, and the file is refused. A package that the index does not have. In both cases
        // the run does not start, and nothing is left of the installation.
        let failure = run("1.0", &[Sha256Digest([0; 32])]).await.unwrap_err();
        assert_eq!(failure.code(), "packages_hash_mismatch", "{failure:?}");
        let failure = run("3.0", &[digest]).await.unwrap_err();
        assert_eq!(failure.code(), "packages_unavailable", "{failure:?}");
        assert_eq!((left_in(&installed), left_in(&settings.work_dir)), (1, 0));

        shutdown.cancel();
        runner.await.unwrap().unwrap();
        server.stop().await;
    }

    /// The lines of the log, for a test that looks for a warning.
    #[derive(Clone, Default)]
    struct Logged(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Logged {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A runner that is enrolled and says hello, for a test that plays its part by hand.
    async fn by_hand(server: &Server, name: &str) -> (Reader, Writer) {
        let settings = server.runner(name, "first", 1).await;
        let identity = Runner::prepare(settings).await.unwrap().identity();
        let (mut reader, mut writer) = dial(&server.address, server.ca.certificate_pem(), Some(&identity)).await.unwrap();
        let hello = FromRunner::Hello { protocol_version: wire::PROTOCOL_VERSION, executable_version: "1".to_owned(), runtime_version: Some("1".to_owned()), platform: PLATFORM, capabilities: CAPABILITIES.map(str::to_owned).to_vec(), browser_sandbox: Some(false) };
        wire::send(&mut writer, &hello).await.unwrap();
        assert!(matches!(answer(&mut reader).await.unwrap(), FromOrchestrator::Welcome { slots: 1, .. }));
        (reader, writer)
    }

    async fn command(reader: &mut Reader) -> Value {
        serde_json::from_slice(&framing::read_message(reader).await.unwrap().unwrap()).unwrap()
    }

    async fn say(writer: &mut Writer, message: Value) {
        framing::write_message(writer, message.to_string().as_bytes()).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL and ALYVIX_TEST_RUNTIME_HOME"]
    async fn what_a_runner_sends_for_a_run_that_it_was_not_given_is_refused() {
        let server = Server::start().await;

        // A runner that was given no run sends the end of one and a report: at the next
        // heartbeat the orchestrator closes the connection, and nothing is stored.
        let (mut reader, mut writer) = by_hand(&server, "eager").await;
        server.free_slots(1).await;
        // What it said of the browser is stored, and the routes of the runners show it.
        let eager = by_id(server.db(), id_by_name(server.db(), "eager").await.unwrap().unwrap()).await.unwrap().unwrap();
        assert_eq!(serde_json::to_value(RunnerInfo::from(eager)).unwrap()["browser_sandbox"], json!(false));
        say(&mut writer, json!({"jsonrpc": "2.0", "method": RUNNER_ENDED, "params": {"timed_out": false, "report_bytes": 4}})).await;
        let _ = writer.write_all(b"fake").await;
        let _ = writer.flush().await;
        server.free_slots(0).await;
        assert!(matches!(wire::receive::<FromOrchestrator>(&mut reader).await, Ok(FromOrchestrator::Ping)));
        assert!(wire::receive::<FromOrchestrator>(&mut reader).await.is_err());

        // A runner that was given a run ends another one: the result is refused.
        let (mut reader, mut writer) = by_hand(&server, "liar").await;
        server.free_slots(1).await;
        let run = server.execute(server.tenant, b"archive".to_vec(), Duration::from_secs(30));
        let lie = async {
            let first = loop {
                match answer(&mut reader).await.unwrap() {
                    FromOrchestrator::Ping => wire::send(&mut writer, &FromRunner::Pong { renew: None }).await.unwrap(),
                    other => break other,
                }
            };
            assert!(matches!(first, FromOrchestrator::Start { archive_bytes: 7, .. }), "{first:?}");
            let mut archive = [0_u8; 7];
            reader.read_exact(&mut archive).await.unwrap();
            wire::send(&mut writer, &FromRunner::Started).await.unwrap();
            let initialize = command(&mut reader).await;
            say(&mut writer, json!({"jsonrpc": "2.0", "id": initialize["id"], "result": {"protocol_version": 1, "runtime_version": "1", "platform": "linux", "capabilities": []}})).await;
            let load = command(&mut reader).await;
            say(&mut writer, json!({"jsonrpc": "2.0", "id": load["id"], "result": {}})).await;
            let run = command(&mut reader).await;
            say(&mut writer, json!({"jsonrpc": "2.0", "id": run["id"], "result": {"run_id": "0198c0de-0000-7000-8000-000000000001"}})).await;
            let other = json!({"run_id": "0198c0de-0000-7000-8000-000000000002", "exit": "ok", "state": 0, "duration_us": 1});
            say(&mut writer, json!({"jsonrpc": "2.0", "method": "run.finished", "params": other})).await;
        };
        let (outcome, ()) = tokio::join!(run, lie);
        let failure = outcome.unwrap_err();
        assert_eq!(failure.code(), "report_invalid", "{failure:?}");
        assert_eq!(left_in(&server.root.join("spool")), 0);
        server.stop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL and ALYVIX_TEST_RUNTIME_HOME"]
    async fn a_caller_that_is_not_a_runner_gets_nothing() {
        let server = Server::start().await;
        let hello = FromRunner::Hello { protocol_version: wire::PROTOCOL_VERSION, executable_version: "1".to_owned(), runtime_version: None, platform: PLATFORM, capabilities: Vec::new(), browser_sandbox: None };

        // Without a certificate only an enrolment is read, and a token that runners.json does not
        // declare gets a refusal, also when the registry has its hash.
        declare(server.db(), NewRunner { name: "planted", tenant_id: server.tenant, location: "default", slots: 1, token_sha256: &token_sha256("guess") }).await.unwrap();
        let (mut reader, mut writer) = dial(&server.address, server.ca.certificate_pem(), None).await.unwrap();
        wire::send(&mut writer, &hello).await.unwrap();
        assert!(wire::receive::<FromOrchestrator>(&mut reader).await.is_err());
        let (mut reader, mut writer) = dial(&server.address, server.ca.certificate_pem(), None).await.unwrap();
        let (_, request_pem) = pki::runner_request().unwrap();
        wire::send(&mut writer, &FromRunner::Enrol { protocol_version: wire::PROTOCOL_VERSION, token: "guess".to_owned(), request_pem: request_pem.clone() }).await.unwrap();
        assert!(matches!(answer(&mut reader).await.unwrap(), FromOrchestrator::Refused { code, .. } if code == wire::ENROLMENT_WAITING));
        // Another version of the protocol is refused with words.
        let (mut reader, mut writer) = dial(&server.address, server.ca.certificate_pem(), None).await.unwrap();
        wire::send(&mut writer, &FromRunner::Enrol { protocol_version: 99, token: "guess".to_owned(), request_pem }).await.unwrap();
        assert!(matches!(answer(&mut reader).await.unwrap(), FromOrchestrator::Refused { code, .. } if code == "protocol_version"));

        // A certificate of another authority fails the handshake: no message gets through.
        let stranger = InternalCa::for_tests();
        let (key_pem, request_pem) = pki::runner_request().unwrap();
        let signed = stranger.sign_runner(&request_pem, 1).unwrap();
        let identity = Identity { certificate_pem: signed.certificate_pem, key_pem: key_pem.expose().to_owned(), not_after: i64::MAX };
        let refused = match dial(&server.address, server.ca.certificate_pem(), Some(&identity)).await {
            Err(_) => true,
            Ok((mut reader, mut writer)) => {
                let _ = wire::send(&mut writer, &hello).await;
                wire::receive::<FromOrchestrator>(&mut reader).await.is_err()
            }
        };
        assert!(refused);

        // A certificate of the right authority that no runner has is closed after the handshake,
        // and so is one that a row has which runners.json does not declare.
        let (key_pem, request_pem) = pki::runner_request().unwrap();
        let signed = server.ca.sign_runner(&request_pem, 1).unwrap();
        let identity = Identity { certificate_pem: signed.certificate_pem, key_pem: key_pem.expose().to_owned(), not_after: i64::MAX };
        let refused = async |identity: &Identity| {
            let (mut reader, mut writer) = dial(&server.address, server.ca.certificate_pem(), Some(identity)).await.unwrap();
            let _ = wire::send(&mut writer, &hello).await;
            wire::receive::<FromOrchestrator>(&mut reader).await.is_err()
        };
        assert!(refused(&identity).await);
        let planted = runners::Entity::update_many()
            .col_expr(runners::Column::CertificateSha256, Expr::value(fingerprint(&identity.certificate_pem)))
            .col_expr(runners::Column::CertificateExpiresAt, Expr::value(chrono::Utc::now() + chrono::Duration::days(1)))
            .filter(runners::Column::Name.eq("planted"));
        planted.exec(server.db()).await.unwrap();
        assert!(refused(&identity).await);

        // A runner without the runtime is known, and is no place for a run with a browser.
        let settings = server.runner("bare", "first", 1).await;
        let identity = Runner::prepare(settings).await.unwrap().identity();
        let (mut reader, mut writer) = dial(&server.address, server.ca.certificate_pem(), Some(&identity)).await.unwrap();
        wire::send(&mut writer, &hello).await.unwrap();
        assert!(matches!(answer(&mut reader).await.unwrap(), FromOrchestrator::Welcome { .. }));
        let needs_browser = server.pool.take(Need { tenant: server.tenant, capabilities: &["browser".to_owned()], location: None });
        assert_eq!(needs_browser.err().unwrap().code(), "capability_missing");
        // A second connection is one more than its only slot.
        let (mut second_reader, mut second_writer) = dial(&server.address, server.ca.certificate_pem(), Some(&identity)).await.unwrap();
        wire::send(&mut second_writer, &hello).await.unwrap();
        assert!(matches!(answer(&mut second_reader).await.unwrap(), FromOrchestrator::Refused { code, .. } if code == "too_many_connections"));
        // A row whose tenant was changed in the registry is refused, though runners.json declares
        // its name: the connection that is open ends at its next heartbeat.
        let others = tenant(server.db(), "others").await;
        let moved = runners::Entity::update_many().col_expr(runners::Column::TenantId, Expr::value(others)).filter(runners::Column::Name.eq("bare"));
        moved.exec(server.db()).await.unwrap();
        assert!(refused(&identity).await);
        assert!(matches!(wire::receive::<FromOrchestrator>(&mut reader).await, Ok(FromOrchestrator::Ping)));
        let _ = wire::send(&mut writer, &FromRunner::Pong { renew: None }).await;
        assert!(wire::receive::<FromOrchestrator>(&mut reader).await.is_err());
        server.free_slots(0).await;

        // The callers that were turned away are counted for one line of the log, and the count
        // starts again.
        let said = server.endpoint.refusals_summary().unwrap();
        assert!(said.starts_with("The runner endpoint turned away ") && !said.contains(" 0 callers"), "{said}");
        assert_eq!(server.endpoint.refusals_summary(), None);
        server.stop().await;
    }
}
