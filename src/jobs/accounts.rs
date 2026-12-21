// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `domain\username` of the agents resolved to OS accounts (SID / uid), with a short cache: a
//! domain lookup can take a while, and the same accounts are resolved by every agent request and
//! every folder sync. An account that no agent may use (a group, a service, root) is not
//! resolved: its row gets no tenant folder, no key and no request.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::platform::identity::{self, AccountId};

const FOUND_TTL: Duration = Duration::from_secs(600);
const MISSING_TTL: Duration = Duration::from_secs(60);

type Key = (String, String);

#[derive(Default)]
pub struct AccountCache {
    entries: std::sync::Mutex<HashMap<Key, (Option<AccountId>, Instant)>>,
}

impl AccountCache {
    fn cached(&self, key: &Key) -> Option<Option<AccountId>> {
        let entries = self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (account, stored) = entries.get(key)?;
        let ttl = if account.is_some() { FOUND_TTL } else { MISSING_TTL };
        (stored.elapsed() < ttl).then(|| account.clone())
    }

    /// The account of an agent, `None` when the OS does not know it.
    pub async fn resolve(&self, domain: &str, username: &str) -> Option<AccountId> {
        let key = (domain.to_lowercase(), username.to_lowercase());
        if let Some(account) = self.cached(&key) {
            return account;
        }
        let (lookup_domain, lookup_user) = (domain.to_owned(), username.to_owned());
        let resolved = match tokio::task::spawn_blocking(move || identity::agent_account(&lookup_domain, &lookup_user)).await {
            Ok(Ok(account)) => Some(account),
            Ok(Err(err)) => {
                tracing::error!(domain, username, class_name = "AccountCache", "Unable to resolve the agent account: {err:#}");
                None
            }
            Err(err) => {
                tracing::error!("Account lookup task failed: {err}");
                None
            }
        };
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, (resolved.clone(), Instant::now()));
        resolved
    }

    /// Forget everything: an agent was created or changed.
    pub fn clear(&self) {
        self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }
}
