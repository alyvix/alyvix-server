// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The orchestrator's internal HTTPS endpoint on 127.0.0.1.
//!
//! The caller is never asked who it is: for every request the OS says which process owns the
//! client socket. `/web/v1` answers only the web server (its service account, or an elevated
//! administrator, running this very executable); `/agent/v1` answers only the OS account of an
//! agent, and every answer is limited to that agent and its tenant. Every refusal is logged.
//! On Windows the caller also shows the proof of that account (`proof.rs`).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Extension, Json, Router};
use serde_json::Value;
use uuid::Uuid;

use super::Orchestrator;
use crate::alpha::capabilities::Detected;
use crate::alpha::run_requests::RequestStatus;
use crate::alpha::runs::pool::Capacity;
use crate::alpha::scheduler::{Asked, RunNow, Status};
use crate::alpha::tenant_secrets;
use crate::entities::agents;
use crate::integrations::core_version;
#[cfg(windows)]
use crate::internal_api::PROOF_FILE_HEADER;
use crate::internal_api::{
    AGENT_BODY_LIMIT, AgentsChanged, DatabasePassword, ErrorBody, Filenames, Handshake, LicenseRequest, LicenseStatus,
    LicenseUpload, NatsCertificates, OtelCredentials, Presence, PresenceKind, PresenceQuery, Registration, RunRequestQuery,
    SecretChanged, SecretNameQuery, SecretNames, SecretValue, TenantSecret, Version, WEB_BODY_LIMIT, agent, web,
};
use crate::platform::identity;
use crate::platform::peer::Peer;
use crate::repositories;
use crate::schemas::admin::{LogCreate, PerformancesPayload};
use crate::schemas::common::iso_datetime;
use crate::secrets::{Family, KeyOwner, SecretKey, SecretString};
use crate::services::{admin, measures};

type Shared = Arc<Orchestrator>;

/// An answer that is not a success. Internal details are logged, never sent.
pub enum Refusal {
    Forbidden(String),
    BadRequest(&'static str),
    Conflict(&'static str),
    NotFound,
    Internal(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for Refusal {
    fn from(err: E) -> Self {
        Self::Internal(err.into())
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            Self::Forbidden(reason) => {
                tracing::debug!("Forbidden: {reason}");
                (StatusCode::FORBIDDEN, "forbidden", "this process may not use this operation".to_owned())
            }
            Self::BadRequest(message) => (StatusCode::BAD_REQUEST, "bad-request", message.to_owned()),
            Self::Conflict(message) => (StatusCode::CONFLICT, "conflict", message.to_owned()),
            Self::NotFound => (StatusCode::NOT_FOUND, "not-found", "not found".to_owned()),
            Self::Internal(err) => {
                tracing::error!(class_name = "OrchestratorEndpoint", "Internal request failed: {err:#}");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal", "the orchestrator could not complete the operation".to_owned())
            }
        };
        (status, Json(ErrorBody { code: code.to_owned(), message })).into_response()
    }
}

type Answer<T> = Result<Json<T>, Refusal>;

/// The agent that sent the request, as resolved from the socket owner.
#[derive(Clone)]
pub struct AgentCaller {
    pub agent: agents::Model,
    pub peer: Peer,
}

fn describe(peer: &Peer) -> String {
    format!(
        "account {} ({}), process {} ({})",
        identity::account_name(&peer.account),
        peer.account,
        peer.pid,
        peer.image.display()
    )
}

pub fn router(state: Shared) -> Router {
    let mut web = Router::new()
        .route(web::REGISTER, post(register))
        .route(web::DATABASE_PASSWORD, get(database_password))
        .route(web::AGENT_PASSWORD, put(put_agent_password).delete(delete_agent_password))
        .route(web::GENERIC_KEY, put(put_generic_key).delete(delete_generic_key))
        .route(web::TENANT_KEY, put(put_tenant_key).delete(delete_tenant_key))
        .route(web::OTEL_CREDENTIALS, put(put_otel).delete(delete_otel))
        .route(web::NATS_CERTIFICATES, put(put_nats).delete(delete_nats))
        .route(web::PRESENCE, get(presence))
        .route(web::AGENTS_CHANGED, post(agents_changed))
        .route(web::RETENTION_CHANGED, post(retention_changed))
        .route(web::TENANT_FOLDER, delete(delete_folder))
        .route(web::TESTCASE_FILENAMES, get(testcase_filenames))
        .route(web::LICENSE_REQUEST, get(license_request))
        .route(web::LICENSE_STATUS, get(license_status))
        .route(web::LICENSE, put(upload_license))
        .route(web::VERSION, get(version));
    if state.alpha.is_some() {
        web = web
            .route(web::ALPHA_CAPABILITIES, get(alpha_capabilities))
            .route(web::ALPHA_CAPACITY, get(alpha_capacity))
            .route(web::ALPHA_SCHEDULER, get(alpha_scheduler))
            .route(web::ALPHA_RUN_NOW, post(alpha_run_now))
            .route(web::ALPHA_RUN_REQUEST, get(alpha_run_request))
            .route(web::ALPHA_RUNNER_DISCONNECT, post(disconnect_runner))
            .route(web::ALPHA_TENANT_SECRETS, get(tenant_secret_names).put(put_tenant_secret).delete(delete_tenant_secret));
    }
    let web = web
        .layer(DefaultBodyLimit::max(WEB_BODY_LIMIT))
        .layer(axum::middleware::from_fn_with_state(Arc::clone(&state), authorize_web));
    // Only the measures carry screenshots: a body is read whole into the memory of this process,
    // so an agent sends one at a time.
    let agent = Router::new()
        .route(agent::HANDSHAKE, post(handshake))
        .route(agent::LOG, post(agent_log))
        .route(agent::READY, get(agent_ready))
        .layer(DefaultBodyLimit::max(WEB_BODY_LIMIT))
        .merge(
            Router::new()
                .route(agent::PERFORMANCES, post(performances))
                .layer(DefaultBodyLimit::max(AGENT_BODY_LIMIT))
                .layer(axum::middleware::from_fn_with_state(Arc::clone(&state), one_upload_per_agent)),
        )
        .layer(axum::middleware::from_fn_with_state(Arc::clone(&state), authorize_agent));
    Router::new()
        .merge(web)
        .merge(agent)
        .fallback(|| async { Refusal::NotFound })
        .with_state(state)
}

fn client_address(request: &Request) -> Option<SocketAddr> {
    request.extensions().get::<ConnectInfo<SocketAddr>>().map(|ConnectInfo(address)| *address)
}

/// The owner of a socket is looked up by 127.0.0.1 and the two ports. Another address of the
/// loopback network with the port of somebody else's connection would be taken for that one.
fn can_be_looked_up(address: SocketAddr) -> bool {
    address.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST)
}

async fn caller(state: &Orchestrator, address: Option<SocketAddr>) -> Result<Peer, Refusal> {
    let Some(address) = address else {
        return Err(Refusal::Internal(anyhow::anyhow!("no client address")));
    };
    if !can_be_looked_up(address) {
        return Err(Refusal::Forbidden(format!("connection from {address}")));
    }
    state.peer_of(address).await.map_err(|err| {
        tracing::error!(class_name = "OrchestratorEndpoint", "Unable to identify the process behind port {}: {err:#}", address.port());
        Refusal::Forbidden("unknown process".to_owned())
    })
}

/// Windows: None when `shown`, the proof of a request, is the one of the account of `peer`;
/// otherwise the answer 401 that names the file where the account reads it.
#[cfg(windows)]
async fn proof_missing(state: &Shared, peer: &Peer, shown: Option<String>) -> Option<Response> {
    let wrong = shown.is_some();
    let (orchestrator, account) = (Arc::clone(state), peer.account.clone());
    let held = tokio::task::spawn_blocking(move || orchestrator.proofs.check(&account, shown.as_deref())).await;
    match held {
        Ok(Ok(true)) => None,
        Ok(Ok(false)) => {
            if wrong {
                tracing::warn!(
                    class_name = "OrchestratorEndpoint",
                    "A caller showed a proof that is not the one of its account: {}",
                    describe(peer)
                );
            }
            let body = ErrorBody { code: "proof-required".to_owned(), message: "show the proof of this account".to_owned() };
            Some((StatusCode::UNAUTHORIZED, [(PROOF_FILE_HEADER, peer.account.0.clone())], Json(body)).into_response())
        }
        Ok(Err(err)) => Some(Refusal::Internal(err).into_response()),
        Err(err) => Some(Refusal::Internal(err.into()).into_response()),
    }
}

async fn authorize_web(State(state): State<Shared>, request: Request, next: Next) -> Response {
    let what = format!("{} {}", request.method(), request.uri().path());
    let peer = match caller(&state, client_address(&request)).await {
        Ok(peer) => peer,
        Err(refusal) => return refusal.into_response(),
    };
    if let Err(reason) = state.check_web_caller(&peer).await {
        tracing::error!(class_name = "WebServerAuthorization", "Refused {what} to {}: {reason}", describe(&peer));
        return Refusal::Forbidden(reason).into_response();
    }
    #[cfg(windows)]
    if let Some(answer) = proof_missing(&state, &peer, super::proof::shown(request.headers())).await {
        return answer;
    }
    next.run(request).await
}

async fn authorize_agent(State(state): State<Shared>, mut request: Request, next: Next) -> Response {
    let what = format!("{} {}", request.method(), request.uri().path());
    let peer = match caller(&state, client_address(&request)).await {
        Ok(peer) => peer,
        Err(refusal) => return refusal.into_response(),
    };
    match state.agent_of(&peer).await {
        Ok(agent) => {
            #[cfg(windows)]
            if let Some(answer) = proof_missing(&state, &peer, super::proof::shown(request.headers())).await {
                return answer;
            }
            request.extensions_mut().insert(AgentCaller { agent, peer });
            next.run(request).await
        }
        Err(reason) => {
            tracing::error!(class_name = "AgentAuthorization", "Refused {what} to {}: {reason}", describe(&peer));
            Refusal::Forbidden(reason).into_response()
        }
    }
}

/// Log an agent that asked for something outside its own agent or tenant, then refuse.
fn refuse_agent(caller: &AgentCaller, what: &str) -> Refusal {
    tracing::error!(
        domain = caller.agent.domain,
        username = caller.agent.username,
        class_name = "AgentAuthorization",
        "Agent {} tried {what}: refused ({})",
        caller.agent.id,
        describe(&caller.peer)
    );
    Refusal::Forbidden(what.to_owned())
}

// --- agent routes ---------------------------------------------------------------------------------

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

async fn handshake(
    State(state): State<Shared>,
    Extension(caller): Extension<AgentCaller>,
    Json(body): Json<Handshake>,
) -> Answer<Value> {
    if !is_sha256_hex(&body.certificate_sha256) || body.port == 0 {
        return Err(Refusal::BadRequest("port and certificate_sha256 (64 hex digits) are required"));
    }
    // The port must be one this very account listens on: an agent cannot register another
    // process's port.
    let port = body.port;
    let owner = tokio::task::spawn_blocking(move || crate::platform::peer::listener_account(port)).await??;
    if owner.as_ref() != Some(&caller.peer.account) {
        return Err(refuse_agent(&caller, &format!("to register port {port}, which its account does not listen on")));
    }
    repositories::agents::register(&state.db, caller.agent.id, i32::from(port), &body.certificate_sha256.to_ascii_lowercase())
        .await?;
    tracing::debug!(
        domain = caller.agent.domain,
        username = caller.agent.username,
        "Agent {} registered port {port}",
        caller.agent.id
    );
    state.supervisor.wake();
    Ok(Json(serde_json::json!({"success": true})))
}

/// The measures of an agent wait here, before their body is read, while another request of the
/// same agent is still at work: the memory that one agent can take is one body.
async fn one_upload_per_agent(State(state): State<Shared>, request: Request, next: Next) -> Response {
    let Some(agent) = request.extensions().get::<AgentCaller>().map(|caller| caller.agent.id) else {
        return Refusal::Internal(anyhow::anyhow!("the measures were not authorized as the request of an agent")).into_response();
    };
    let turn = Arc::clone(state.uploads.lock().unwrap_or_else(std::sync::PoisonError::into_inner).entry(agent).or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(1))));
    // The turns are never closed, so this never fails.
    let _turn = turn.acquire().await;
    next.run(request).await
}

async fn performances(
    State(state): State<Shared>,
    Extension(caller): Extension<AgentCaller>,
    Path(testcase_id): Path<i32>,
    Json(mut payload): Json<PerformancesPayload>,
) -> Answer<Value> {
    let agent = &caller.agent;
    let Some(testcase) = repositories::testcases::get(&state.db, testcase_id).await? else {
        return Err(Refusal::NotFound);
    };
    if testcase.tenant_id != agent.tenant_id {
        return Err(refuse_agent(&caller, &format!("to store measures of test case {testcase_id} of another tenant")));
    }
    let enabled = repositories::agents::enabled_pairs(&state.db, &[agent.id]).await?;
    if !enabled.contains(&(agent.id, testcase_id)) {
        return Err(refuse_agent(&caller, &format!("to store measures of test case {testcase_id}, not enabled on it")));
    }
    // The identity in the rows is the one the OS gave, whatever the agent wrote.
    for row in &mut payload.performances {
        row.insert("domain".to_owned(), Value::from(agent.domain.clone()));
        row.insert("username".to_owned(), Value::from(agent.username.clone()));
        row.insert("user_id".to_owned(), Value::from(agent.id));
        row.insert("tenant_id".to_owned(), agent.tenant_id.map_or(Value::Null, Value::from));
    }
    let stored = measures::ingest(&state.db, testcase_id, agent.tenant_id, state.settings.server.tenant_storage_quota_mb, &payload.performances)
        .await
        .map_err(|err| Refusal::Internal(anyhow::anyhow!("measures not stored: {err}")))?;
    if stored {
        state.publisher.schedule(agent.tenant_id, payload.performances, payload.test_case_start_ns);
    }
    Ok(Json(serde_json::json!({"success": true})))
}

async fn agent_log(
    State(state): State<Shared>,
    Extension(caller): Extension<AgentCaller>,
    Json(mut row): Json<LogCreate>,
) -> Answer<Value> {
    // An agent writes only its own rows, at its own levels.
    row.domain = Some(caller.agent.domain.clone());
    row.username = Some(caller.agent.username.clone());
    if !matches!(row.log_level.as_deref(), Some("ERROR" | "DEBUG")) {
        row.log_level = Some("ERROR".to_owned());
    }
    admin::add_log(&state.db, row).await.map_err(|err| Refusal::Internal(anyhow::anyhow!("log row not stored: {err}")))?;
    Ok(Json(serde_json::json!({"success": true})))
}

async fn agent_ready() -> Json<Value> {
    Json(serde_json::json!({"success": true}))
}

// --- web server routes ----------------------------------------------------------------------------

async fn register(State(state): State<Shared>) -> Answer<Registration> {
    let leaf = state.ca.issue_client(crate::pki::WEB_SERVER_NAME)?;
    Ok(Json(Registration { certificate_pem: leaf.certificate_pem, key_pem: leaf.key_pem.expose().to_owned() }))
}

async fn database_password(State(state): State<Shared>) -> Answer<DatabasePassword> {
    Ok(Json(DatabasePassword { password: state.database_password.expose().to_owned() }))
}

async fn put_secret(state: &Orchestrator, key: SecretKey, value: String) -> Result<(), Refusal> {
    if value.is_empty() {
        return Err(Refusal::BadRequest("empty value"));
    }
    state.secrets.put(key, SecretString::new(value)).await?;
    Ok(())
}

fn ok() -> Answer<Value> {
    Ok(Json(serde_json::json!({"success": true})))
}

async fn put_agent_password(State(state): State<Shared>, Path(id): Path<i32>, Json(body): Json<SecretValue>) -> Answer<Value> {
    put_secret(&state, SecretKey::AgentPassword(id), body.value).await?;
    ok()
}

async fn delete_agent_password(State(state): State<Shared>, Path(id): Path<i32>) -> Answer<Value> {
    state.secrets.delete(SecretKey::AgentPassword(id)).await?;
    ok()
}

async fn put_generic_key(State(state): State<Shared>, Json(body): Json<SecretValue>) -> Answer<Value> {
    put_secret(&state, SecretKey::TestcaseKey(KeyOwner::Generic), body.value).await?;
    ok()
}

async fn delete_generic_key(State(state): State<Shared>) -> Answer<Value> {
    state.secrets.delete(SecretKey::TestcaseKey(KeyOwner::Generic)).await?;
    ok()
}

async fn put_tenant_key(State(state): State<Shared>, Path(id): Path<i32>, Json(body): Json<SecretValue>) -> Answer<Value> {
    put_secret(&state, SecretKey::TestcaseKey(KeyOwner::Tenant(id)), body.value).await?;
    ok()
}

async fn delete_tenant_key(State(state): State<Shared>, Path(id): Path<i32>) -> Answer<Value> {
    state.secrets.delete(SecretKey::TestcaseKey(KeyOwner::Tenant(id))).await?;
    ok()
}

/// The stored credentials of a channel were given for one destination: its endpoint and the
/// certificate authority that proves it. The endpoint is a column of the database, which the
/// web server writes, so a new destination is taken only together with the credentials for
/// it: otherwise who is inside the web server would have the stored ones sent to an address of
/// its own.
async fn put_otel(State(state): State<Shared>, Path(id): Path<i32>, Json(body): Json<OtelCredentials>) -> Answer<Value> {
    let bound = state.secrets.get(SecretKey::OtelEndpoint(id)).await?;
    let same_endpoint = body.endpoint.as_deref().is_none_or(|endpoint| bound.as_ref().is_some_and(|bound| bound.expose() == endpoint));
    let stored_ca = state.secrets.get(SecretKey::OtelCaCertificate(id)).await?;
    let same_ca = body.ca_certificate.as_deref().is_none_or(|ca| stored_ca.as_ref().is_some_and(|stored| stored.expose() == ca));
    if !same_endpoint || !same_ca {
        for (key, given) in [
            (SecretKey::OtelAuthorization(id), &body.authorization_header),
            (SecretKey::OtelTenantSecret(id), &body.tenant_secret),
        ] {
            if given.is_none() && state.secrets.contains(key).await? {
                return Err(Refusal::Conflict("the endpoint and the certificate authority of a channel change only together with its credentials"));
            }
        }
    }
    if let Some(endpoint) = body.endpoint {
        state.secrets.put(SecretKey::OtelEndpoint(id), SecretString::new(endpoint)).await?;
    }
    for (key, value) in [
        (SecretKey::OtelAuthorization(id), body.authorization_header),
        (SecretKey::OtelTenantSecret(id), body.tenant_secret),
        (SecretKey::OtelCaCertificate(id), body.ca_certificate),
    ] {
        if let Some(value) = value {
            put_secret(&state, key, value).await?;
        }
    }
    state.otel.invalidate(id).await;
    ok()
}

async fn delete_otel(State(state): State<Shared>, Path(id): Path<i32>) -> Answer<Value> {
    for key in [SecretKey::OtelAuthorization(id), SecretKey::OtelTenantSecret(id), SecretKey::OtelCaCertificate(id), SecretKey::OtelEndpoint(id)] {
        state.secrets.delete(key).await?;
    }
    state.otel.invalidate(id).await;
    ok()
}

async fn put_nats(State(state): State<Shared>, Path(id): Path<i32>, Json(body): Json<NatsCertificates>) -> Answer<Value> {
    for (key, value) in [
        (SecretKey::NatsCa(id), body.ca),
        (SecretKey::NatsCertificate(id), body.certificate),
        (SecretKey::NatsKey(id), body.key),
    ] {
        if let Some(value) = value {
            put_secret(&state, key, value).await?;
        }
    }
    state.nats.invalidate(id).await;
    ok()
}

async fn delete_nats(State(state): State<Shared>, Path(id): Path<i32>) -> Answer<Value> {
    for key in [SecretKey::NatsCa(id), SecretKey::NatsCertificate(id), SecretKey::NatsKey(id)] {
        state.secrets.delete(key).await?;
    }
    state.nats.invalidate(id).await;
    ok()
}

async fn presence(State(state): State<Shared>, Query(query): Query<PresenceQuery>) -> Answer<Presence> {
    let secrets = &state.secrets;
    let (family, key_of): (Family, fn(i32) -> SecretKey) = match query.kind {
        PresenceKind::AgentPassword => (Family::Agents, SecretKey::AgentPassword),
        PresenceKind::OtelAuthorization => (Family::Otel, SecretKey::OtelAuthorization),
        PresenceKind::TestcaseKey => (Family::Tenants, |id| SecretKey::TestcaseKey(KeyOwner::Tenant(id))),
    };
    let mut ids = Vec::new();
    for id in secrets.ids(family).await? {
        if secrets.contains(key_of(id)).await? {
            ids.push(id);
        }
    }
    let generic =
        query.kind == PresenceKind::TestcaseKey && secrets.contains(SecretKey::TestcaseKey(KeyOwner::Generic)).await?;
    Ok(Json(Presence { ids, generic }))
}

async fn agents_changed(State(state): State<Shared>, Json(body): Json<AgentsChanged>) -> Answer<Value> {
    state.agents_changed(body.control_changed);
    ok()
}

async fn retention_changed(State(state): State<Shared>) -> Answer<Value> {
    state.cleaner.clean(true).await?;
    ok()
}

async fn delete_folder(State(state): State<Shared>, Path(id): Path<i32>) -> Answer<Value> {
    state.folders.delete_folder(&state.db, id).await?;
    ok()
}

async fn testcase_filenames(State(state): State<Shared>, Path(id): Path<i32>) -> Answer<Filenames> {
    Ok(Json(Filenames { testcase_filenames: state.folders.testcase_filenames(&state.db, id).await? }))
}

async fn license_request(State(state): State<Shared>) -> Answer<LicenseRequest> {
    Ok(Json(LicenseRequest { license_request: state.license.build_request().await? }))
}

async fn license_status(State(state): State<Shared>) -> Answer<LicenseStatus> {
    let license = state.license.state();
    Ok(Json(LicenseStatus {
        service_status: license.expiration_tag.as_str().to_owned(),
        license_instance_code: license.instance_code.clone(),
        server_instance_code: state.license.instance_code().await?,
        subscription_plan: license.subscription_plan.clone(),
        expiration_date: license.expiration_date.as_ref().map(iso_datetime),
        licensed_sessions: license.sessions_number,
    }))
}

async fn upload_license(State(state): State<Shared>, Json(body): Json<LicenseUpload>) -> Answer<Value> {
    if let Err(err) = state.license.activate(body.license).await {
        tracing::error!(class_name = "LicenseService", "Invalid license: {err:#}");
        return Err(Refusal::BadRequest("invalid license"));
    }
    state.supervisor.wake();
    ok()
}

async fn version(State(state): State<Shared>) -> Answer<Version> {
    let python_home = state.settings.python_home().to_owned();
    Ok(Json(Version { alyvix_core_version: core_version::installed_version(&python_home, core_version::ALYVIX_4).await }))
}

async fn alpha_capabilities(State(state): State<Shared>) -> Answer<Detected> {
    state.alpha.clone().map(Json).ok_or(Refusal::NotFound)
}

/// Without the runner endpoint no runner is connected.
async fn alpha_capacity(State(state): State<Shared>) -> Answer<Capacity> {
    Ok(Json(state.runner_endpoint.as_ref().map(|endpoint| endpoint.capacity()).unwrap_or_default()))
}

async fn alpha_scheduler(State(state): State<Shared>) -> Answer<Status> {
    state.scheduler.as_ref().map(|scheduler| Json(scheduler.status())).ok_or(Refusal::NotFound)
}

/// The web server has checked the role and the tenant; the scheduler checks the test case.
async fn alpha_run_now(State(state): State<Shared>, Json(ask): Json<RunNow>) -> Answer<Asked> {
    let scheduler = state.scheduler.as_ref().ok_or(Refusal::NotFound)?;
    Ok(Json(scheduler.run_now(ask).await?))
}

/// The web server has checked the role and the tenant; a request of another tenant is not found.
async fn alpha_run_request(State(state): State<Shared>, Path(id): Path<Uuid>, Query(query): Query<RunRequestQuery>) -> Answer<RequestStatus> {
    let scheduler = state.scheduler.as_ref().ok_or(Refusal::NotFound)?;
    scheduler.requests().status(id, query.tenant_id).map(Json).ok_or(Refusal::NotFound)
}

/// The web server has checked the role and the tenant.
async fn tenant_secret_names(State(state): State<Shared>, Path(id): Path<i32>) -> Answer<SecretNames> {
    Ok(Json(SecretNames { names: tenant_secrets::names(&state.secrets, id).await? }))
}

async fn put_tenant_secret(State(state): State<Shared>, Path(id): Path<i32>, Json(body): Json<TenantSecret>) -> Answer<SecretChanged> {
    // The web server checks the sizes too; what the store takes does not depend on it.
    if !(1..=tenant_secrets::VALUE_MAX_BYTES).contains(&body.value.expose().len()) || !(1..=tenant_secrets::NAME_MAX_BYTES).contains(&body.name.len()) {
        return Err(Refusal::BadRequest("a name or a value of a size that is not allowed"));
    }
    Ok(Json(SecretChanged { changed: tenant_secrets::put(&state.secrets, id, body.name, body.value).await? }))
}

async fn delete_tenant_secret(State(state): State<Shared>, Path(id): Path<i32>, Query(query): Query<SecretNameQuery>) -> Answer<SecretChanged> {
    Ok(Json(SecretChanged { changed: tenant_secrets::delete(&state.secrets, id, query.name).await? }))
}

/// Only a hint: the runner connects again and the endpoint reads the registry then.
async fn disconnect_runner(State(state): State<Shared>, Path(id): Path<i64>) -> Answer<Value> {
    if let Some(endpoint) = &state.runner_endpoint {
        endpoint.disconnect(id);
    }
    ok()
}

#[cfg(test)]
mod tests {
    use super::can_be_looked_up;

    #[test]
    fn only_a_caller_at_the_address_of_the_lookup_is_identified() {
        assert!(can_be_looked_up("127.0.0.1:50000".parse().unwrap()));
        for other in ["127.0.0.2:50000", "127.1.2.3:50000", "[::1]:50000", "192.168.1.5:50000"] {
            assert!(!can_be_looked_up(other.parse().unwrap()), "{other}");
        }
    }
}
