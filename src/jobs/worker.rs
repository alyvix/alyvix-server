// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The scheduling loop of one agent: run its enabled test cases on it, one after the other.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use sea_orm::{DbErr, EntityTrait};
use serde_json::json;
use tokio::sync::broadcast::{self, error::RecvError, error::TryRecvError};
use tokio::time::{Instant, sleep};

use super::monitor::{AgentGone, AgentMonitor};
use super::supervisor::WorkerContext;
use crate::entities::{agents, settings, testcases, timeperiods};
use crate::integrations::timeperiods::{TimeperiodVerdict, evaluate_now};
use crate::platform::peer;
use crate::repositories;
use crate::schemas::sessions::Control;
use crate::secrets::{KeyOwner, SecretKey};
use crate::services::files;

const IDLE_WAIT: Duration = Duration::from_secs(5);
const SKIP_WAIT: Duration = Duration::from_secs(2);
const TIMEPERIOD_ERROR_WAIT: Duration = Duration::from_secs(5);
const CONTROL_POLL: Duration = Duration::from_secs(1);

/// While the agent is in one of these states the loop does not start test cases.
const PAUSED_CONTROLS: [&str; 3] = [Control::Stop.as_str(), Control::Break.as_str(), Control::Manual.as_str()];
/// These states also interrupt the wait between two cycles.
const CYCLE_INTERRUPTING_CONTROLS: [&str; 2] = [Control::Stop.as_str(), Control::Manual.as_str()];

#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error(transparent)]
    Gone(#[from] AgentGone),
    #[error(transparent)]
    Db(#[from] DbErr),
}

struct Cycle {
    agent: agents::Model,
    testcases: Vec<testcases::Model>,
    all_annotation_images: bool,
}

pub struct AgentWorker {
    pub agent_id: i32,
    monitor: Arc<AgentMonitor>,
    context: WorkerContext,
    control_changes: broadcast::Receiver<i32>,
    run_generation: u64,
}

impl AgentWorker {
    pub fn new(monitor: Arc<AgentMonitor>, context: WorkerContext, control_changes: broadcast::Receiver<i32>) -> Self {
        Self {
            agent_id: monitor.agent_id,
            monitor,
            context,
            control_changes,
            run_generation: 0,
        }
    }

    pub async fn run(mut self) -> Result<Infallible, WorkerError> {
        loop {
            self.cycle().await?;
        }
    }

    fn log_error(agent: &agents::Model, message: &str) {
        tracing::error!(
            domain = agent.domain,
            username = agent.username,
            class_name = "AgentWorker",
            "{message}"
        );
    }

    async fn load_cycle(&self) -> Result<Option<Cycle>, DbErr> {
        let db = &self.context.db;
        let Some(agent) = repositories::agents::get(db, self.agent_id).await? else {
            return Ok(None);
        };
        let testcases = repositories::agents::enabled_testcases(db, self.agent_id).await?;
        let setting = settings::Entity::find_by_id(settings::SETTINGS_ROW_ID).one(db).await?;
        Ok(Some(Cycle {
            agent,
            testcases,
            all_annotation_images: setting.is_some_and(|s| s.all_annotation_images),
        }))
    }

    async fn control(&self) -> Result<Option<String>, DbErr> {
        Ok(match repositories::agents::get(&self.context.db, self.agent_id).await? {
            Some(agent) => agent.control,
            None => Some(Control::Stop.as_str().to_owned()),
        })
    }

    async fn is_control_in(&self, controls: &[&str]) -> Result<bool, DbErr> {
        Ok(self
            .control()
            .await?
            .is_some_and(|control| controls.contains(&control.as_str())))
    }

    /// Wait at most `timeout` for a new control change of this agent; earlier changes are ignored.
    async fn wait_control_change(&mut self, timeout: Duration) {
        while let Ok(_) | Err(TryRecvError::Lagged(_)) = self.control_changes.try_recv() {}
        let agent_id = self.agent_id;
        let changes = &mut self.control_changes;
        let changed = async {
            loop {
                match changes.recv().await {
                    Ok(id) if id == agent_id => return,
                    Ok(_) => {}
                    Err(RecvError::Lagged(_)) => return,
                    Err(RecvError::Closed) => std::future::pending::<()>().await,
                }
            }
        };
        let _ = tokio::time::timeout(timeout, changed).await;
    }

    /// Wait while the agent is paused; return `true` if it was.
    async fn wait_until_playing(&mut self) -> Result<bool, DbErr> {
        let mut paused = false;
        while self.is_control_in(&PAUSED_CONTROLS).await? {
            paused = true;
            self.wait_control_change(CONTROL_POLL).await;
        }
        Ok(paused)
    }

    async fn cycle(&mut self) -> Result<(), WorkerError> {
        let cycle = if self.context.folders.is_configured() {
            self.load_cycle().await?
        } else {
            None
        };
        let Some(cycle) = cycle else {
            sleep(IDLE_WAIT).await;
            return Ok(());
        };

        let mut stopped = false;
        for testcase in &cycle.testcases {
            if self.run_testcase(&cycle, testcase).await? {
                stopped = true;
                break;
            }
        }
        if cycle.testcases.is_empty() {
            sleep(IDLE_WAIT).await;
        }

        self.monitor.wait_idle(self.run_generation).await?;

        let agent = &cycle.agent;
        let workflow_wait =
            (i64::from(agent.agent_waiting_period) * 60 - i64::from(agent.testcase_waiting_period) * 60).max(0);
        if !stopped {
            self.wait_between_cycles(Duration::from_secs(workflow_wait.unsigned_abs())).await?;
        }
        Ok(())
    }

    async fn wait_between_cycles(&mut self, duration: Duration) -> Result<(), DbErr> {
        let deadline = Instant::now() + duration;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            if self.is_control_in(&CYCLE_INTERRUPTING_CONTROLS).await? {
                return Ok(());
            }
            self.wait_control_change(SKIP_WAIT.min(remaining)).await;
        }
    }

    /// The test case key for the agent's tenant: its own key (v7), else the generic one.
    async fn testcase_key(&self, tenant_id: Option<i32>) -> Option<String> {
        let secrets = &self.context.secrets;
        if let Some(tenant_id) = tenant_id {
            match secrets.get(SecretKey::TestcaseKey(KeyOwner::Tenant(tenant_id))).await {
                Ok(Some(key)) => return Some(key.expose().to_owned()),
                Ok(None) => {}
                Err(err) => tracing::error!("The test case key of tenant {tenant_id} cannot be read: {err:#}"),
            }
        }
        match secrets.get(SecretKey::TestcaseKey(KeyOwner::Generic)).await {
            Ok(key) => key.map(|key| key.expose().to_owned()),
            Err(err) => {
                tracing::error!("The generic test case key cannot be read: {err:#}");
                None
            }
        }
    }

    /// Whether the port that the agent registered is one that the account of its row listens on.
    /// The port and the certificate are read from the database, which the web server can write:
    /// without this, who is inside the web server names a port of its own and is sent the key.
    async fn agent_listens(&self, agent: &agents::Model) -> bool {
        let Some(account) = self.context.accounts.resolve(&agent.domain, &agent.username).await else {
            return false;
        };
        let port = self.monitor.connection.port();
        let owner = tokio::task::spawn_blocking(move || peer::listener_account(port)).await;
        matches!(owner, Ok(Ok(Some(owner))) if owner == account)
    }

    /// Start `testcase` on the agent; return `true` when the agent was paused meanwhile.
    async fn run_testcase(&mut self, cycle: &Cycle, testcase: &testcases::Model) -> Result<bool, WorkerError> {
        let agent = &cycle.agent;
        let db = &self.context.db;
        let timeperiod = match testcase.timeperiod_id.filter(|id| *id != 0) {
            Some(timeperiod_id) => timeperiods::Entity::find_by_id(timeperiod_id).one(db).await?,
            None => None,
        };

        let label = format!("(test case name: {}, test case id:{})", testcase.name, testcase.id);
        // An agent runs only the test cases of its own tenant, in its own tenant folder.
        if testcase.tenant_id != agent.tenant_id {
            Self::log_error(agent, &format!("tenant id of agent doesn't match tenant id of testcase {label}"));
            sleep(SKIP_WAIT).await;
            return Ok(false);
        }

        if let Some(timeperiod) = timeperiod {
            if timeperiod.tenant_id != testcase.tenant_id {
                Self::log_error(agent, &format!("tenant id of timeperiod doesn't match tenant id of testcase {label}"));
                sleep(SKIP_WAIT).await;
                return Ok(false);
            }
            match evaluate_now(&timeperiod.display_name, &timeperiod.object_name, &timeperiod.ranges) {
                Err(error) => {
                    let timeperiod_id = testcase.timeperiod_id.map_or_else(|| "None".to_owned(), |id| id.to_string());
                    Self::log_error(agent, &format!("{error} on testcase id: {} and timeperiod_id {timeperiod_id}", testcase.id));
                    sleep(TIMEPERIOD_ERROR_WAIT).await;
                    return Ok(false);
                }
                Ok(TimeperiodVerdict::Outside) => {
                    sleep(SKIP_WAIT).await;
                    return Ok(false);
                }
                Ok(TimeperiodVerdict::Inside) => {}
            }
        }

        let Some(folder) = self.context.folders.folder_of(agent.tenant_id) else {
            Self::log_error(agent, &format!("the tenant folder is not ready or not protected, {label} is not run"));
            sleep(SKIP_WAIT).await;
            return Ok(false);
        };

        self.monitor.wait_idle(self.run_generation).await?;
        if self.wait_until_playing().await? {
            return Ok(true);
        }

        // The agent joins the name to the tenant folder: a name with a path would leave it.
        if !files::is_file_name(&testcase.filename) {
            Self::log_error(agent, &format!("the file name is not the name of a file of the tenant folder, {label} is not run"));
            sleep(SKIP_WAIT).await;
            return Ok(false);
        }
        if !self.agent_listens(agent).await {
            Self::log_error(agent, &format!("the account of the agent does not listen on the port that was registered for it, {label} is not run"));
            sleep(SKIP_WAIT).await;
            return Ok(false);
        }

        let payload = json!({
            "testcase_id": testcase.id,
            "user_id": agent.id.to_string(),
            "domain": agent.domain,
            "username": agent.username,
            "tenant_id": agent.tenant_id,
            "testcase_path": folder.display().to_string(),
            "testcase_filename": testcase.filename,
            "testcase_arguments": testcase.arguments,
            "testcase_name": testcase.name,
            "screenshot_compression": testcase.compression,
            "private_key": self.testcase_key(agent.tenant_id).await,
            "all_annotation_images": cycle.all_annotation_images,
            "testcase_waiting_period": i64::from(agent.testcase_waiting_period) * 60,
        });
        if let Err(err) = self.monitor.connection.run(&payload).await {
            tracing::debug!("run_api of agent {} failed: {err}", self.agent_id);
        }
        // Only a poll started after run_api has answered can tell that the test case is over.
        self.run_generation = self.monitor.generation();
        self.monitor.poll_now();
        Ok(false)
    }
}
