// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The messages of the orchestrator's internal endpoint, shared by
//! the server side (orchestrator) and the client side (web server, agents).
//!
//! Every route is one specific operation; there is no generic "get secret" message. Bodies are
//! typed and refuse unknown fields.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::secrets::SecretString;

/// Largest body the endpoint reads from the web server (certificates are the largest values),
/// and from an agent for its handshake and its log rows.
pub const WEB_BODY_LIMIT: usize = 1024 * 1024;
/// The agents post the measures with their screenshots.
pub const AGENT_BODY_LIMIT: usize = 1024 * 1024 * 1024;

pub mod web {
    pub const REGISTER: &str = "/web/v1/register";
    pub const DATABASE_PASSWORD: &str = "/web/v1/database-password";
    pub const AGENT_PASSWORD: &str = "/web/v1/agents/{id}/password";
    pub const GENERIC_KEY: &str = "/web/v1/tenants/generic/private-key";
    pub const TENANT_KEY: &str = "/web/v1/tenants/{id}/private-key";
    pub const OTEL_CREDENTIALS: &str = "/web/v1/otel/{id}/credentials";
    pub const NATS_CERTIFICATES: &str = "/web/v1/nats/{id}/certificates";
    pub const PRESENCE: &str = "/web/v1/secrets/presence";
    pub const AGENTS_CHANGED: &str = "/web/v1/agents-changed";
    pub const RETENTION_CHANGED: &str = "/web/v1/retention-changed";
    pub const TENANT_FOLDER: &str = "/web/v1/tenants/{id}/folder";
    pub const TESTCASE_FILENAMES: &str = "/web/v1/tenants/{id}/testcase-filenames";
    pub const LICENSE_REQUEST: &str = "/web/v1/license/request";
    pub const LICENSE_STATUS: &str = "/web/v1/license/status";
    pub const LICENSE: &str = "/web/v1/license";
    pub const VERSION: &str = "/web/v1/version";
    /// Only while `alpha.enabled` is true.
    pub const ALPHA_CAPABILITIES: &str = "/web/v1/alpha/capabilities";
    /// Only while `alpha.enabled` is true.
    pub const ALPHA_CAPACITY: &str = "/web/v1/alpha/capacity";
    /// Only while `alpha.enabled` is true.
    pub const ALPHA_SCHEDULER: &str = "/web/v1/alpha/scheduler";
    /// Only while `alpha.enabled` is true. One run of a test case in the queue of the scheduler.
    pub const ALPHA_RUN_NOW: &str = "/web/v1/alpha/run-now";
    /// Only while `alpha.enabled` is true. Where a "run now" is ([`super::RunRequestQuery`]).
    pub const ALPHA_RUN_REQUEST: &str = "/web/v1/alpha/run-requests/{id}";
    /// Only while `alpha.enabled` is true. A runner was revoked or changed in the registry.
    pub const ALPHA_RUNNER_DISCONNECT: &str = "/web/v1/alpha/runners/{id}/disconnect";
    /// Only while `alpha.enabled` is true. The secrets of the new test cases of a tenant: `GET`
    /// gives their names, `PUT` sets one ([`super::TenantSecret`]), `DELETE` deletes one
    /// ([`super::SecretNameQuery`]). No route gives a value back.
    pub const ALPHA_TENANT_SECRETS: &str = "/web/v1/alpha/tenants/{id}/secrets";

    /// `{id}` of a route template replaced by a number.
    pub fn with_id(route: &str, id: impl std::fmt::Display) -> String {
        route.replace("{id}", &id.to_string())
    }
}

pub mod agent {
    pub const HANDSHAKE: &str = "/agent/v1/handshake";
    pub const PERFORMANCES: &str = "/agent/v1/performances/{testcase_id}";
    pub const LOG: &str = "/agent/v1/log";
    /// Does nothing: an agent asks it to learn the proof of its account before it sends measures.
    pub const READY: &str = "/agent/v1/ready";
}

/// Windows: the header of the answer 401 that asks for the proof of the caller's account. Its
/// value is the name of the file with the proof, in the proofs folder of the data folder.
pub const PROOF_FILE_HEADER: &str = "alyvix-proof-file";
/// The proof is the password of Basic credentials with this user name.
pub const PROOF_USER: &str = "alyvix";

/// The name of a proof file is the identifier of a Windows account (`S-1-5-21-...`), and
/// nothing that could lead out of the proofs folder.
pub fn is_proof_file_name(name: &str) -> bool {
    name.strip_prefix("S-1-").is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit() || byte == b'-'))
}

/// The tenant that asks where one of its "run now" requests is.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRequestQuery {
    pub tenant_id: i32,
}

/// The web server's client certificate for the calls to the agents, in memory only.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    pub certificate_pem: String,
    pub key_pem: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabasePassword {
    pub password: String,
}

/// One secret value to store.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretValue {
    pub value: String,
}

/// One secret of the new test cases of a tenant, to store. It has no `Debug`: it holds the value.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantSecret {
    pub name: String,
    #[serde(serialize_with = "exposed", deserialize_with = "sealed")]
    pub value: SecretString,
}

fn exposed<S: Serializer>(value: &SecretString, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(value.expose())
}

fn sealed<'de, D: Deserializer<'de>>(deserializer: D) -> Result<SecretString, D::Error> {
    String::deserialize(deserializer).map(SecretString::new)
}

/// The secret of a tenant that a `DELETE` is about.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretNameQuery {
    pub name: String,
}

/// The names of the secrets of a tenant, in alphabetical order.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretNames {
    pub names: Vec<String>,
}

/// Whether a change of the secrets of a tenant was made: `false` when a new secret does not fit
/// in the limit, or when the secret to delete does not exist.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretChanged {
    pub changed: bool,
}

/// The OpenTelemetry credentials of a channel; only the fields present are written.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OtelCredentials {
    /// The endpoint of the channel, when it is new or it changes. The stored credentials are
    /// sent to no other, and a new one is taken only with the credentials for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_header: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_certificate: Option<String>,
}

/// The NATS files of a channel; only the fields present are written.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NatsCertificates {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// Which kind of secret the presence query is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PresenceKind {
    AgentPassword,
    OtelAuthorization,
    TestcaseKey,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresenceQuery {
    pub kind: PresenceKind,
}

/// The ids that have a stored value; `generic` is the generic test case key.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Presence {
    pub ids: Vec<i32>,
    pub generic: bool,
}

/// An agent or a tenant was created, changed or deleted. Only a hint: the orchestrator reads the
/// database again and never trusts the content.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentsChanged {
    /// The agent whose `control` changed, to wake its worker at once.
    #[serde(default)]
    pub control_changed: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filenames {
    pub testcase_filenames: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LicenseRequest {
    pub license_request: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LicenseUpload {
    pub license: String,
}

/// The license as the public API shows it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LicenseStatus {
    pub service_status: String,
    pub license_instance_code: String,
    pub server_instance_code: String,
    pub subscription_plan: String,
    pub expiration_date: Option<String>,
    pub licensed_sessions: i64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Version {
    pub alyvix_core_version: Option<String>,
}

/// Body of `POST /agent/v1/handshake`: where the agent listens and the SHA-256 of its certificate.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handshake {
    pub port: u16,
    pub certificate_sha256: String,
}

/// The stable error body of the internal endpoint: a code and a safe message.
#[derive(Debug, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}
