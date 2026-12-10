// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Polling of one registered agent.
//!
//! Every poll gets a generation number; the result is published on a watch channel, so the
//! worker can wait for a poll started after a given moment (e.g. after `run_api` answered).
//!
//! The connection accepts only the certificate the agent registered at its handshake, so another
//! process answering on the port is simply unreachable; the agent registers again (new port and
//! certificate) when it restarts, and the supervisor then starts a new monitor.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use sea_orm::DatabaseConnection;
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};

use super::desktop::DesktopView;
use crate::entities::agents::{self, STATUS_CONNECTED, STATUS_DISCONNECTED, STATUS_RUNNING};
use crate::integrations::agent::{AgentConnection, AgentError};
use crate::repositories;

const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Consecutive timeouts tolerated (keeping the last status) before the agent is reported
/// disconnected.
const TIMEOUT_RETRIES: u32 = 3;

/// The monitor was stopped: its agent is no longer registered with that identity.
#[derive(Debug, thiserror::Error)]
#[error("the monitor of agent {0} stopped")]
pub struct AgentGone(pub i32);

/// Result of the poll started as number `generation`.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentSnapshot {
    pub generation: u64,
    pub reachable: bool,
    pub busy: bool,
    pub details: Value,
}

impl AgentSnapshot {
    fn unreachable(generation: u64) -> Self {
        Self {
            generation,
            reachable: false,
            busy: false,
            details: agents::empty_status_details(),
        }
    }

    /// `desktop_active` is the state of the operating system session, when the orchestrator
    /// watches it: then the OS decides between connected and disconnected, and the agent only
    /// adds `running`. Without it, an agent that does not answer means disconnected.
    fn status(&self, desktop_active: Option<bool>) -> &'static str {
        match (desktop_active, self.reachable, self.busy) {
            (Some(false), _, _) | (None, false, _) => STATUS_DISCONNECTED,
            (_, true, true) => STATUS_RUNNING,
            _ => STATUS_CONNECTED,
        }
    }
}

pub struct AgentMonitor {
    pub agent_id: i32,
    pub domain: String,
    pub username: String,
    pub connection: AgentConnection,
    db: DatabaseConnection,
    desktop: Option<DesktopView>,
    generation: AtomicU64,
    wake: Notify,
    snapshot: watch::Sender<AgentSnapshot>,
}

impl AgentMonitor {
    pub fn new(
        agent_id: i32,
        domain: String,
        username: String,
        connection: AgentConnection,
        db: DatabaseConnection,
        desktop: Option<DesktopView>,
    ) -> Self {
        Self {
            agent_id,
            domain,
            username,
            connection,
            db,
            desktop,
            generation: AtomicU64::new(0),
            wake: Notify::new(),
            snapshot: watch::Sender::new(AgentSnapshot::unreachable(0)),
        }
    }

    /// Number of the last poll started.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn poll_now(&self) {
        self.wake.notify_one();
    }

    pub async fn run(&self) {
        let mut timeouts = 0;
        let mut written: Option<(&'static str, Value)> = None;
        loop {
            self.poll(&mut timeouts, &mut written).await;
            let _ = tokio::time::timeout(POLL_INTERVAL, self.wake.notified()).await;
        }
    }

    async fn poll(&self, timeouts: &mut u32, written: &mut Option<(&'static str, Value)>) {
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let snapshot = match self.connection.is_busy().await {
            Err(AgentError::Timeout(_)) => {
                *timeouts += 1;
                if *timeouts > TIMEOUT_RETRIES {
                    *timeouts = 0;
                    AgentSnapshot::unreachable(generation)
                } else {
                    AgentSnapshot {
                        generation,
                        ..self.snapshot.borrow().clone()
                    }
                }
            }
            Err(AgentError::Failed(_)) => {
                *timeouts = 0;
                AgentSnapshot::unreachable(generation)
            }
            Ok(status) => {
                *timeouts = 0;
                AgentSnapshot {
                    generation,
                    reachable: true,
                    busy: status.is_busy,
                    details: json!({
                        "test_case_id": status.test_case_id,
                        "test_case_name": status.test_case_name,
                    }),
                }
            }
        };
        self.write_status(&snapshot, written).await;
        self.snapshot.send_replace(snapshot);
    }

    async fn write_status(&self, snapshot: &AgentSnapshot, written: &mut Option<(&'static str, Value)>) {
        let desktop_active = self
            .desktop
            .as_ref()
            .map(|view| view.borrow().is_active(&self.domain, &self.username));
        let status = snapshot.status(desktop_active);
        if written
            .as_ref()
            .is_some_and(|(last_status, last_details)| *last_status == status && *last_details == snapshot.details)
        {
            return;
        }
        match repositories::agents::set_status(&self.db, &[self.agent_id], status, snapshot.details.clone()).await {
            Ok(()) => *written = Some((status, snapshot.details.clone())),
            Err(err) => tracing::error!("Unable to store the status of agent {}: {err}", self.agent_id),
        }
    }

    /// Wait for a poll started after `after_generation` finding the agent reachable and not busy.
    pub async fn wait_idle(&self, after_generation: u64) -> Result<(), AgentGone> {
        let mut receiver = self.snapshot.subscribe();
        receiver
            .wait_for(|s| s.generation > after_generation && s.reachable && !s.busy)
            .await
            .map_err(|_| AgentGone(self.agent_id))?;
        Ok(())
    }
}
