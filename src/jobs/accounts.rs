// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `domain\username` of the agents resolved to OS accounts (SID / uid), with a short cache: a
//! domain lookup can take a while, and the same accounts are resolved by every agent request and
//! every folder sync. An account that no agent may use (a group, a service, root) is not
//! resolved: its row gets no tenant folder, no key and no request.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::platform::identity::{self, AccountId, NotForAgents};

const FOUND_TTL: Duration = Duration::from_secs(600);
const MISSING_TTL: Duration = Duration::from_secs(60);

type Key = (String, String);

/// What the OS says about the account of a row.
#[derive(Clone)]
enum Lookup {
    Found(AccountId),
    /// The OS does not know it, or cannot say now (a domain controller that is away).
    Unknown,
    /// It exists, and no agent may use it.
    Refused,
}

#[derive(Default)]
pub struct AccountCache {
    entries: std::sync::Mutex<HashMap<Key, (Lookup, Instant)>>,
}

impl AccountCache {
    fn cached(&self, key: &Key) -> Option<Lookup> {
        let entries = self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (lookup, stored) = entries.get(key)?;
        let ttl = if matches!(lookup, Lookup::Found(_)) { FOUND_TTL } else { MISSING_TTL };
        (stored.elapsed() < ttl).then(|| lookup.clone())
    }

    /// The account of an agent, `None` when the OS does not know it or no agent may use it.
    pub async fn resolve(&self, domain: &str, username: &str) -> Option<AccountId> {
        match self.lookup(domain, username).await {
            Lookup::Found(account) => Some(account),
            Lookup::Unknown | Lookup::Refused => None,
        }
    }

    /// Whether the account exists and no agent may use it: its row gets no desktop either. An
    /// account that the OS does not know right now is not refused, so a domain controller that
    /// is away takes no desktop from its agents.
    pub async fn refused(&self, domain: &str, username: &str) -> bool {
        matches!(self.lookup(domain, username).await, Lookup::Refused)
    }

    async fn lookup(&self, domain: &str, username: &str) -> Lookup {
        let key = (domain.to_lowercase(), username.to_lowercase());
        if let Some(lookup) = self.cached(&key) {
            return lookup;
        }
        let (lookup_domain, lookup_user) = (domain.to_owned(), username.to_owned());
        let resolved = match tokio::task::spawn_blocking(move || identity::agent_account(&lookup_domain, &lookup_user)).await {
            Ok(Ok(account)) => Lookup::Found(account),
            Ok(Err(err)) => {
                tracing::error!(domain, username, class_name = "AccountCache", "Unable to resolve the agent account: {err:#}");
                if err.is::<NotForAgents>() { Lookup::Refused } else { Lookup::Unknown }
            }
            Err(err) => {
                tracing::error!("Account lookup task failed: {err}");
                Lookup::Unknown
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
