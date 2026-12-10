// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The Alyvix Web Server: `NT SERVICE\AlyvixWebServer` on Windows,
//! `alyvix-web` on Linux, never an administrator account as a service.
//!
//! It serves only the public API. It reads no secret file: the orchestrator gives it the database
//! password and the client certificate for the calls to the agents, after checking its account
//! and its executable; every other secret it receives through the API it forwards to the
//! orchestrator and forgets.

pub mod orchestrator;

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum_server::Handle;
use axum_server::tls_rustls::RustlsConfig;
use sea_orm::DatabaseConnection;
use tokio_util::sync::CancellationToken;

use crate::auth::issuer::Issuer;
use crate::auth::{JwtVerifier, RoleMapping};
use crate::config::{Overrides, Settings};
use crate::db::{self, bootstrap};
use crate::integrations::agent::AgentClient;
use crate::pki::Leaf;
use crate::platform::{self, Paths};
use crate::secrets::SecretString;
use crate::state::{AppContext, AppState};
use crate::version::SERVER_VERSION;
use crate::{alpha, api, logging};
use orchestrator::OrchestratorClient;

const GRACEFUL_SHUTDOWN: Duration = Duration::from_secs(10);
const CERT_FILE: &str = "cert.crt";
const KEY_FILE: &str = "cert.key";

/// The CA-signed web server certificate, or the self-signed one when it is missing.
fn tls_files(paths: &Paths) -> Result<(PathBuf, PathBuf)> {
    let ca_dir = paths.cert_webserver_ca_dir();
    let selfsigned_dir = paths.cert_webserver_selfsigned_dir();
    [&ca_dir, &selfsigned_dir]
        .into_iter()
        .map(|dir| (dir.join(CERT_FILE), dir.join(KEY_FILE)))
        .find(|(cert, key)| cert.is_file() && key.is_file())
        .with_context(|| {
            format!(
                "{CERT_FILE} and {KEY_FILE} not found in {} (CA-signed) nor {} (self-signed): start the Alyvix \
                 Orchestrator once, it creates the self-signed one",
                ca_dir.display(),
                selfsigned_dir.display()
            )
        })
}

/// 1, 4, 9, 16, 25, 30, 30... seconds.
fn backoff(attempt: u32) -> Duration {
    Duration::from_secs((u64::from(attempt) + 1).pow(2).min(30))
}

/// Run `step` until it succeeds, waiting longer after each failure; `None` when stopped.
async fn retry<T, F, Fut>(what: &str, shutdown: &CancellationToken, mut step: F) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut attempt = 0;
    loop {
        match step().await {
            Ok(value) => return Some(value),
            Err(err) => tracing::error!(class_name = "WebServer", "{what} failed, retrying: {err:#}"),
        }
        tokio::select! {
            () = shutdown.cancelled() => return None,
            () = tokio::time::sleep(backoff(attempt)) => {}
        }
        attempt += 1;
    }
}

/// Connect to the database and wait until the orchestrator brought the schema up to date.
async fn open_database(settings: &Settings, password: &SecretString) -> Result<DatabaseConnection> {
    let config = &settings.server.database;
    let db = db::connect(config, password, &config.name, config.pool_size).await?;
    if !bootstrap::schema_is_current(&db).await? {
        bail!("the database schema is not up to date yet: waiting for the Alyvix Orchestrator");
    }
    if settings.alpha.enabled && !alpha::db::schema_is_current(&db).await? {
        bail!("the schema of the new test cases is not up to date yet: waiting for the Alyvix Orchestrator");
    }
    Ok(db)
}

pub async fn run(overrides: Overrides, on_ready: Option<Box<dyn FnOnce() + Send>>, shutdown: CancellationToken) -> Result<()> {
    let paths = tokio::task::spawn_blocking(Paths::resolve).await??;
    let settings = {
        let (paths, overrides) = (paths.clone(), overrides.clone());
        tokio::task::spawn_blocking(move || Settings::load(&paths, &overrides)).await??
    };
    let log = logging::init(settings.log_level(), settings.server.access_log, paths.webserver_log_dir());
    if settings.server.database.password.is_some() {
        let message = "the database password in config.json is not encrypted yet: start the Alyvix Orchestrator first";
        tracing::error!(class_name = "WebServer", "{message}");
        bail!(message);
    }

    let ca_pem = tokio::fs::read_to_string(paths.internal_ca_file())
        .await
        .with_context(|| format!("read the internal CA certificate {}", paths.internal_ca_file().display()))?;
    let orchestrator = OrchestratorClient::new(&ca_pem, settings.orchestrator.port)?;
    let Some(registration) = retry("Registration with the Alyvix Orchestrator", &shutdown, || orchestrator.register()).await else {
        return Ok(());
    };
    let Some(password) = retry("Reading the database password", &shutdown, || orchestrator.database_password()).await else {
        return Ok(());
    };
    let Some(db) = retry("Opening the database", &shutdown, || open_database(&settings, &password)).await else {
        return Ok(());
    };
    drop(password);
    log.attach_database(db.clone()).await;

    let (jwt, role_mapping) = {
        let (key_file, mapping_file) = (paths.jwt_public_key_file(), paths.mapping_file());
        tokio::task::spawn_blocking(move || (JwtVerifier::load(&key_file), RoleMapping::load(&mapping_file))).await?
    };
    let (cert_file, key_file) = {
        let paths = paths.clone();
        tokio::task::spawn_blocking(move || tls_files(&paths)).await??
    };
    let tls = RustlsConfig::from_pem_file(&cert_file, &key_file)
        .await
        .with_context(|| format!("load {}", cert_file.display()))?;
    let identity = Leaf { certificate_pem: registration.certificate_pem, key_pem: SecretString::new(registration.key_pem) };
    // The orchestrator made the id before it let the web server register.
    let server_id = if settings.alpha.enabled {
        let paths = paths.clone();
        match tokio::task::spawn_blocking(move || platform::read_server_id(&paths)).await? {
            Ok(id) => Some(id),
            Err(err) => {
                tracing::error!(class_name = "WebServer", "The server id cannot be read, so no report can be uploaded: {err:#}");
                None
            }
        }
    } else {
        None
    };
    let identity_provider = settings.alpha.identity_provider.as_ref().filter(|_| settings.alpha.enabled).and_then(|config| match Issuer::new(config) {
        Ok(issuer) => Some(issuer),
        Err(err) => {
            tracing::error!(class_name = "WebServer", "The identity provider of config.json is not used: {err:#}");
            None
        }
    });
    let port = settings.server.port;
    let state = AppState::new(AppContext {
        agents: AgentClient::new(identity, settings.agent_timeout()),
        settings,
        paths,
        db,
        jwt,
        role_mapping: role_mapping.map(Arc::new),
        orchestrator,
        server_id,
        identity_provider,
    });

    let address = SocketAddr::from((Ipv4Addr::UNSPECIFIED, port));
    let handle = Handle::new();
    tokio::spawn({
        let handle = handle.clone();
        let shutdown = shutdown.clone();
        async move {
            shutdown.cancelled().await;
            tracing::debug!("Alyvix Web Server is stopping");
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
    tracing::info!("Alyvix Web Server {SERVER_VERSION} listening on port {port} (certificate {})", cert_file.display());
    let served = axum_server::bind_rustls(address, tls)
        .handle(handle)
        .serve(api::app(state).into_make_service_with_connect_info::<SocketAddr>())
        .await
        .with_context(|| format!("serve on port {port}"));
    tracing::debug!("Alyvix Web Server stopped");
    log.detach_database().await;
    served
}
