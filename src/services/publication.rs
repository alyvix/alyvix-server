// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Forwarding of the stored measures to the NATS and OpenTelemetry channels of the agent's tenant,
//! and of the stored runs of the new test cases to the channels of the tenant of the run.
//!
//! Publications run as background tasks, after the measures are committed: they never delay nor
//! fail the agent request or the storing of a run. Pending tasks are awaited (with a timeout) at
//! shutdown. The tenant is the one of the agent that the orchestrator identified, or the one of
//! the run, never a value of the measures.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::future::join_all;
use sea_orm::DatabaseConnection;
use serde_json::{Map, Value};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::alpha::publication::{self, StoredRun, line_protocol_v2};
use crate::entities::open_telemetry;
use crate::integrations::nats::{NatsChannel, NatsPublisher};
use crate::integrations::otel::{OtelChannel, OtelExporter};
use crate::repositories;
use crate::secrets::{SecretKey, Secrets};

const DRAIN_TIMEOUT: Duration = Duration::from_secs(15);
/// The longest time the publication of a run may take, the reading of the database included:
/// each channel has a shorter timeout of its own.
const RUN_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct MeasuresPublisher {
    db: DatabaseConnection,
    secrets: Secrets,
    nats: Arc<NatsPublisher>,
    otel: Arc<OtelExporter>,
    tasks: TaskTracker,
}

impl MeasuresPublisher {
    pub fn new(db: DatabaseConnection, secrets: Secrets, nats: Arc<NatsPublisher>, otel: Arc<OtelExporter>) -> Self {
        Self {
            db,
            secrets,
            nats,
            otel,
            tasks: TaskTracker::new(),
        }
    }

    pub fn schedule(&self, tenant_id: Option<i32>, performances: Vec<Map<String, Value>>, test_case_start_ns: i64) {
        let Some(tenant_id) = tenant_id.filter(|_| !performances.is_empty()) else {
            return;
        };
        let publisher = self.clone();
        self.tasks.spawn(async move {
            if let Err(err) = publisher.publish(tenant_id, &performances, test_case_start_ns).await {
                tracing::error!("Unable to publish the measures: {err:#}");
            }
        });
    }

    /// A channel row with its credentials from the secrets store.
    async fn with_credentials(&self, row: open_telemetry::Model) -> Result<OtelChannel> {
        let id = row.id;
        let read = |key: SecretKey| async move {
            self.secrets.get(key).await?.with_context(|| format!("OTEL channel {id}: {} is not stored", key.path()))
        };
        // The endpoint is a column that the web server writes: the credentials go only to the
        // one they were given for.
        let bound = self.secrets.get(SecretKey::OtelEndpoint(id)).await?;
        anyhow::ensure!(
            bound.is_some_and(|bound| bound.expose() == row.endpoint),
            "OTEL channel {id}: its endpoint is not the one that its credentials were given for, so nothing is sent to it. \
             Save the channel again with its authorization header and its tenant secret"
        );
        Ok(OtelChannel {
            authorization_header: read(SecretKey::OtelAuthorization(id)).await?,
            tenant_secret: read(SecretKey::OtelTenantSecret(id)).await?,
            ca_certificate: read(SecretKey::OtelCaCertificate(id)).await?,
            id,
            service_name: row.service_name,
            deployment_environment: row.deployment_environment,
            endpoint: row.endpoint,
        })
    }

    /// The channels of a tenant. An OpenTelemetry channel whose credentials cannot be read is
    /// logged and left out.
    async fn channels(&self, tenant_id: i32) -> Result<(Vec<NatsChannel>, Vec<OtelChannel>)> {
        let nats_channels = repositories::channels::nats_for_tenant(&self.db, tenant_id).await?;
        let mut otel_channels = Vec::new();
        for row in repositories::channels::otel_for_tenant(&self.db, tenant_id).await? {
            match self.with_credentials(row).await {
                Ok(channel) => otel_channels.push(channel),
                Err(err) => tracing::error!("{err:#}"),
            }
        }
        Ok((nats_channels, otel_channels))
    }

    async fn publish(&self, tenant_id: i32, performances: &[Map<String, Value>], test_case_start_ns: i64) -> Result<()> {
        let (nats_channels, otel_channels) = self.channels(tenant_id).await?;
        futures_util::future::join(
            join_all(nats_channels.iter().map(|channel| self.nats.publish(channel, performances))),
            join_all(
                otel_channels
                    .iter()
                    .map(|channel| self.otel.export(channel, performances, test_case_start_ns)),
            ),
        )
        .await;
        Ok(())
    }

    /// Publishes a stored run of the new test cases in a task of its own: the job that stores the
    /// runs never waits for it, and the task ends within [`RUN_TIMEOUT`].
    pub fn schedule_run(&self, tenant_id: i32, run_id: Uuid) {
        let publisher = self.clone();
        self.tasks.spawn(async move {
            match tokio::time::timeout(RUN_TIMEOUT, publisher.publish_run(tenant_id, run_id)).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => tracing::error!("Unable to publish the run {run_id}: {err:#}"),
                Err(_) => tracing::error!("The publication of the run {run_id} did not end within {} seconds", RUN_TIMEOUT.as_secs()),
            }
        });
    }

    async fn publish_run(&self, tenant_id: i32, run_id: Uuid) -> Result<()> {
        let (nats_channels, otel_channels) = self.channels(tenant_id).await?;
        if nats_channels.is_empty() && otel_channels.is_empty() {
            return Ok(());
        }
        let run = StoredRun::read(&self.db, tenant_id, run_id).await?.context("the run is not in the database")?;
        let lines = line_protocol_v2(&run);
        futures_util::future::join(
            join_all(nats_channels.iter().map(|channel| self.nats.publish_v2(channel, lines.clone()))),
            join_all(otel_channels.iter().map(|channel| publication::export(&self.otel, channel, &run))),
        )
        .await;
        Ok(())
    }

    /// Wait for the pending publications, at most [`DRAIN_TIMEOUT`].
    pub async fn drain(&self) {
        self.tasks.close();
        if tokio::time::timeout(DRAIN_TIMEOUT, self.tasks.wait()).await.is_err() {
            tracing::error!("Some measures were not published before the shutdown");
        }
    }
}
