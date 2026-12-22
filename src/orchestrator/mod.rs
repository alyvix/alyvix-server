// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The Alyvix Orchestrator: LocalSystem on Windows, root on Linux.
//!
//! It holds every secret and every job: the desktop keeper and watcher, the agent monitors and
//! workers, the publication of the measures, the cleaner, the tenant folders, the license. It
//! listens only on `127.0.0.1:<orchestrator.port>`, for the web server and the agents.

mod endpoint;
pub mod permissions;
#[cfg(windows)]
mod proof;
mod upgrade;

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum_server::Handle;
use axum_server::tls_rustls::RustlsConfig;
use sea_orm::{DatabaseConnection, EntityTrait, QueryOrder};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::alpha::capabilities::{Detected, Host};
use crate::alpha::ingest;
use crate::alpha::runs::declared::Declarations;
use crate::alpha::runs::endpoint::{Endpoint, Places};
use crate::alpha::runs::pool::RunnerPool;
use crate::alpha::runs::remote;
use crate::alpha::runs::run::REPORT_MAX_BYTES;
use crate::alpha::scheduler::{self, Scheduler};
use crate::config::{self, Overrides, Settings};
use crate::db::bootstrap;
use crate::desktop::logon_task::ClientLaunch;
use crate::entities::{agents, nats_influx, open_telemetry, tenants};
use crate::integrations::agent::AgentClient;
use crate::integrations::nats::NatsPublisher;
use crate::integrations::otel::OtelExporter;
use crate::jobs::accounts::AccountCache;
use crate::jobs::desktop::{DesktopKeeper, spawn_watcher};
use crate::jobs::folders::TenantFolders;
use crate::jobs::{self, AgentSupervisor, SupervisorHandle, WorkerContext};
use crate::license::LicenseService;
use crate::logging;
use crate::pki::{self, InternalCa};
use crate::platform::identity::{self, AccountId};
use crate::platform::peer::{self, Peer};
use crate::platform::{self, Paths};
use crate::secrets::{Family, SecretStore, SecretString, Secrets};
use crate::services::cleaner::Cleaner;
use crate::services::publication::MeasuresPublisher;
use crate::version::SERVER_VERSION;

const LICENSE_INTERVAL: Duration = Duration::from_secs(600);
const CLEANER_INTERVAL: Duration = Duration::from_secs(1200);
const FOLDER_SYNC_INTERVAL: Duration = Duration::from_secs(600);
const GRACEFUL_SHUTDOWN: Duration = Duration::from_secs(10);
/// How often the scheduler of the new test cases looks for the schedules that are due.
const SCHEDULER_TICK: Duration = Duration::from_secs(5);

/// Everything the internal endpoint and the jobs share.
pub struct Orchestrator {
    pub settings: Settings,
    pub db: DatabaseConnection,
    pub database_password: SecretString,
    pub secrets: Secrets,
    pub ca: Arc<InternalCa>,
    pub port: u16,
    own_image: PathBuf,
    own_hash: String,
    web_account: Option<AccountId>,
    /// Web server processes (PID, start time) whose executable was hashed and found identical.
    verified_web: std::sync::Mutex<HashSet<(u32, u64)>>,
    /// One turn per agent to send its measures, by the id of the agent.
    uploads: std::sync::Mutex<HashMap<i32, Arc<tokio::sync::Semaphore>>>,
    /// What a caller shows besides being the account that the system names.
    #[cfg(windows)]
    proofs: proof::Proofs,
    pub accounts: Arc<AccountCache>,
    pub folders: Arc<TenantFolders>,
    pub license: Arc<LicenseService>,
    pub supervisor: SupervisorHandle,
    pub cleaner: Arc<Cleaner>,
    pub publisher: MeasuresPublisher,
    pub nats: Arc<NatsPublisher>,
    pub otel: Arc<OtelExporter>,
    /// What this machine can do for the new test cases; `None` while `alpha.enabled` is false.
    pub alpha: Option<Detected>,
    /// The runner endpoint; `None` while `alpha.runner.listen` is empty.
    pub runner_endpoint: Option<Arc<Endpoint>>,
    /// The scheduler of the new test cases; `None` while `alpha.enabled` is false.
    pub scheduler: Option<Arc<Scheduler>>,
    /// Wakes the folder sync (and the orphan cleanup) after a change.
    sync: Arc<Notify>,
}

/// Same file on Windows (case-insensitive, without the `\\?\` prefix) or Linux (exact).
fn same_executable(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let normal = |path: &Path| path.to_string_lossy().trim_start_matches(r"\\?\").to_lowercase();
        normal(a) == normal(b)
    }
    #[cfg(unix)]
    {
        a == b
    }
}

impl Orchestrator {
    async fn peer_of(&self, client: SocketAddr) -> Result<Peer> {
        let (client_port, server_port) = (client.port(), self.port);
        tokio::task::spawn_blocking(move || peer::connection_owner(client_port, server_port)).await?
    }

    /// The web server is its service account (or an elevated administrator for a manual run)
    /// running this very executable, unchanged.
    async fn check_web_caller(&self, peer: &Peer) -> Result<(), String> {
        let account_allowed = peer.is_admin || self.web_account.as_ref() == Some(&peer.account);
        if !account_allowed {
            return Err("the account is neither the web server account nor an administrator".to_owned());
        }
        if !same_executable(&peer.image, &self.own_image) {
            return Err(format!("it runs {}, not {}", peer.image.display(), self.own_image.display()));
        }
        let key = (peer.pid, peer.started);
        if self.verified_web.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&key) {
            return Ok(());
        }
        let file = peer::executable_to_hash(peer);
        let hash = tokio::task::spawn_blocking(move || identity::file_sha256(&file))
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| format!("its executable cannot be read: {err:#}"))?;
        if hash != self.own_hash {
            return Err("its executable is not the same file as the orchestrator's".to_owned());
        }
        self.verified_web.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key);
        Ok(())
    }

    /// The agent whose OS account owns the socket.
    async fn agent_of(&self, peer: &Peer) -> Result<agents::Model, String> {
        let rows = agents::Entity::find()
            .order_by_asc(agents::Column::Id)
            .all(&self.db)
            .await
            .map_err(|err| format!("database error: {err}"))?;
        let mut found = Vec::new();
        for row in rows {
            if self.accounts.resolve(&row.domain, &row.username).await.as_ref() == Some(&peer.account) {
                found.push(row);
            }
        }
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => Err("the account is not the account of an agent".to_owned()),
            _ => Err("the account belongs to more than one agent".to_owned()),
        }
    }

    /// An agent or a tenant changed (web server notification).
    fn agents_changed(&self, control_changed: Option<i32>) {
        self.accounts.clear();
        self.supervisor.wake();
        if let Some(agent_id) = control_changed {
            self.supervisor.notify_control(agent_id);
        }
        self.sync.notify_one();
    }

    /// Delete the secrets whose database row no longer exists.
    async fn remove_orphan_secrets(&self) -> Result<()> {
        let agent_ids = agents::Entity::find().all(&self.db).await?.into_iter().map(|row| row.id).collect();
        let tenant_ids = tenants::Entity::find().all(&self.db).await?.into_iter().map(|row| row.id).collect();
        let otel_ids = open_telemetry::Entity::find().all(&self.db).await?.into_iter().map(|row| row.id).collect();
        let nats_ids = nats_influx::Entity::find().all(&self.db).await?.into_iter().map(|row| row.id).collect();
        for (family, existing) in [
            (Family::Agents, agent_ids),
            (Family::Tenants, tenant_ids),
            (Family::Otel, otel_ids),
            (Family::Nats, nats_ids),
        ] {
            let removed = self.secrets.remove_orphans(family, existing).await?;
            if !removed.is_empty() {
                tracing::info!("Deleted the secrets of deleted rows: {family:?} {removed:?}");
            }
        }
        Ok(())
    }
}

/// The settings of the orchestrator, after the clear database password became
/// `encrypted_password`, or after its password file was encrypted (Windows) and found closed to
/// other users.
fn prepare_store(paths: &Paths, overrides: &Overrides) -> Result<(Settings, SecretStore, Option<AccountId>)> {
    permissions::create_folders(paths)?;
    let store = SecretStore::open(&paths.secrets_dir(), true)?;
    if config::encrypt_database_password(&paths.config_file(), &store)? {
        tracing::info!("The database password of config.json is now encrypted");
    }
    let web_account = identity::web_server_account().ok();
    if web_account.is_none() {
        tracing::warn!("The web server account does not exist: only administrators can run the web server");
    }
    match permissions::ensure_web_certificate(paths) {
        Ok(true) => tracing::info!("Created a self-signed certificate for the web server"),
        Ok(false) => {}
        Err(err) => tracing::error!("Unable to create the web server certificate: {err:#}"),
    }
    let problems = permissions::apply_all(paths, web_account.as_ref());
    for problem in &problems {
        tracing::error!(class_name = "Permissions", "Unable to protect {problem}");
    }
    // From now on only the data folders themselves are checked before a start: what they hold
    // was checked by `refuse_foreign_items` before this start, and they are closed now.
    #[cfg(windows)]
    if problems.is_empty()
        && !platform::data_folder_closed()
        && let Err(err) = platform::mark_data_folder_closed()
    {
        tracing::warn!("Unable to note in the registry that the data folder is closed; it is checked again at the next start: {err:#}");
    }
    let settings = Settings::load(paths, overrides)?;
    #[cfg(windows)]
    if let Err(err) = crate::setup::write_installer_values(&settings) {
        tracing::warn!("Unable to leave the values of the configuration for the installer in the registry: {err:#}");
    }
    if let Some(file) = &settings.server.database.password_file {
        if config::encrypt_password_file(file)? {
            tracing::info!("The database password file is now encrypted");
        }
        // Also when the file was encrypted before: who wrote it chose its permissions.
        permissions::protect_password_file(file)?;
    }
    for problem in permissions::shared_code_problems(paths, settings.python_home()) {
        tracing::error!(class_name = "Permissions", "{problem}");
    }
    Ok((settings, store, web_account))
}

pub async fn run(overrides: Overrides, on_ready: Option<Box<dyn FnOnce() + Send>>, shutdown: CancellationToken) -> Result<()> {
    let paths = tokio::task::spawn_blocking(Paths::resolve).await??;
    let first = {
        let (paths, overrides) = (paths.clone(), overrides.clone());
        tokio::task::spawn_blocking(move || Settings::load(&paths, &overrides)).await??
    };
    let log = logging::init(first.log_level(), first.server.access_log, paths.orchestrator_log_dir());
    if !identity::current_process_is_admin() {
        bail!("the Alyvix Orchestrator needs LocalSystem / root: start it as a service, or from an elevated prompt (sudo)");
    }
    #[cfg(windows)]
    {
        let paths = paths.clone();
        tokio::task::spawn_blocking(move || permissions::refuse_foreign_items(&paths)).await??;
    }
    {
        let paths = paths.clone();
        if let Err(err) = tokio::task::spawn_blocking(move || platform::ensure_server_id(&paths)).await? {
            tracing::error!("Unable to create the server id: {err:#}");
        }
    }
    let (settings, store, web_account) = {
        let (paths, overrides) = (paths.clone(), overrides.clone());
        tokio::task::spawn_blocking(move || prepare_store(&paths, &overrides)).await??
    };
    let database_password = config::database_password(&settings.server.database, &store)?;
    let (store, ca) = {
        let ca_file = paths.internal_ca_file();
        tokio::task::spawn_blocking(move || InternalCa::load_or_create(&store, &ca_file).map(|ca| (store, ca))).await??
    };
    let secrets = Secrets::new(store);

    let db = bootstrap::open(&settings.server.database, &database_password).await?;
    log.attach_database(db.clone()).await;
    bootstrap::migrate_before_secrets_move(&db).await?;
    upgrade::move_secrets(&db, &secrets, &paths).await?;
    bootstrap::run_migrations(&db).await?;
    let bound = upgrade::bind_otel_endpoints(&db, &secrets).await?;
    if bound > 0 {
        tracing::info!("{bound} OpenTelemetry channel(s) bound to the endpoint that they have now");
    }
    if settings.alpha.enabled {
        crate::alpha::db::migrate(&db).await.context("upgrade the schema of the new test cases")?;
    }
    {
        let paths = paths.clone();
        tokio::task::spawn_blocking(move || upgrade::remove_old_certificate_files(&paths)).await??;
    }
    bootstrap::sync_service_version(&db).await?;

    let own_image = std::env::current_exe().context("resolve the path of the executable")?;
    let own_hash = {
        let image = own_image.clone();
        tokio::task::spawn_blocking(move || identity::file_sha256(&image)).await??
    };

    let license = Arc::new(LicenseService::new(&paths));
    if let Err(err) = license.ensure_local_keys().await {
        tracing::error!("Unable to create the local license keys: {err:#}");
    }
    license.reload().await;

    let nats = Arc::new(NatsPublisher::new(secrets.clone()));
    let otel = Arc::new(OtelExporter::new());
    let publisher = MeasuresPublisher::new(db.clone(), secrets.clone(), Arc::clone(&nats), Arc::clone(&otel));
    let cleaner = Arc::new(Cleaner::new(db.clone(), vec![paths.orchestrator_log_dir(), paths.webserver_log_dir()], settings.alpha.enabled, settings.server.tenant_storage_quota_mb));
    let folders = Arc::new(TenantFolders::new(settings.testcase_path()));
    let orchestrator_identity = ca.issue_client(pki::ORCHESTRATOR_NAME)?;
    let server_leaf = ca.issue_server()?;
    let ca = Arc::new(ca);
    let port = settings.orchestrator.port;
    // With the switch on, a container keeps no desktops: nobody could connect to them.
    let (alpha, desktop_jobs) = if settings.alpha.enabled {
        let host = Host::probe(&settings.alpha).await?;
        let detected = Detected::of(&host);
        // Not a log event: an administrator reads it at every start, whatever the log level.
        for line in detected.report() {
            eprintln!("{line}");
        }
        (Some(detected), !host.in_container)
    } else {
        (None, true)
    };
    // The places that execute the runs: the runners, from their first connection.
    let places: Places = RunnerPool::default();
    // The runner endpoint: the only listener of the orchestrator that other machines reach.
    let runner_listen = &settings.alpha.runner.listen;
    let runner_endpoint = if settings.alpha.enabled && !runner_listen.is_empty() {
        let listener = tokio::net::TcpListener::bind(runner_listen)
            .await
            .with_context(|| format!("listen for runners on {runner_listen} (alpha.runner.listen)"))?;
        let spool = paths.state_dir.join("alpha").join("spool");
        {
            let spool = spool.clone();
            tokio::task::spawn_blocking(move || {
                std::fs::create_dir_all(&spool).with_context(|| format!("create {}", spool.display()))?;
                platform::acl::private(&spool)?;
                // What a runner was sending when the server stopped.
                remote::remove_partial_reports(&spool).with_context(|| format!("clean {}", spool.display()))
            })
            .await??;
        }
        let endpoint = Endpoint::new(db.clone(), Arc::clone(&ca), places.clone(), spool, REPORT_MAX_BYTES);
        // The runners of runners.json are read before the first runner is taken, and then again
        // by a job of their own.
        let mut declarations = Declarations::new(paths.runners_file(), db.clone(), Arc::clone(&endpoint));
        declarations.pass().await;
        tokio::spawn(declarations.run(shutdown.clone()));
        let tls = Arc::new(pki::runner_endpoint_config(&server_leaf, &ca)?);
        tracing::info!("Listening for runners on {runner_listen}");
        tokio::spawn(Arc::clone(&endpoint).serve(listener, tls, shutdown.clone()));
        Some(endpoint)
    } else {
        None
    };
    // The scheduler of the new test cases, and the job that stores the runs that leave it.
    let (scheduler, alpha_tasks) = if settings.alpha.enabled {
        let server = {
            let paths = paths.clone();
            let read = move || -> Result<ingest::Server> { Ok(ingest::Server { id: platform::read_server_id(&paths)?, hostname: platform::hostname()? }) };
            tokio::task::spawn_blocking(read).await?.context("read the server id and the host name, which every stored run names")?
        };
        let licensed_sessions = {
            let license = Arc::clone(&license);
            Box::new(move || license.state().licensed_sessions())
        };
        let run_settings = scheduler::Settings {
            tick: SCHEDULER_TICK,
            time_limit: Duration::from_secs(u64::from(settings.alpha.run_time_limit_minutes.max(1)) * 60),
            // Until a tenant can choose in its settings.
            store_screenshots: true,
        };
        let (scheduler, ended) = Scheduler::new(db.clone(), secrets.clone(), places, licensed_sessions, run_settings);
        let tasks = vec![tokio::spawn(Arc::clone(&scheduler).run(shutdown.clone())), tokio::spawn(ingest::run(db.clone(), server, settings.server.tenant_storage_quota_mb, publisher.clone(), ended, shutdown.clone()))];
        (Some(scheduler), tasks)
    } else {
        (None, Vec::new())
    };

    #[cfg(windows)]
    let proofs = {
        let dir = paths.proof_dir();
        tokio::task::spawn_blocking(move || proof::Proofs::open(dir)).await??
    };
    let state = Arc::new(Orchestrator {
        db: db.clone(),
        database_password,
        secrets: secrets.clone(),
        ca,
        port,
        own_image,
        own_hash,
        web_account,
        verified_web: std::sync::Mutex::default(),
        uploads: std::sync::Mutex::default(),
        #[cfg(windows)]
        proofs,
        accounts: Arc::new(AccountCache::new(settings.agents.allow_administrators)),
        folders: Arc::clone(&folders),
        license: Arc::clone(&license),
        supervisor: SupervisorHandle::new(),
        cleaner: Arc::clone(&cleaner),
        publisher: publisher.clone(),
        nats: Arc::clone(&nats),
        otel: Arc::clone(&otel),
        alpha,
        runner_endpoint,
        scheduler,
        sync: Arc::new(Notify::new()),
        settings,
    });
    if let Err(err) = state.remove_orphan_secrets().await {
        tracing::error!("Unable to delete the orphan secrets: {err:#}");
    }

    // Desktop jobs: the watcher, and the keeper with its logon tasks.
    let mut desktop_tasks = Vec::new();
    let view = desktop_jobs.then(|| {
        let (view, watcher) = spawn_watcher(shutdown.clone());
        let keeper = DesktopKeeper::new(
            db.clone(),
            secrets.clone(),
            Arc::clone(&state.accounts),
            Arc::clone(&license),
            state.settings.agents.clone(),
            ClientLaunch {
                python_home: state.settings.python_home().to_owned(),
                script: paths.client_script(),
                orchestrator_port: port,
                ca_certificate: paths.internal_ca_file(),
                log_level: state.settings.server.log_level.to_lowercase(),
            },
            view.clone(),
        );
        desktop_tasks.extend([watcher, tokio::spawn(keeper.run(shutdown.clone()))]);
        view
    });

    let supervisor_task = tokio::spawn(
        AgentSupervisor::new(
            state.supervisor.clone(),
            WorkerContext { db: db.clone(), secrets: secrets.clone(), folders: Arc::clone(&folders), accounts: Arc::clone(&state.accounts) },
            AgentClient::new(orchestrator_identity, state.settings.agent_timeout()),
            Arc::clone(&license),
            view,
        )
        .run(shutdown.clone()),
    );
    let folder_task = tokio::spawn({
        let state = Arc::clone(&state);
        let shutdown = shutdown.clone();
        async move {
            loop {
                if let Err(err) = state.folders.sync(&state.db, &state.accounts).await {
                    tracing::error!(class_name = "TenantFolders", "Tenant folder sync failed: {err:#}");
                }
                if let Err(err) = state.remove_orphan_secrets().await {
                    tracing::error!("Unable to delete the orphan secrets: {err:#}");
                }
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = state.sync.notified() => {}
                    () = tokio::time::sleep(FOLDER_SYNC_INTERVAL) => {}
                }
            }
        }
    });
    let license_job = {
        let license = Arc::clone(&license);
        // Re-read the file too: `--import-license` writes it while the orchestrator runs.
        jobs::spawn_periodic("LicenseReload", LICENSE_INTERVAL, move || {
            let license = Arc::clone(&license);
            async move {
                license.reload().await;
                Ok(())
            }
        })
    };
    let cleaner_job = {
        let cleaner = Arc::clone(&cleaner);
        jobs::spawn_periodic("Cleaner", CLEANER_INTERVAL, move || {
            let cleaner = Arc::clone(&cleaner);
            async move { cleaner.clean(false).await }
        })
    };

    // The internal endpoint: loopback only, certificate of the internal CA.
    let tls = RustlsConfig::from_config(Arc::new(pki::server_config(&server_leaf)?));
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let handle = Handle::new();
    tokio::spawn({
        let handle = handle.clone();
        let shutdown = shutdown.clone();
        async move {
            shutdown.cancelled().await;
            tracing::debug!("Alyvix Orchestrator is stopping");
            handle.graceful_shutdown(Some(GRACEFUL_SHUTDOWN));
        }
    });
    if let Some(on_ready) = on_ready {
        let handle = handle.clone();
        tokio::spawn(async move {
            if handle.listening().await.is_some() {
                on_ready();
            }
        });
    }
    tracing::info!("Alyvix Orchestrator {SERVER_VERSION} listening on {address}");
    let served = axum_server::bind_rustls(address, tls)
        .handle(handle)
        .serve(endpoint::router(Arc::clone(&state)).into_make_service_with_connect_info::<SocketAddr>())
        .await
        .with_context(|| format!("serve the internal endpoint on {address}"));

    shutdown.cancel();
    for job in [license_job, cleaner_job, folder_task] {
        job.abort();
        let _ = job.await;
    }
    if let Err(err) = supervisor_task.await {
        tracing::error!("The agent supervisor stopped abnormally: {err}");
    }
    for task in desktop_tasks {
        if let Err(err) = task.await {
            tracing::error!("A desktop job stopped abnormally: {err}");
        }
    }
    // The run that is being stored now is stored whole before the database closes.
    for task in alpha_tasks {
        if let Err(err) = task.await {
            tracing::error!("A job of the new test cases stopped abnormally: {err}");
        }
    }
    publisher.drain().await;
    nats.close_all().await;
    otel.close_all().await;
    tracing::debug!("Alyvix Orchestrator stopped");
    log.detach_database().await;
    served
}
