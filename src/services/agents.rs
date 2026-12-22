// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The agents of the public API (called "sessions" there), on the web server side.
//!
//! The RDP password is write-only: it goes to the orchestrator's secrets store inside the
//! database transaction, so a row is created only when its password was stored, and a GET only
//! ever shows a fixed mask.

use std::collections::{HashMap, HashSet};
use std::collections::hash_map::Entry;

use axum::http::StatusCode;
use sea_orm::{
    ActiveValue, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    TransactionTrait,
};
use serde_json::{Map, Value, json};

use crate::auth::{Principal, Role};
use crate::entities::{agents, tenants};
use crate::error::{AppError, AppResult, ValidationDetail};
use crate::integrations::agent::{AgentClient, AgentConnection};
use crate::internal_api::PresenceKind;
use crate::platform::identity::{self, NotForAgents};
use crate::repositories::{self, Changes, optional};
use crate::schemas::catalog::TestcaseOut;
use crate::schemas::common::masked;
use crate::schemas::lax::Patch;
use crate::schemas::sessions::{Control, SessionCreate, SessionOut, SessionTestcase, SessionUpdate};
use crate::webserver::orchestrator::OrchestratorClient;

/// A connection to the agent when it is registered (port and pinned certificate).
fn connection(agents: &AgentClient, agent: &agents::Model) -> Option<AgentConnection> {
    let port = agent.port.and_then(|port| u16::try_from(port).ok())?;
    let pin = agent.agent_certificate_sha256.as_deref()?;
    match agents.connect(port, pin) {
        Ok(connection) => Some(connection),
        Err(err) => {
            tracing::error!("Unable to prepare the connection to agent {}: {err}", agent.id);
            None
        }
    }
}

/// Add `test_case_list`: every test case of the agent's tenant, with its enabled flag.
async fn with_testcases(
    db: &impl ConnectionTrait,
    rows: Vec<agents::Model>,
    passwords: Option<&HashSet<i32>>,
) -> AppResult<Vec<SessionOut>> {
    let ids: Vec<i32> = rows.iter().map(|row| row.id).collect();
    let enabled = repositories::agents::enabled_pairs(db, &ids).await?;
    let mut by_tenant: HashMap<Option<i32>, Vec<TestcaseOut>> = HashMap::new();
    for row in &rows {
        if let Entry::Vacant(entry) = by_tenant.entry(row.tenant_id) {
            entry.insert(repositories::testcases::list_with_tags(db, row.tenant_id, None).await?);
        }
    }
    Ok(rows
        .into_iter()
        .map(|row| {
            let test_case_list = by_tenant
                .get(&row.tenant_id)
                .map(|testcases| {
                    testcases
                        .iter()
                        .map(|testcase| SessionTestcase {
                            id: testcase.id,
                            name: testcase.name.clone(),
                            enabled: enabled.contains(&(row.id, testcase.id)),
                            tags: testcase.tags.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            SessionOut {
                password: passwords.map(|stored| masked(stored.contains(&row.id))),
                id: row.id,
                domain: row.domain,
                username: row.username,
                width: row.width,
                height: row.height,
                control: row.control,
                scaling_factor: row.scaling_factor,
                testcase_waiting_period: row.testcase_waiting_period,
                session_waiting_period: row.agent_waiting_period,
                status: row.status,
                status_details: row.status_details,
                tenant_id: row.tenant_id,
                test_case_list,
            }
        })
        .collect())
}

pub async fn list_for_tenant(
    db: &DatabaseConnection,
    tenant: &tenants::Model,
    agent_id: Option<i32>,
) -> AppResult<Vec<SessionOut>> {
    let rows = repositories::agents::list(db, agent_id, Some(tenant.id)).await?;
    with_testcases(db, rows, None).await
}

/// `/super-admin/sessions`: the password field is the mask or `null`, never the value.
pub async fn list_with_password(
    db: &DatabaseConnection,
    orchestrator: &OrchestratorClient,
    agent_id: Option<i32>,
) -> AppResult<Vec<SessionOut>> {
    let rows = repositories::agents::list(db, agent_id, None).await?;
    let stored: HashSet<i32> = orchestrator.presence(PresenceKind::AgentPassword).await?.ids.into_iter().collect();
    with_testcases(db, rows, Some(&stored)).await
}

pub async fn create(
    db: &DatabaseConnection,
    orchestrator: &OrchestratorClient,
    tenant: &tenants::Model,
    payload: SessionCreate,
    allow_administrators: bool,
) -> AppResult<i32> {
    // The orchestrator never serves such an account: the session would stay disconnected
    // without a word. An account that the system does not know yet, or cannot tell about now,
    // is accepted.
    if let Some(username) = payload.username.clone() {
        let (domain, name) = (payload.domain.clone().unwrap_or_default(), username.clone());
        let refusal = tokio::task::spawn_blocking(move || identity::agent_account(&domain, &name, allow_administrators).err().and_then(|err| err.downcast::<NotForAgents>().ok()));
        if let Ok(Some(refusal)) = refusal.await {
            let message = match refusal {
                NotForAgents::NotAUser => {
                    "This account cannot be used for a session: it must be the account of a user (not a group, a service or the system), \
                     and its domain and its user name must be two plain names, the domain in its own field"
                }
                #[cfg(windows)]
                NotForAgents::Administrator => {
                    "This account cannot be used for a session: it is an administrator or a backup operator of the machine of the server, \
                     so its test cases could read what only the system may read. Use the account of a standard user that may log on \
                     through Remote Desktop. An administrator of the machine can allow such accounts with \"allow_administrators\" \
                     in the section \"agents\" of config.json"
                }
            };
            return Err(AppError::unprocessable(vec![ValidationDetail::new("value_error", vec![json!("body"), json!("username")], message, json!(username))]));
        }
    }
    let row = agents::ActiveModel {
        domain: optional(payload.domain),
        username: optional(payload.username),
        width: optional(payload.width),
        height: optional(payload.height),
        control: optional(payload.control.map(|control| Some(control.as_str().to_owned()))),
        scaling_factor: optional(payload.scaling_factor),
        testcase_waiting_period: optional(payload.testcase_waiting_period),
        agent_waiting_period: optional(payload.session_waiting_period),
        status: ActiveValue::Set(Some(agents::STATUS_DISCONNECTED.to_owned())),
        status_details: ActiveValue::Set(Some(agents::empty_status_details())),
        tenant_id: ActiveValue::Set(Some(tenant.id)),
        ..Default::default()
    };
    let transaction = db.begin().await?;
    let agent_id = agents::Entity::insert(row).exec(&transaction).await?.last_insert_id;
    if let Some(password) = payload.password.filter(|password| !password.is_empty()) {
        // Committed only when the orchestrator stored the password; otherwise the transaction is
        // rolled back when dropped.
        orchestrator.put_agent_password(agent_id, &password).await?;
    }
    transaction.commit().await?;
    orchestrator.agents_changed(None).await;
    Ok(agent_id)
}

pub async fn delete(
    db: &DatabaseConnection,
    orchestrator: &OrchestratorClient,
    tenant: &tenants::Model,
    agent_id: i32,
) -> AppResult<()> {
    let result = agents::Entity::delete_many()
        .filter(agents::Column::Id.eq(agent_id))
        .filter(agents::Column::TenantId.eq(tenant.id))
        .exec(db)
        .await?;
    if result.rows_affected == 0 {
        return Err(AppError::unauthorized());
    }
    // A failure leaves an orphan that the orchestrator deletes at its next cleanup.
    if let Err(err) = orchestrator.delete_agent_password(agent_id).await {
        tracing::error!("Unable to delete the password of agent {agent_id}: {err:#}");
    }
    orchestrator.agents_changed(None).await;
    Ok(())
}

/// Apply the update; the password goes to the orchestrator, never to the database.
pub async fn update(
    db: &DatabaseConnection,
    orchestrator: &OrchestratorClient,
    agents_client: &AgentClient,
    tenant: &tenants::Model,
    agent_id: i32,
    payload: SessionUpdate,
    principal: &Principal,
) -> AppResult<()> {
    if !payload.password.is_absent() && !principal.has_role(Role::Admin)? {
        return Err(AppError::unauthorized());
    }
    let control_sent = !payload.control.is_absent();
    let control = payload.control.as_ref().into_option().copied();
    let belongs = repositories::agents::get(db, agent_id).await?.is_some_and(|agent| agent.tenant_id == Some(tenant.id));
    if !belongs {
        // Nothing of the session of another tenant is written, not even links to test cases.
        return Err(AppError::not_found());
    }

    let transaction = db.begin().await?;
    if let Patch::Value(toggles) = &payload.test_case_list {
        let items: Vec<(i32, bool)> = toggles.iter().map(|toggle| (toggle.id, toggle.enabled)).collect();
        repositories::agents::set_testcases_enabled(&transaction, agent_id, &items, Some(tenant.id)).await?;
    }
    if matches!(control, Some(Control::Stop | Control::Break)) {
        interrupt_agent(&transaction, agents_client, tenant, agent_id, control).await?;
    }
    let changes = Changes::<agents::Entity>::default()
        .patch(agents::Column::Width, payload.width)
        .patch(agents::Column::Height, payload.height)
        .patch(
            agents::Column::Control,
            match payload.control {
                Patch::Absent => Patch::Absent,
                Patch::Null => Patch::Null,
                Patch::Value(control) => Patch::Value(control.as_str().to_owned()),
            },
        )
        .patch(agents::Column::ScalingFactor, payload.scaling_factor)
        .patch(agents::Column::TestcaseWaitingPeriod, payload.testcase_waiting_period)
        .patch(agents::Column::AgentWaitingPeriod, payload.session_waiting_period);
    if !changes.is_empty() {
        let filter = Condition::all()
            .add(agents::Column::Id.eq(agent_id))
            .add(agents::Column::TenantId.eq(tenant.id));
        changes.apply(&transaction, filter).await?;
    }
    match &payload.password {
        Patch::Absent => {}
        Patch::Value(password) if !password.is_empty() => orchestrator.put_agent_password(agent_id, password).await?,
        Patch::Value(_) | Patch::Null => orchestrator.delete_agent_password(agent_id).await?,
    }
    transaction.commit().await?;
    orchestrator.agents_changed(control_sent.then_some(agent_id)).await;
    Ok(())
}

async fn interrupt_agent(
    db: &impl ConnectionTrait,
    agents_client: &AgentClient,
    tenant: &tenants::Model,
    agent_id: i32,
    control: Option<Control>,
) -> AppResult<()> {
    let Some(agent) = repositories::agents::get(db, agent_id).await? else {
        return Ok(());
    };
    let Some(connection) = connection(agents_client, &agent).filter(|_| agent.tenant_id == Some(tenant.id)) else {
        return Ok(());
    };
    let result = match control {
        Some(Control::Stop) => connection.stop().await,
        _ => connection.break_run().await,
    };
    if let Err(err) = result {
        tracing::debug!("The agent {agent_id} did not answer to {control:?}: {err}");
    }
    Ok(())
}

fn screenshot_error(message: &str) -> AppError {
    AppError::api(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"result": "error", "message": message}),
    )
}

pub async fn screenshot(
    db: &DatabaseConnection,
    agents_client: &AgentClient,
    tenant: &tenants::Model,
    agent_id: i32,
    params: &[(&str, String)],
) -> AppResult<Map<String, Value>> {
    let agent = repositories::agents::get(db, agent_id).await?.filter(|agent| agent.tenant_id == Some(tenant.id));
    let Some(connection) = agent.as_ref().and_then(|agent| connection(agents_client, agent)) else {
        return Err(screenshot_error("session not connected"));
    };
    // The pinned certificate already proves that the answer comes from this agent.
    let result = connection
        .take_screen(params)
        .await
        .map_err(|err| AppError::Internal(anyhow::Error::new(err)))?;
    let Value::Object(mut result) = result else {
        return Err(AppError::Internal(anyhow::anyhow!("invalid response from take_screen_api")));
    };
    for key in ["scaling_factor", "domain", "username"] {
        result.remove(key);
    }
    Ok(result)
}
