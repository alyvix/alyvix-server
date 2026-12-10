// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The secrets of the new test cases of a tenant. They are in the secrets store, which only the
//! orchestrator opens: one sealed entry for each tenant (`SecretKey::TenantSecrets`), a JSON
//! object of the values by name. The entry goes with its tenant, as the other values of the
//! folder of a tenant. Nothing here gives a value to anything but a run.

use std::collections::BTreeMap;

use anyhow::{Context, Result};

use crate::secrets::{SecretKey, SecretString, Secrets};

/// The most secrets of a tenant.
pub const COUNT_MAX: usize = 100;
/// The most bytes of the value of a secret.
pub const VALUE_MAX_BYTES: usize = 8192;
/// The most bytes of the name of a secret: 100 characters.
pub const NAME_MAX_BYTES: usize = 400;

fn read(entry: Option<SecretString>) -> Result<BTreeMap<String, SecretString>> {
    let Some(entry) = entry else {
        return Ok(BTreeMap::new());
    };
    // The error of the parser is left out: it may quote a value.
    let values: BTreeMap<String, String> = serde_json::from_str(entry.expose()).ok().context("the secrets of a tenant are not a JSON object of texts")?;
    Ok(values.into_iter().map(|(name, value)| (name, SecretString::new(value))).collect())
}

/// The entry for `values`; `None`, which deletes it, when there is none.
fn write(values: &BTreeMap<String, SecretString>) -> Result<Option<SecretString>> {
    if values.is_empty() {
        return Ok(None);
    }
    let plain: BTreeMap<&str, &str> = values.iter().map(|(name, value)| (name.as_str(), value.expose())).collect();
    Ok(Some(SecretString::new(serde_json::to_string(&plain)?)))
}

/// The values of the secrets of the tenant, by name, for its runs.
pub async fn values(secrets: &Secrets, tenant_id: i32) -> Result<BTreeMap<String, SecretString>> {
    read(secrets.get(SecretKey::TenantSecrets(tenant_id)).await?)
}

/// The names of the secrets of the tenant, in alphabetical order.
pub async fn names(secrets: &Secrets, tenant_id: i32) -> Result<Vec<String>> {
    Ok(values(secrets, tenant_id).await?.into_keys().collect())
}

/// Sets the value of a secret of the tenant. `false`: nothing changed, because the name is new and
/// the tenant has [`COUNT_MAX`] secrets already.
pub async fn put(secrets: &Secrets, tenant_id: i32, name: String, value: SecretString) -> Result<bool> {
    secrets
        .change(SecretKey::TenantSecrets(tenant_id), move |entry| {
            let mut values = read(entry)?;
            let room = values.len() < COUNT_MAX || values.contains_key(&name);
            if room {
                values.insert(name, value);
            }
            Ok((write(&values)?, room))
        })
        .await
}

/// Deletes a secret of the tenant. `false`: the tenant has no secret with the name.
pub async fn delete(secrets: &Secrets, tenant_id: i32, name: String) -> Result<bool> {
    secrets
        .change(SecretKey::TenantSecrets(tenant_id), move |entry| {
            let mut values = read(entry)?;
            let found = values.remove(&name).is_some();
            Ok((write(&values)?, found))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::testing::TempStore;

    #[tokio::test]
    async fn the_secrets_of_a_tenant_are_named_set_and_deleted_only_in_it() {
        let (folder, store) = TempStore::new();
        let secrets = Secrets::new(store);
        let (ours, others) = (3, 4);
        assert!(names(&secrets, ours).await.unwrap().is_empty());

        assert!(put(&secrets, ours, "password".to_owned(), SecretString::new("s3cret")).await.unwrap());
        assert!(put(&secrets, ours, "api_key".to_owned(), SecretString::new("k1")).await.unwrap());
        assert!(put(&secrets, ours, "api_key".to_owned(), SecretString::new("k2")).await.unwrap());
        assert_eq!(names(&secrets, ours).await.unwrap(), ["api_key", "password"]);
        let read = values(&secrets, ours).await.unwrap();
        assert_eq!((read["api_key"].expose(), read["password"].expose()), ("k2", "s3cret"));
        // The entry is sealed: the file does not hold a value.
        let file = std::fs::read_to_string(folder.0.join(format!("tenants/{ours}/secrets.enc"))).unwrap();
        assert!(!file.contains("s3cret") && !file.contains("password"));

        // Another tenant sees nothing of them, and deletes nothing.
        assert!(names(&secrets, others).await.unwrap().is_empty());
        assert!(!delete(&secrets, others, "password".to_owned()).await.unwrap());
        assert!(delete(&secrets, ours, "password".to_owned()).await.unwrap());
        assert!(!delete(&secrets, ours, "password".to_owned()).await.unwrap());
        assert_eq!(names(&secrets, ours).await.unwrap(), ["api_key"]);
        // The last one takes the entry with it.
        assert!(delete(&secrets, ours, "api_key".to_owned()).await.unwrap());
        assert!(!secrets.contains(SecretKey::TenantSecrets(ours)).await.unwrap());
    }

    #[tokio::test]
    async fn a_tenant_has_a_limited_number_of_secrets_and_changes_do_not_undo_each_other() {
        let (_folder, store) = TempStore::new();
        let secrets = Secrets::new(store);
        let changes = (0..COUNT_MAX).map(|number| {
            let secrets = secrets.clone();
            tokio::spawn(async move { put(&secrets, 1, format!("secret_{number}"), SecretString::new("value")).await.unwrap() })
        });
        for change in changes.collect::<Vec<_>>() {
            assert!(change.await.unwrap());
        }
        assert_eq!(names(&secrets, 1).await.unwrap().len(), COUNT_MAX);
        // One more is refused; a new value of one that is there is not.
        assert!(!put(&secrets, 1, "one_more".to_owned(), SecretString::new("value")).await.unwrap());
        assert!(put(&secrets, 1, "secret_0".to_owned(), SecretString::new("other")).await.unwrap());
        assert_eq!(values(&secrets, 1).await.unwrap()["secret_0"].expose(), "other");
    }
}
