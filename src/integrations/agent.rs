// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! HTTPS client of the Alyvix agents (one per desktop, listening on `https://127.0.0.1:<port>`).
//!
//! Mutual TLS: the caller presents the client certificate of its role,
//! signed by the internal CA (the agent refuses anybody else and allows each route by role), and
//! accepts only the certificate that the agent registered at its handshake. A process that takes
//! the port after the agent died has another certificate and gets nothing.

use std::time::Duration;

use reqwest::Method;
use serde_json::Value;

use crate::pki::{self, Leaf};
use crate::pyjson::truthy;

const RUN_TIMEOUT: Duration = Duration::from_secs(60);
const SCREEN_TIMEOUT: Duration = Duration::from_secs(60);
/// The largest answer of an agent that is read. An agent runs the test cases of a tenant and
/// is treated as a process that can be taken over; its largest answer is a screenshot.
const ANSWER_MAX_BYTES: usize = 64 * 1024 * 1024;
/// The largest answer to the routes that say a few words.
const SHORT_ANSWER_MAX_BYTES: usize = 1024 * 1024;

/// The agent could not be reached or answered with something unexpected.
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("timeout: {0}")]
    Timeout(String),
    #[error("{0}")]
    Failed(String),
}

impl From<reqwest::Error> for AgentError {
    fn from(err: reqwest::Error) -> Self {
        if err.is_timeout() {
            Self::Timeout(err.to_string())
        } else {
            Self::Failed(err.to_string())
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentStatus {
    pub is_busy: bool,
    pub test_case_id: Value,
    pub test_case_name: Value,
}

/// The role certificate of this process, shared by every connection to the agents.
#[derive(Clone)]
pub struct AgentClient {
    identity: Leaf,
    timeout: Duration,
}

impl AgentClient {
    pub fn new(identity: Leaf, timeout: Duration) -> Self {
        Self { identity, timeout }
    }

    /// A connection to the agent on `port` whose certificate has SHA-256 `pinned_sha256`.
    pub fn connect(&self, port: u16, pinned_sha256: &str) -> Result<AgentConnection, AgentError> {
        let tls = pki::agent_client_config(&self.identity, pinned_sha256)
            .map_err(|err| AgentError::Failed(format!("TLS configuration: {err:#}")))?;
        let client = reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(AgentConnection { client, port, timeout: self.timeout })
    }
}

/// HTTPS client bound to one agent and its pinned certificate.
#[derive(Debug, Clone)]
pub struct AgentConnection {
    client: reqwest::Client,
    port: u16,
    timeout: Duration,
}

impl AgentConnection {
    fn request(&self, method: Method, path: &str, timeout: Duration) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("https://127.0.0.1:{}/{path}", self.port))
            .timeout(timeout)
    }

    /// The port the agent registered.
    pub const fn port(&self) -> u16 {
        self.port
    }

    async fn json(&self, request: reqwest::RequestBuilder, path: &str, max_bytes: usize) -> Result<Value, AgentError> {
        let mut response = request.send().await?;
        if !response.status().is_success() {
            return Err(AgentError::Failed(format!("{path} answered {}", response.status())));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > max_bytes {
                return Err(AgentError::Failed(format!("{path} answered with more than {max_bytes} bytes")));
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body)
            .map_err(|_| AgentError::Failed(format!("invalid response from {path}")))
    }

    pub async fn is_busy(&self) -> Result<AgentStatus, AgentError> {
        let path = "is_busy_api";
        let data = self.json(self.request(Method::GET, path, self.timeout), path, SHORT_ANSWER_MAX_BYTES).await?;
        let is_busy = data
            .get("is_busy")
            .ok_or_else(|| AgentError::Failed(format!("invalid response from {path}")))?;
        Ok(AgentStatus {
            is_busy: truthy(is_busy),
            test_case_id: data.get("test_case_id").cloned().unwrap_or(Value::Null),
            test_case_name: data.get("test_case_name").cloned().unwrap_or(Value::Null),
        })
    }

    pub async fn run(&self, payload: &Value) -> Result<(), AgentError> {
        let path = "run_api";
        self.json(self.request(Method::POST, path, RUN_TIMEOUT).json(payload), path, SHORT_ANSWER_MAX_BYTES).await?;
        Ok(())
    }

    pub async fn stop(&self) -> Result<(), AgentError> {
        self.request(Method::GET, "stop_api", self.timeout).send().await?.error_for_status()?;
        Ok(())
    }

    pub async fn break_run(&self) -> Result<(), AgentError> {
        self.request(Method::GET, "break_api", self.timeout).send().await?.error_for_status()?;
        Ok(())
    }

    pub async fn take_screen(&self, params: &[(&str, String)]) -> Result<Value, AgentError> {
        let path = "take_screen_api";
        let request = self.request(Method::GET, path, SCREEN_TIMEOUT).query(params);
        self.json(request, path, ANSWER_MAX_BYTES).await
    }
}
