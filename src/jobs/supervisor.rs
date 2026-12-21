// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Keeps one agent monitor per registered agent and one worker per licensed agent.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use sea_orm::{DatabaseConnection, TransactionTrait};
use tokio::sync::{Notify, broadcast};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::accounts::AccountCache;
use super::desktop::DesktopView;
use super::folders::TenantFolders;
use super::monitor::AgentMonitor;
use super::worker::{AgentWorker, WorkerError};
use crate::entities::agents;
use crate::integrations::agent::AgentClient;
use crate::license::LicenseService;
use crate::repositories;
use crate::secrets::Secrets;

const RECONCILE_INTERVAL: Duration = Duration::from_secs(2);
const CONTROL_CHANNEL_CAPACITY: usize = 64;

/// Used by the internal endpoint to signal the supervisor and the workers.
#[derive(Clone)]
pub struct SupervisorHandle {
    wake: Arc<Notify>,
    control_changes: broadcast::Sender<i32>,
}

impl SupervisorHandle {
    pub fn new() -> Self {
        Self {
            wake: Arc::new(Notify::new()),
            control_changes: broadcast::Sender::new(CONTROL_CHANNEL_CAPACITY),
        }
    }

    /// Reconcile now (an agent was registered, created or deleted).
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// The `control` of the agent changed: its worker must look at it again.
    pub fn notify_control(&self, agent_id: i32) {
        // No receiver means no worker is running: nobody to notify.
        let _ = self.control_changes.send(agent_id);
    }
}

/// What the handshake registered: port, pinned certificate, and the account (for the desktop
/// state).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    port: i32,
    certificate_sha256: String,
    domain: String,
    username: String,
}

struct Runtime {
    identity: Identity,
    monitor: Arc<AgentMonitor>,
    monitor_task: JoinHandle<()>,
    worker_task: Option<JoinHandle<()>>,
}

async fn stop_task(task: JoinHandle<()>) {
    task.abort();
    let _ = task.await;
}

impl Runtime {
    async fn stop_worker(&mut self) {
        if let Some(task) = self.worker_task.take() {
            stop_task(task).await;
        }
    }

    async fn stop(mut self) {
        self.stop_worker().await;
        stop_task(self.monitor_task).await;
    }
}

/// What the workers need besides their monitor.
#[derive(Clone)]
pub struct WorkerContext {
    pub db: DatabaseConnection,
    pub secrets: Secrets,
    pub folders: Arc<TenantFolders>,
    pub accounts: Arc<AccountCache>,
}

pub struct AgentSupervisor {
    handle: SupervisorHandle,
    context: WorkerContext,
    agent: AgentClient,
    license: Arc<LicenseService>,
    desktop: Option<DesktopView>,
    runtimes: HashMap<i32, Runtime>,
}

impl AgentSupervisor {
    pub fn new(
        handle: SupervisorHandle,
        context: WorkerContext,
        agent: AgentClient,
        license: Arc<LicenseService>,
        desktop: Option<DesktopView>,
    ) -> Self {
        Self {
            handle,
            context,
            agent,
            license,
            desktop,
            runtimes: HashMap::new(),
        }
    }

    pub async fn run(mut self, shutdown: CancellationToken) {
        loop {
            if let Err(err) = self.reconcile().await {
                tracing::error!("Agent reconciliation failed: {err:#}");
            }
            tokio::select! {
                () = shutdown.cancelled() => break,
                () = self.handle.wake.notified() => {}
                () = tokio::time::sleep(RECONCILE_INTERVAL) => {}
            }
        }
        for (_, runtime) in self.runtimes.drain() {
            runtime.stop().await;
        }
    }

    async fn reconcile(&mut self) -> Result<()> {
        let state = self.license.state();
        let db = &self.context.db;
        let transaction = db.begin().await?;
        let registered: HashMap<i32, Identity> = repositories::agents::with_port(&transaction)
            .await?
            .into_iter()
            .filter_map(|agent| {
                Some((
                    agent.id,
                    Identity {
                        port: agent.port?,
                        certificate_sha256: agent.agent_certificate_sha256?,
                        domain: agent.domain,
                        username: agent.username,
                    },
                ))
            })
            .collect();
        let licensed: HashSet<i32> =
            repositories::agents::licensed_ids(&transaction, state.licensed_sessions()).await?;
        // Agents that did not register: connected only when the OS says the desktop is active.
        let (mut connected, mut disconnected) = (Vec::new(), Vec::new());
        for agent in repositories::agents::without_port(&transaction).await? {
            let active = self
                .desktop
                .as_ref()
                .is_some_and(|view| view.borrow().is_active(&agent.domain, &agent.username));
            let (status, ids) = if active {
                (agents::STATUS_CONNECTED, &mut connected)
            } else {
                (agents::STATUS_DISCONNECTED, &mut disconnected)
            };
            if agent.status.as_deref() != Some(status) {
                ids.push(agent.id);
            }
        }
        for (status, ids) in [(agents::STATUS_CONNECTED, connected), (agents::STATUS_DISCONNECTED, disconnected)] {
            repositories::agents::set_status(&transaction, &ids, status, agents::empty_status_details()).await?;
        }
        transaction.commit().await?;

        let stale: Vec<i32> = self
            .runtimes
            .iter()
            .filter(|(id, runtime)| registered.get(id) != Some(&runtime.identity) || runtime.monitor_task.is_finished())
            .map(|(id, _)| *id)
            .collect();
        for agent_id in stale {
            if let Some(runtime) = self.runtimes.remove(&agent_id) {
                runtime.stop().await;
            }
        }

        for (agent_id, identity) in registered {
            if !self.runtimes.contains_key(&agent_id) {
                let Some(runtime) = self.start_monitor(agent_id, identity) else {
                    continue;
                };
                self.runtimes.insert(agent_id, runtime);
            }
            let should_work = licensed.contains(&agent_id);
            let Some(runtime) = self.runtimes.get(&agent_id) else {
                continue;
            };
            let has_worker = runtime.worker_task.is_some();
            let worker_running = runtime.worker_task.as_ref().is_some_and(|task| !task.is_finished());
            if should_work && !worker_running {
                let task = self.start_worker(Arc::clone(&runtime.monitor));
                if let Some(runtime) = self.runtimes.get_mut(&agent_id) {
                    runtime.worker_task = Some(task);
                }
            } else if !should_work
                && has_worker
                && let Some(runtime) = self.runtimes.get_mut(&agent_id)
            {
                runtime.stop_worker().await;
            }
        }
        Ok(())
    }

    fn start_monitor(&self, agent_id: i32, identity: Identity) -> Option<Runtime> {
        let Ok(port) = u16::try_from(identity.port) else {
            tracing::error!("Agent {agent_id} registered the invalid port {}", identity.port);
            return None;
        };
        let connection = match self.agent.connect(port, &identity.certificate_sha256) {
            Ok(connection) => connection,
            Err(err) => {
                tracing::error!("Unable to prepare the connection to agent {agent_id}: {err}");
                return None;
            }
        };
        let monitor = Arc::new(AgentMonitor::new(
            agent_id,
            identity.domain.clone(),
            identity.username.clone(),
            connection,
            self.context.db.clone(),
            self.desktop.clone(),
        ));
        let task_monitor = Arc::clone(&monitor);
        let monitor_task = tokio::spawn(async move { task_monitor.run().await });
        Some(Runtime {
            identity,
            monitor,
            monitor_task,
            worker_task: None,
        })
    }

    fn start_worker(&self, monitor: Arc<AgentMonitor>) -> JoinHandle<()> {
        let worker = AgentWorker::new(monitor, self.context.clone(), self.handle.control_changes.subscribe());
        let handle = self.handle.clone();
        tokio::spawn(async move {
            let agent_id = worker.agent_id;
            match worker.run().await {
                Err(WorkerError::Gone(_)) => handle.wake(),
                Err(WorkerError::Db(err)) => {
                    tracing::error!("Scheduling of agent {agent_id} failed: {err}");
                    tokio::time::sleep(RECONCILE_INTERVAL).await;
                }
            }
        })
    }
}
