// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Background jobs running for the whole life of the service.

pub mod accounts;
pub mod desktop;
pub mod folders;
mod monitor;
mod supervisor;
mod worker;

use std::future::Future;
use std::time::Duration;

use tokio::task::JoinHandle;

pub use supervisor::{AgentSupervisor, SupervisorHandle, WorkerContext};

/// Run `action` now and then every `interval`; a failing run is logged and does not stop the job.
pub fn spawn_periodic<F, Fut>(name: &'static str, interval: Duration, action: F) -> JoinHandle<()>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<()>> + Send,
{
    tokio::spawn(async move {
        loop {
            if let Err(err) = action().await {
                tracing::error!(class_name = name, "Job {name} failed: {err:#}");
            }
            tokio::time::sleep(interval).await;
        }
    })
}
