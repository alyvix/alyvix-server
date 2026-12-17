// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The web server's client of the orchestrator's internal endpoint.
//!
//! It trusts only the internal CA (`ca.crt`, writable only by admins), so a process that took the
//! orchestrator's port while it was stopped cannot receive the secrets the web server forwards.
//!
//! On Windows the orchestrator also asks for the proof of the account of the caller: a file that
//! only that account reads. The first answer names the file; the request goes again with it.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use reqwest::{Method, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use uuid::Uuid;

use crate::alpha::capabilities::Detected;
use crate::alpha::run_requests::RequestStatus;
use crate::alpha::runs::pool::Capacity;
use crate::alpha::scheduler::{Asked, RunNow, Status};
use crate::internal_api::{
    AgentsChanged, DatabasePassword, ErrorBody, Filenames, LicenseRequest, LicenseStatus, LicenseUpload,
    NatsCertificates, OtelCredentials, Presence, PresenceKind, Registration, SecretChanged, SecretNameQuery, SecretNames,
    PROOF_FILE_HEADER, PROOF_USER, SecretValue, TenantSecret, Version, is_proof_file_name, web,
};
use crate::pki;
use crate::platform::Paths;
use crate::secrets::SecretString;

const TIMEOUT: Duration = Duration::from_secs(120);

/// The orchestrator refused an operation (the message is safe to log, not to show).
#[derive(Debug, thiserror::Error)]
#[error("the orchestrator answered {status}: {code}")]
pub struct Refused {
    pub status: u16,
    pub code: String,
}

#[derive(Clone)]
pub struct OrchestratorClient {
    client: reqwest::Client,
    base: String,
    /// The proof of the account of this process, once the orchestrator asked for it.
    proof: Arc<Mutex<Option<SecretString>>>,
}

impl OrchestratorClient {
    pub fn new(ca_pem: &str, port: u16) -> Result<Self> {
        let client = reqwest::Client::builder()
            .tls_backend_preconfigured(pki::internal_client_config(ca_pem)?)
            .no_proxy()
            .timeout(TIMEOUT)
            .build()?;
        Ok(Self { client, base: format!("https://127.0.0.1:{port}"), proof: Arc::default() })
    }

    async fn ask<B: Serialize>(&self, method: Method, path: &str, body: Option<&B>) -> Result<reqwest::Response> {
        let mut request = self.client.request(method, format!("{}{path}", self.base));
        let proof = self.proof.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map(|proof| proof.expose().to_owned());
        if let Some(proof) = proof {
            request = request.basic_auth(PROOF_USER, Some(proof));
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        request.send().await.with_context(|| format!("cannot reach the orchestrator for {path}"))
    }

    /// Reads the proof of this account from the file that the orchestrator named.
    async fn read_proof(&self, name: &str) -> Result<()> {
        ensure!(is_proof_file_name(name), "the orchestrator named a proof file that is not the one of an account");
        let file = Paths::resolve()?.proof_dir().join(name);
        let text = tokio::fs::read_to_string(&file)
            .await
            .with_context(|| format!("cannot read {}, the proof that this account calls the orchestrator", file.display()))?;
        *self.proof.lock().unwrap_or_else(PoisonError::into_inner) = Some(SecretString::new(text.trim()));
        Ok(())
    }

    async fn call<T: DeserializeOwned, B: Serialize>(&self, method: Method, path: &str, body: Option<&B>) -> Result<T> {
        let mut response = self.ask(method.clone(), path, body).await?;
        let named = response.headers().get(PROOF_FILE_HEADER).and_then(|name| name.to_str().ok()).map(str::to_owned);
        if response.status() == StatusCode::UNAUTHORIZED
            && let Some(name) = named
        {
            self.read_proof(&name).await?;
            response = self.ask(method, path, body).await?;
        }
        let status = response.status();
        if !status.is_success() {
            let code = response.json::<ErrorBody>().await.map(|error| error.code).unwrap_or_default();
            return Err(anyhow!(Refused { status: status.as_u16(), code }));
        }
        response.json::<T>().await.with_context(|| format!("invalid answer of the orchestrator for {path}"))
    }

    async fn send<B: Serialize>(&self, method: Method, path: &str, body: Option<&B>) -> Result<()> {
        self.call::<Value, B>(method, path, body).await.map(|_| ())
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.call::<T, ()>(Method::GET, path, None).await
    }

    async fn delete(&self, path: &str) -> Result<()> {
        self.send::<()>(Method::DELETE, path, None).await
    }

    pub async fn register(&self) -> Result<Registration> {
        self.call::<Registration, ()>(Method::POST, web::REGISTER, None).await
    }

    pub async fn database_password(&self) -> Result<SecretString> {
        let answer: DatabasePassword = self.get(web::DATABASE_PASSWORD).await?;
        Ok(SecretString::new(answer.password))
    }

    pub async fn put_agent_password(&self, agent_id: i32, value: &str) -> Result<()> {
        let body = SecretValue { value: value.to_owned() };
        self.send(Method::PUT, &web::with_id(web::AGENT_PASSWORD, agent_id), Some(&body)).await
    }

    pub async fn delete_agent_password(&self, agent_id: i32) -> Result<()> {
        self.delete(&web::with_id(web::AGENT_PASSWORD, agent_id)).await
    }

    pub async fn put_generic_key(&self, value: &str) -> Result<()> {
        let body = SecretValue { value: value.to_owned() };
        self.send(Method::PUT, web::GENERIC_KEY, Some(&body)).await
    }

    pub async fn delete_generic_key(&self) -> Result<()> {
        self.delete(web::GENERIC_KEY).await
    }

    pub async fn put_otel_credentials(&self, channel_id: i32, credentials: &OtelCredentials) -> Result<()> {
        self.send(Method::PUT, &web::with_id(web::OTEL_CREDENTIALS, channel_id), Some(credentials)).await
    }

    pub async fn delete_otel_credentials(&self, channel_id: i32) -> Result<()> {
        self.delete(&web::with_id(web::OTEL_CREDENTIALS, channel_id)).await
    }

    pub async fn put_nats_certificates(&self, channel_id: i32, certificates: &NatsCertificates) -> Result<()> {
        self.send(Method::PUT, &web::with_id(web::NATS_CERTIFICATES, channel_id), Some(certificates)).await
    }

    pub async fn delete_nats_certificates(&self, channel_id: i32) -> Result<()> {
        self.delete(&web::with_id(web::NATS_CERTIFICATES, channel_id)).await
    }

    pub async fn presence(&self, kind: PresenceKind) -> Result<Presence> {
        let query = serde_urlencoded::to_string([("kind", kind)])?;
        self.get(&format!("{}?{query}", web::PRESENCE)).await
    }

    /// Tell the orchestrator that agents or tenants changed. A failure is only logged: the
    /// orchestrator reads the database again every few seconds anyway.
    pub async fn agents_changed(&self, control_changed: Option<i32>) {
        let body = AgentsChanged { control_changed };
        if let Err(err) = self.send(Method::POST, web::AGENTS_CHANGED, Some(&body)).await {
            tracing::error!("Unable to notify the orchestrator of a change: {err:#}");
        }
    }

    pub async fn retention_changed(&self) -> Result<()> {
        self.send::<()>(Method::POST, web::RETENTION_CHANGED, None).await
    }

    pub async fn delete_tenant_folder(&self, tenant_id: i32) -> Result<()> {
        self.delete(&web::with_id(web::TENANT_FOLDER, tenant_id)).await
    }

    pub async fn testcase_filenames(&self, tenant_id: i32) -> Result<Vec<String>> {
        let answer: Filenames = self.get(&web::with_id(web::TESTCASE_FILENAMES, tenant_id)).await?;
        Ok(answer.testcase_filenames)
    }

    pub async fn license_request(&self) -> Result<String> {
        let answer: LicenseRequest = self.get(web::LICENSE_REQUEST).await?;
        Ok(answer.license_request)
    }

    pub async fn license_status(&self) -> Result<LicenseStatus> {
        self.get(web::LICENSE_STATUS).await
    }

    /// `Ok(false)` when the orchestrator refused the license as invalid.
    pub async fn upload_license(&self, license: String) -> Result<bool> {
        let body = LicenseUpload { license };
        match self.send(Method::PUT, web::LICENSE, Some(&body)).await {
            Ok(()) => Ok(true),
            Err(err) if err.downcast_ref::<Refused>().is_some_and(|refused| refused.status == 400) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// What the orchestrator found about this machine at its start. Only while `alpha.enabled`
    /// is true: the orchestrator has no such route otherwise.
    pub async fn alpha_capabilities(&self) -> Result<Detected> {
        self.get(web::ALPHA_CAPABILITIES).await
    }

    /// The local slots and the connected runners. Only while `alpha.enabled` is true.
    pub async fn alpha_capacity(&self) -> Result<Capacity> {
        self.get(web::ALPHA_CAPACITY).await
    }

    /// The seats of the license and the runs that wait. Only while `alpha.enabled` is true.
    pub async fn alpha_scheduler(&self) -> Result<Status> {
        self.get(web::ALPHA_SCHEDULER).await
    }

    /// Puts one run of a test case in the queue of the scheduler. Only while `alpha.enabled` is
    /// true.
    pub async fn alpha_run_now(&self, ask: &RunNow) -> Result<Asked> {
        self.call(Method::POST, web::ALPHA_RUN_NOW, Some(ask)).await
    }

    /// Where a "run now" of a tenant is. `None`: the orchestrator does not know the request.
    /// Only while `alpha.enabled` is true.
    pub async fn alpha_run_request(&self, request_id: Uuid, tenant_id: i32) -> Result<Option<RequestStatus>> {
        let path = format!("{}?tenant_id={tenant_id}", web::with_id(web::ALPHA_RUN_REQUEST, request_id));
        match self.get(&path).await {
            Ok(status) => Ok(Some(status)),
            Err(error) if error.downcast_ref::<Refused>().is_some_and(|refused| refused.status == 404) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Closes the connections of a runner that was revoked or changed in the registry. Only while
    /// `alpha.enabled` is true.
    pub async fn disconnect_runner(&self, runner_id: i64) -> Result<()> {
        self.send::<()>(Method::POST, &web::with_id(web::ALPHA_RUNNER_DISCONNECT, runner_id), None).await
    }

    /// The names of the secrets of a tenant. Only while `alpha.enabled` is true.
    pub async fn tenant_secret_names(&self, tenant_id: i32) -> Result<Vec<String>> {
        let answer: SecretNames = self.get(&web::with_id(web::ALPHA_TENANT_SECRETS, tenant_id)).await?;
        Ok(answer.names)
    }

    /// Sets a secret of a tenant. `Ok(false)`: the tenant has as many secrets as it may have.
    /// Only while `alpha.enabled` is true.
    pub async fn put_tenant_secret(&self, tenant_id: i32, secret: &TenantSecret) -> Result<bool> {
        let answer: SecretChanged = self.call(Method::PUT, &web::with_id(web::ALPHA_TENANT_SECRETS, tenant_id), Some(secret)).await?;
        Ok(answer.changed)
    }

    /// Deletes a secret of a tenant. `Ok(false)`: the tenant has no secret with the name. Only
    /// while `alpha.enabled` is true.
    pub async fn delete_tenant_secret(&self, tenant_id: i32, name: &str) -> Result<bool> {
        let query = serde_urlencoded::to_string(SecretNameQuery { name: name.to_owned() })?;
        let path = format!("{}?{query}", web::with_id(web::ALPHA_TENANT_SECRETS, tenant_id));
        let answer: SecretChanged = self.call::<SecretChanged, ()>(Method::DELETE, &path, None).await?;
        Ok(answer.changed)
    }

    pub async fn version(&self) -> Option<String> {
        match self.get::<Version>(web::VERSION).await {
            Ok(version) => version.alyvix_core_version,
            Err(err) => {
                tracing::error!("Unable to ask the orchestrator for the Alyvix version: {err:#}");
                None
            }
        }
    }
}
