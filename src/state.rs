// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::ops::Deref;
use std::sync::Arc;

use sea_orm::DatabaseConnection;

use crate::auth::issuer::Issuer;
use crate::auth::{JwtVerifier, RoleMapping};
use crate::config::Settings;
use crate::integrations::agent::AgentClient;
use crate::platform::Paths;
use crate::webserver::orchestrator::OrchestratorClient;

/// Services shared by the request handlers of the web server.
pub struct AppContext {
    pub settings: Settings,
    pub paths: Paths,
    pub db: DatabaseConnection,
    pub jwt: JwtVerifier,
    pub role_mapping: Option<Arc<RoleMapping>>,
    /// The second issuer of signed tokens, for the routes of the new test cases. `None`: the
    /// switch is off, `config.json` names none, or what it names cannot be used.
    pub identity_provider: Option<Issuer>,
    /// Everything that needs a secret, a job or a protected folder.
    pub orchestrator: OrchestratorClient,
    /// Calls to the agents with the web server's certificate: stop, break, screenshot.
    pub agents: AgentClient,
    /// The id of this server, which an uploaded run names. Read once at the start, with the
    /// switch on; `None` when the switch is off or it could not be read.
    pub server_id: Option<String>,
}

#[derive(Clone)]
pub struct AppState(Arc<AppContext>);

impl AppState {
    pub fn new(context: AppContext) -> Self {
        Self(Arc::new(context))
    }
}

impl Deref for AppState {
    type Target = AppContext;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
