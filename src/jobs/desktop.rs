// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Desktop sessions of the agents.
//!
//! - The **watcher** polls the operating system sessions and publishes them on a watch channel;
//!   the monitor and the supervisor derive `agents.status` from it.
//! - The **keeper** gives every licensed agent an RDP connection and the logon task that starts
//!   the agent program. It is the port of `CheckUsers` and `DoWork` of the old Windows service.
//!   Its periodic checks read the same watch channel; it queries the OS itself only right before
//!   it takes a desktop over. The RDP password is read from the secrets store at each connection
//!   and kept only in memory.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use sea_orm::DatabaseConnection;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::AgentsConfig;
use crate::desktop::logon_task::{self, Account, ClientLaunch};
use crate::desktop::rdp::{LOCAL_HOST, RdpConnection, RdpTarget};
use crate::desktop::{self, DesktopSnapshot, OsSession, SessionState};
use crate::entities::agents;
use crate::jobs::accounts::AccountCache;
use crate::license::LicenseService;
use crate::repositories;
use crate::schemas::sessions::Control;
use crate::secrets::{SecretKey, Secrets};

const WATCH_INTERVAL: Duration = Duration::from_secs(2);
/// How often the keeper reads the licensed sessions (`default_db_check_period` of the old service).
const RECONCILE_INTERVAL: Duration = Duration::from_secs(5);

/// The operating system sessions of the last poll.
pub type DesktopView = watch::Receiver<Arc<DesktopSnapshot>>;

async fn blocking<T: Send + 'static>(job: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(job).await?
}

/// Poll the operating system sessions until `shutdown`.
pub fn spawn_watcher(shutdown: CancellationToken) -> (DesktopView, JoinHandle<()>) {
    let (sender, view) = watch::channel(Arc::new(DesktopSnapshot::default()));
    let task = tokio::spawn(async move {
        let mut failing = false;
        loop {
            match blocking(desktop::list_sessions).await {
                Ok(sessions) => {
                    failing = false;
                    sender.send_if_modified(|current| {
                        let changed = current.sessions != sessions;
                        if changed {
                            *current = Arc::new(DesktopSnapshot { sessions });
                        }
                        changed
                    });
                }
                // Log only the first failure of a series: the poll runs every 2 seconds.
                Err(err) if !failing => {
                    failing = true;
                    tracing::error!(class_name = "DesktopWatcher", "Unable to list the desktop sessions: {err:#}");
                }
                Err(_) => {}
            }
            tokio::select! {
                () = shutdown.cancelled() => break,
                () = tokio::time::sleep(WATCH_INTERVAL) => {}
            }
        }
    });
    (view, task)
}

/// Log off every session of `account`, waiting for each logoff to finish.
async fn logoff_account(account: &Account) {
    let account = account.clone();
    let result = blocking(move || {
        for session in desktop::list_sessions()? {
            if session.is_account(&account.domain, &account.username) {
                desktop::logoff(session.id)?;
            }
        }
        Ok(())
    })
    .await;
    if let Err(err) = result {
        tracing::error!(class_name = "DesktopKeeper", "Logoff failed: {err:#}");
    }
}

async fn logoff_disconnected(sessions: &[OsSession], account: &Account) {
    for session in sessions {
        if session.state == SessionState::Disconnected && session.is_account(&account.domain, &account.username) {
            let id = session.id;
            if let Err(err) = blocking(move || desktop::logoff(id)).await {
                tracing::error!(class_name = "DesktopKeeper", "Logoff of the session of {account} failed: {err:#}");
            }
        }
    }
}

/// Sleep, or return `false` at once when `cancel` fires.
async fn sleep_or_cancel(duration: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! {
        () = cancel.cancelled() => false,
        () = tokio::time::sleep(duration) => true,
    }
}

struct Keeper {
    account: Account,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

impl Keeper {
    async fn stop(self) {
        self.cancel.cancel();
        let _ = self.task.await;
    }
}

pub struct DesktopKeeper {
    db: DatabaseConnection,
    secrets: Secrets,
    accounts: Arc<AccountCache>,
    license: Arc<LicenseService>,
    config: Arc<AgentsConfig>,
    launch: ClientLaunch,
    view: DesktopView,
    keepers: HashMap<i32, Keeper>,
}

impl DesktopKeeper {
    pub fn new(
        db: DatabaseConnection,
        secrets: Secrets,
        accounts: Arc<AccountCache>,
        license: Arc<LicenseService>,
        config: AgentsConfig,
        launch: ClientLaunch,
        view: DesktopView,
    ) -> Self {
        Self {
            db,
            secrets,
            accounts,
            license,
            config: Arc::new(config),
            launch,
            view,
            keepers: HashMap::new(),
        }
    }

    pub async fn run(mut self, shutdown: CancellationToken) {
        // The first successful pass rewrites the existing tasks, so a new `python_home` applies.
        let mut update_tasks = true;
        loop {
            match self.reconcile(update_tasks).await {
                Ok(tasks_synced) => update_tasks &= !tasks_synced,
                Err(err) => tracing::error!(class_name = "DesktopKeeper", "Session reconciliation failed: {err:#}"),
            }
            if !sleep_or_cancel(RECONCILE_INTERVAL, &shutdown).await {
                break;
            }
        }
        // As the old service did on stop: disconnect and log off every session it kept.
        for keeper in self.keepers.values() {
            keeper.cancel.cancel();
        }
        for (_, keeper) in self.keepers.drain() {
            let _ = keeper.task.await;
        }
    }

    /// Align keepers and logon tasks with the licensed sessions. Returns whether the logon tasks
    /// were synchronised.
    async fn reconcile(&mut self, update_tasks: bool) -> Result<bool> {
        // An invalid or expired license allows zero sessions.
        let licensed = self.license.state().licensed_sessions();
        // A row whose account no agent may use gets no logon task and no desktop.
        let mut rows = Vec::new();
        for row in repositories::agents::first(&self.db, licensed).await? {
            if !self.accounts.refused(&row.domain, &row.username).await {
                rows.push(row);
            }
        }
        let wanted: HashMap<i32, Account> = rows
            .iter()
            .map(|row| (row.id, Account { domain: row.domain.clone(), username: row.username.clone() }))
            .collect();

        let accounts: Vec<Account> = wanted.values().cloned().collect();
        let launch = self.launch.clone();
        let tasks_synced = match blocking(move || logon_task::sync(&accounts, &launch, update_tasks)).await {
            Ok(removed) => {
                // Users that lost their task (no longer licensed, deleted) lose their desktop too.
                for account in removed {
                    if !wanted.values().any(|a| a == &account) {
                        logoff_account(&account).await;
                    }
                }
                true
            }
            Err(err) => {
                tracing::error!(class_name = "DesktopKeeper", "Unable to update the logon tasks: {err:#}");
                false
            }
        };

        let stale: Vec<i32> = self
            .keepers
            .iter()
            .filter(|(id, keeper)| wanted.get(id) != Some(&keeper.account) || keeper.task.is_finished())
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            if let Some(keeper) = self.keepers.remove(&id) {
                keeper.stop().await;
            }
        }

        // New sessions start one after the other, `delay_start` apart, as in the old service.
        let mut delay = Duration::ZERO;
        for row in rows {
            if self.keepers.contains_key(&row.id) {
                continue;
            }
            let id = row.id;
            let cancel = CancellationToken::new();
            let account = Account { domain: row.domain.clone(), username: row.username.clone() };
            let task = tokio::spawn(keep_desktop(
                Context { db: self.db.clone(), secrets: self.secrets.clone(), config: Arc::clone(&self.config) },
                self.view.clone(),
                row,
                delay,
                cancel.clone(),
            ));
            self.keepers.insert(id, Keeper { account, cancel, task });
            delay += self.config.delay_start();
        }
        Ok(tasks_synced)
    }
}

fn target_of(account: &Account, agent: &agents::Model, password: String) -> RdpTarget {
    RdpTarget {
        host: LOCAL_HOST.to_owned(),
        domain: account.domain.clone(),
        username: account.username.clone(),
        password,
        width: u16::try_from(agent.width).unwrap_or(1280),
        height: u16::try_from(agent.height).unwrap_or(800),
        scaling_factor: u32::try_from(agent.scaling_factor).unwrap_or(0),
    }
}

struct Context {
    db: DatabaseConnection,
    secrets: Secrets,
    config: Arc<AgentsConfig>,
}

/// The RDP password of an agent, from the secrets store. A missing or unreadable one is logged
/// once, until it changes.
async fn rdp_password(secrets: &Secrets, agent: &agents::Model, reported: &mut bool) -> Option<String> {
    let problem = match secrets.get(SecretKey::AgentPassword(agent.id)).await {
        Ok(Some(password)) => {
            *reported = false;
            return Some(password.expose().to_owned());
        }
        Ok(None) => "no RDP password is stored for it".to_owned(),
        Err(err) => format!("its RDP password cannot be decrypted: {err:#}"),
    };
    if !*reported {
        *reported = true;
        tracing::error!(
            domain = agent.domain,
            username = agent.username,
            class_name = "DesktopKeeper",
            "Agent {} is not connected: {problem}. Set the password again through the API.",
            agent.id
        );
    }
    None
}

/// Keep the desktop of one agent connected until `cancel`, then disconnect and log it off.
async fn keep_desktop(context: Context, view: DesktopView, agent: agents::Model, delay: Duration, cancel: CancellationToken) {
    let Context { db, secrets, config } = context;
    let agent_id = agent.id;
    let account = Account { domain: agent.domain, username: agent.username };
    let attempts = config.check_attempts();
    let mut remaining = attempts;
    let mut connection: Option<RdpConnection> = None;
    let mut target: Option<RdpTarget> = None;
    let mut password_reported = false;

    if sleep_or_cancel(delay, &cancel).await {
        loop {
            let wait = if remaining == attempts { config.check_period() } else { config.retry_period() };
            if !sleep_or_cancel(wait, &cancel).await {
                break;
            }
            let row = match repositories::agents::get(&db, agent_id).await {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(err) => {
                    tracing::error!(class_name = "DesktopKeeper", "Unable to read agent {agent_id}: {err}");
                    continue;
                }
            };
            let Some(password) = rdp_password(&secrets, &row, &mut password_reported).await else {
                continue;
            };

            let wanted = target_of(&account, &row, password);
            if target.as_ref().is_some_and(|current| *current != wanted) {
                // Password, resolution or scaling changed: start again from a new logon.
                if let Some(current) = connection.take() {
                    current.close().await;
                }
                logoff_account(&account).await;
            }
            target = Some(wanted);

            if row.control.as_deref() == Some(Control::Stop.as_str()) {
                remaining = attempts;
                continue;
            }

            if view.borrow().is_active(&account.domain, &account.username) {
                // Connected: by the orchestrator or by a person. Either way, leave it alone.
                remaining = attempts;
                continue;
            }
            if remaining > 0 {
                // A person may be reconnecting: look again before taking the session over.
                remaining -= 1;
                continue;
            }

            // The takeover logs the user off: decide on a fresh list, not on a snapshot up to
            // 2 seconds old (or older, when the watcher keeps failing).
            let fresh = match blocking(desktop::list_sessions).await {
                Ok(sessions) => DesktopSnapshot { sessions },
                Err(err) => {
                    tracing::error!(class_name = "DesktopKeeper", "Unable to list the desktop sessions: {err:#}");
                    continue;
                }
            };
            if fresh.is_active(&account.domain, &account.username) {
                remaining = attempts;
                continue;
            }
            logoff_disconnected(&fresh.sessions, &account).await;
            // A connection that is no longer active is useless: drop it before the new one.
            connection = None;
            if let Some(target) = &target {
                match RdpConnection::start(target) {
                    Ok(started) => connection = Some(started),
                    Err(err) => tracing::error!(class_name = "DesktopKeeper", "Unable to connect {account}: {err:#}"),
                }
            }
            remaining = attempts;
        }
    }

    if let Some(current) = connection.take() {
        current.close().await;
    }
    logoff_account(&account).await;
}
