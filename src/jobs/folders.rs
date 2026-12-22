// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Tenant folders: `<test_case_path>/tenants/<tenant folder>`, plus
//! `tenants/generic` for the agents without a tenant. Each folder can be read and written only by
//! the accounts of that tenant's agents (and by Administrators / root).
//!
//! The sync runs at the orchestrator's start, after every change of agents or tenants, and every
//! 10 minutes. It re-applies the permissions of the whole folder each time, because a file moved
//! in keeps the permissions it had. A folder whose permissions cannot be set is not used: its test
//! cases do not run until the next successful sync.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder};

use super::accounts::AccountCache;
use crate::entities::{agents, tenants};
use crate::platform::acl;
use crate::platform::identity::AccountId;
use crate::services::files;

pub const TENANTS_FOLDER: &str = "tenants";
pub const GENERIC_FOLDER: &str = "generic";
const MAX_NAME: usize = 100;
const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
    "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// True when `name` names one folder inside another: no separator, no `..`, no root, no drive.
/// The names in the database are written by the web server too, and this job deletes, moves and
/// gives away what they name with the rights of the system.
fn one_folder(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!((parts.next(), parts.next()), (Some(Component::Normal(_)), None))
}

/// The folder name the database keeps for a tenant, when it can be used.
fn stored_folder(tenant: &tenants::Model) -> Option<&str> {
    let name = tenant.folder_name.as_deref()?;
    if one_folder(name) {
        return Some(name);
    }
    tracing::error!(
        class_name = "TenantFolders",
        "Tenant {} has the folder name \"{name}\" in the database, which is not the name of one folder: it is not used",
        tenant.id
    );
    None
}

/// A tenant name made safe as a folder name on Windows and Linux: no path separators, no `..`,
/// no characters Windows refuses, no reserved device names, no trailing dot or space, at most 100
/// characters. Anything else becomes `_`.
pub fn safe_folder_name(name: &str) -> String {
    let mut safe: String = name
        .chars()
        .map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .take(MAX_NAME)
        .collect();
    while safe.ends_with(['.', ' ']) {
        safe.pop();
    }
    let stem = safe.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    if safe.is_empty() || safe.chars().all(|c| c == '.') || RESERVED.contains(&stem.as_str()) {
        safe.insert(0, '_');
    }
    safe
}

/// Whether the API must refuse this tenant name (owner, 2026-11-24): `generic` is the folder of
/// the agents without a tenant.
pub fn is_reserved_tenant_name(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case(GENERIC_FOLDER)
}

/// The folder names of the tenants, by id: their own name made safe, or `<name>-<id>` when two
/// tenants end up with the same folder (compared without case, as Windows does).
fn choose_names(tenants: &[tenants::Model]) -> HashMap<i32, String> {
    let mut used: HashSet<String> = HashSet::from([GENERIC_FOLDER.to_owned()]);
    let mut names = HashMap::new();
    for tenant in tenants {
        if is_reserved_tenant_name(&tenant.name) {
            continue;
        }
        let mut name = safe_folder_name(&tenant.name);
        if used.contains(&name.to_lowercase()) {
            name = format!("{name}-{}", tenant.id);
        }
        used.insert(name.to_lowercase());
        names.insert(tenant.id, name);
    }
    names
}

/// One folder to prepare: where it is now (if elsewhere), where it must be, who may use it.
struct Plan {
    tenant_id: Option<i32>,
    label: String,
    sources: Vec<PathBuf>,
    target: PathBuf,
    accounts: Vec<AccountId>,
}

pub struct TenantFolders {
    root: Option<PathBuf>,
    ready: std::sync::RwLock<HashMap<Option<i32>, PathBuf>>,
    running: tokio::sync::Mutex<()>,
}

impl TenantFolders {
    pub fn new(testcase_path: &str) -> Self {
        Self {
            root: (!testcase_path.is_empty()).then(|| PathBuf::from(testcase_path)),
            ready: std::sync::RwLock::default(),
            running: tokio::sync::Mutex::new(()),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.root.is_some()
    }

    fn tenants_dir(&self) -> Option<PathBuf> {
        self.root.as_ref().map(|root| root.join(TENANTS_FOLDER))
    }

    /// The folder of a tenant (`None`: the generic one), only when the last sync could protect it.
    pub fn folder_of(&self, tenant_id: Option<i32>) -> Option<PathBuf> {
        self.ready.read().unwrap_or_else(std::sync::PoisonError::into_inner).get(&tenant_id).cloned()
    }

    pub async fn sync(&self, db: &DatabaseConnection, accounts: &AccountCache) -> Result<()> {
        let (Some(root), Some(tenants_dir)) = (self.root.clone(), self.tenants_dir()) else {
            return Ok(());
        };
        let _running = self.running.lock().await;
        let tenant_rows = tenants::Entity::find().order_by_asc(tenants::Column::Id).all(db).await?;
        let agent_rows = agents::Entity::find().order_by_asc(agents::Column::Id).all(db).await?;

        // Accounts per tenant; an account in two tenants is refused everywhere (the OS could not
        // tell the two apart).
        let mut by_tenant: HashMap<Option<i32>, Vec<AccountId>> = HashMap::new();
        let mut tenant_of: HashMap<AccountId, Option<i32>> = HashMap::new();
        let mut conflicting = HashSet::new();
        for agent in &agent_rows {
            let Some(account) = accounts.resolve(&agent.domain, &agent.username).await else {
                continue;
            };
            match tenant_of.get(&account) {
                Some(tenant) if *tenant != agent.tenant_id => {
                    tracing::error!(
                        domain = agent.domain,
                        username = agent.username,
                        class_name = "TenantFolders",
                        "The account of agent {} belongs to agents of two tenants: it gets no tenant folder",
                        agent.id
                    );
                    conflicting.insert(account.clone());
                }
                _ => {
                    tenant_of.insert(account.clone(), agent.tenant_id);
                }
            }
            by_tenant.entry(agent.tenant_id).or_default().push(account);
        }
        for list in by_tenant.values_mut() {
            list.retain(|account| !conflicting.contains(account));
            list.sort_by_key(ToString::to_string);
            list.dedup();
        }

        let names = choose_names(&tenant_rows);
        let mut plans = vec![Plan {
            tenant_id: None,
            label: "generic".to_owned(),
            sources: Vec::new(),
            target: tenants_dir.join(GENERIC_FOLDER),
            accounts: by_tenant.remove(&None).unwrap_or_default(),
        }];
        for tenant in &tenant_rows {
            let Some(name) = names.get(&tenant.id) else {
                tracing::error!(
                    class_name = "TenantFolders",
                    "Tenant {} is named \"{}\", reserved for the agents without a tenant: rename it to give it a folder",
                    tenant.id,
                    tenant.name
                );
                continue;
            };
            let mut sources = Vec::new();
            match (&tenant.folder_name, stored_folder(tenant)) {
                (Some(_), Some(current)) if current != name => sources.push(tenants_dir.join(current)),
                (Some(_), _) => {}
                // First sync after the upgrade: the folder of the previous versions, whose name
                // holds the name of the tenant as it is.
                (None, _) if one_folder(&format!("{}-{}", tenant.name, tenant.id)) => {
                    sources.push(files::tenant_folder(&root.to_string_lossy(), &tenant.name, tenant.id));
                }
                (None, _) => {}
            }
            plans.push(Plan {
                tenant_id: Some(tenant.id),
                label: format!("tenant {} ({})", tenant.id, tenant.name),
                sources,
                target: tenants_dir.join(name),
                accounts: by_tenant.remove(&Some(tenant.id)).unwrap_or_default(),
            });
        }

        let outcome = tokio::task::spawn_blocking(move || apply(&root, &tenants_dir, plans)).await??;

        for tenant in &tenant_rows {
            let (Some(name), Some(folder)) = (names.get(&tenant.id), outcome.get(&Some(tenant.id))) else {
                continue;
            };
            if folder.exists && tenant.folder_name.as_deref() != Some(name.as_str()) {
                tenants::Entity::update_many()
                    .col_expr(tenants::Column::FolderName, Expr::value(name.clone()))
                    .filter(tenants::Column::Id.eq(tenant.id))
                    .exec(db)
                    .await?;
            }
        }
        let ready = outcome.into_iter().filter(|(_, folder)| folder.ready).map(|(tenant, folder)| (tenant, folder.path)).collect();
        *self.ready.write().unwrap_or_else(std::sync::PoisonError::into_inner) = ready;
        Ok(())
    }

    /// Delete the folder of a tenant that is being deleted.
    pub async fn delete_folder(&self, db: &DatabaseConnection, tenant_id: i32) -> Result<()> {
        let Some(tenants_dir) = self.tenants_dir() else {
            return Ok(());
        };
        let _running = self.running.lock().await;
        let Some(tenant) = tenants::Entity::find_by_id(tenant_id).one(db).await? else {
            return Ok(());
        };
        self.ready.write().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&Some(tenant_id));
        if let Some(name) = stored_folder(&tenant) {
            files::remove_tree(tenants_dir.join(name)).await?;
        }
        Ok(())
    }

    /// The test case files of a tenant folder (the web server cannot read it).
    pub async fn testcase_filenames(&self, db: &DatabaseConnection, tenant_id: i32) -> Result<Vec<String>> {
        let Some(tenants_dir) = self.tenants_dir() else {
            return Ok(Vec::new());
        };
        let Some(tenant) = tenants::Entity::find_by_id(tenant_id).one(db).await? else {
            return Ok(Vec::new());
        };
        let Some(name) = stored_folder(&tenant) else {
            return Ok(Vec::new());
        };
        let folder = tenants_dir.join(name);
        if !folder.is_dir() {
            return Ok(Vec::new());
        }
        files::list_testcase_filenames(folder).await
    }
}

/// What the sync did with one folder.
struct Folder {
    path: PathBuf,
    /// The folder is in place (possibly without permissions).
    exists: bool,
    /// The folder is in place and protected: its test cases may run.
    ready: bool,
}

/// Blocking part of the sync: folders, moves and permissions.
fn apply(root: &Path, tenants_dir: &Path, plans: Vec<Plan>) -> Result<HashMap<Option<i32>, Folder>> {
    std::fs::create_dir_all(tenants_dir).with_context(|| format!("create {}", tenants_dir.display()))?;
    acl::traverse_only(root)?;
    acl::traverse_only(tenants_dir)?;
    let mut outcome = HashMap::new();
    for plan in plans {
        let ready = prepare(&plan);
        let exists = plan.target.is_dir();
        outcome.insert(plan.tenant_id, Folder { path: plan.target, exists, ready });
    }
    Ok(outcome)
}

/// Move the old folder into place if needed, create it, protect it. `true` when it may be used.
fn prepare(plan: &Plan) -> bool {
    for source in &plan.sources {
        if !source.is_dir() {
            continue;
        }
        if plan.target.exists() {
            tracing::error!(
                class_name = "TenantFolders",
                "{}: both {} and {} exist; move the test cases by hand, the tenant waits until then",
                plan.label,
                source.display(),
                plan.target.display()
            );
            return false;
        }
        if let Err(err) = std::fs::rename(source, &plan.target) {
            tracing::error!(class_name = "TenantFolders", "{}: cannot move {}: {err}", plan.label, source.display());
            return false;
        }
        tracing::info!("{}: moved {} to {}", plan.label, source.display(), plan.target.display());
    }
    if let Err(err) = std::fs::create_dir_all(&plan.target) {
        tracing::error!(class_name = "TenantFolders", "{}: cannot create {}: {err}", plan.label, plan.target.display());
        return false;
    }
    match acl::tenant_folder(&plan.target, &plan.accounts) {
        Ok(()) => true,
        Err(err) => {
            tracing::error!(
                class_name = "TenantFolders",
                "{}: the permissions of {} cannot be set, its test cases do not run: {err:#}",
                plan.label,
                plan.target.display()
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tenant(id: i32, name: &str) -> tenants::Model {
        tenants::Model { id, name: name.to_owned(), description: None, folder_name: None, storage_quota_mb: None, storage_used_bytes: 0 }
    }

    #[test]
    fn a_stored_name_is_used_only_when_it_names_one_folder() {
        for name in ["Acme", ".._.._etc", "a b", "Acme-3"] {
            assert!(one_folder(name), "{name}");
        }
        for name in ["", ".", "..", "../secrets", "a/b", "/etc", "tenants/../../secrets"] {
            assert!(!one_folder(name), "{name}");
        }
        #[cfg(windows)]
        for name in [r"..\secrets", r"a\b", r"C:\Windows", "C:x", r"\\host\share"] {
            assert!(!one_folder(name), "{name}");
        }
        let mut row = tenant(1, "Acme");
        row.folder_name = Some("../secrets".to_owned());
        assert_eq!(stored_folder(&row), None);
        row.folder_name = Some("Acme".to_owned());
        assert_eq!(stored_folder(&row), Some("Acme"));
    }

    #[test]
    fn folder_names_are_safe() {
        assert_eq!(safe_folder_name("Acme"), "Acme");
        assert_eq!(safe_folder_name("../../etc"), ".._.._etc");
        assert_eq!(safe_folder_name("a/b\\c:d"), "a_b_c_d");
        assert_eq!(safe_folder_name("trailing. "), "trailing");
        assert_eq!(safe_folder_name("con"), "_con");
        assert_eq!(safe_folder_name("COM1.txt"), "_COM1.txt");
        assert_eq!(safe_folder_name(".."), "_");
        assert_eq!(safe_folder_name(""), "_");
        assert_eq!(safe_folder_name(&"x".repeat(150)).len(), MAX_NAME);
        assert!(is_reserved_tenant_name(" Generic "));
    }

    #[test]
    fn colliding_names_get_the_id() {
        let names = choose_names(&[tenant(1, "Acme"), tenant(2, "ACME"), tenant(3, "generic"), tenant(4, "a/b")]);
        assert_eq!(names[&1], "Acme");
        assert_eq!(names[&2], "ACME-2");
        assert!(!names.contains_key(&3));
        assert_eq!(names[&4], "a_b");
    }
}
