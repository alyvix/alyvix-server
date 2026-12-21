// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The secrets store: RDP passwords, test case keys, channel
//! credentials, the internal CA key and the database password.
//!
//! One file per value under `secrets/`, readable only by SYSTEM and Administrators (Linux: root).
//! Each file holds one line, `alyvix-secret:v1:<key id>:<base64(nonce || ciphertext || tag)>`,
//! encrypted with AES-256-GCM under the master key. The value's relative path is the associated
//! data, so a file copied over another one (agent 12's password over agent 13's) does not decrypt.
//!
//! Only the orchestrator and the admin commands open the store. Every method is blocking: async
//! code goes through [`Secrets`].

mod master_key;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use rand::RngCore;

use crate::platform::acl;
use crate::platform::files::{remove_leftover, write_atomic};
pub use master_key::MasterKey;
#[cfg(windows)]
pub(crate) use master_key::dpapi;

const ENVELOPE_PREFIX: &str = "alyvix-secret:v1:";
const NONCE_LEN: usize = 12;
const EXTENSION: &str = "enc";
const MASTER_KEY_FILE: &str = "master.key";
/// Written by `--new-master-key` before the files are re-encrypted; see [`SecretStore::rotate`].
const NEXT_MASTER_KEY_FILE: &str = "master.key.next";

/// A secret in memory. `Debug` and `Display` never print it.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("\"********\"")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("********")
    }
}

/// Owner of a test case key: the generic key of the old API, or one tenant (v7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyOwner {
    Generic,
    Tenant(i32),
}

/// Every value the store can hold. The rest of the code names a value only through this type,
/// never through a free path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretKey {
    DatabasePassword,
    AgentPassword(i32),
    TestcaseKey(KeyOwner),
    /// The secrets of the new test cases of a tenant: one JSON object of the values by name.
    TenantSecrets(i32),
    OtelAuthorization(i32),
    OtelTenantSecret(i32),
    OtelCaCertificate(i32),
    /// The endpoint that the credentials of the channel were given for. It is no secret: it is
    /// kept here because the web server writes the column of the database and not the store.
    OtelEndpoint(i32),
    NatsCa(i32),
    NatsCertificate(i32),
    NatsKey(i32),
    InternalCaKey,
    AuditWebhookAuthorization,
}

/// The families of values that belong to a database row, for the orphan cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Agents,
    Tenants,
    Otel,
    Nats,
}

impl Family {
    fn folder(self) -> &'static str {
        match self {
            Self::Agents => "agents",
            Self::Tenants => "tenants",
            Self::Otel => "otel",
            Self::Nats => "nats",
        }
    }
}

impl SecretKey {
    /// Relative path without extension, also the associated data of the encryption.
    pub fn path(self) -> String {
        match self {
            Self::DatabasePassword => "database/password".to_owned(),
            Self::AgentPassword(id) => format!("agents/{id}/password"),
            Self::TestcaseKey(KeyOwner::Generic) => "tenants/generic/private_key".to_owned(),
            Self::TestcaseKey(KeyOwner::Tenant(id)) => format!("tenants/{id}/private_key"),
            Self::TenantSecrets(id) => format!("tenants/{id}/secrets"),
            Self::OtelAuthorization(id) => format!("otel/{id}/authorization_header"),
            Self::OtelTenantSecret(id) => format!("otel/{id}/tenant_secret"),
            Self::OtelCaCertificate(id) => format!("otel/{id}/ca_certificate"),
            Self::OtelEndpoint(id) => format!("otel/{id}/endpoint"),
            Self::NatsCa(id) => format!("nats/{id}/ca"),
            Self::NatsCertificate(id) => format!("nats/{id}/certificate"),
            Self::NatsKey(id) => format!("nats/{id}/key"),
            Self::InternalCaKey => "pki/internal_ca.key".to_owned(),
            Self::AuditWebhookAuthorization => "audit/webhook_authorization".to_owned(),
        }
    }

    /// The inverse of [`SecretKey::path`].
    pub fn parse(path: &str) -> Option<Self> {
        let parts: Vec<&str> = path.split('/').collect();
        let id = |text: &str| text.parse::<i32>().ok();
        Some(match parts.as_slice() {
            ["database", "password"] => Self::DatabasePassword,
            ["agents", agent, "password"] => Self::AgentPassword(id(agent)?),
            ["tenants", "generic", "private_key"] => Self::TestcaseKey(KeyOwner::Generic),
            ["tenants", tenant, "private_key"] => Self::TestcaseKey(KeyOwner::Tenant(id(tenant)?)),
            ["tenants", tenant, "secrets"] => Self::TenantSecrets(id(tenant)?),
            ["otel", channel, "authorization_header"] => Self::OtelAuthorization(id(channel)?),
            ["otel", channel, "tenant_secret"] => Self::OtelTenantSecret(id(channel)?),
            ["otel", channel, "ca_certificate"] => Self::OtelCaCertificate(id(channel)?),
            ["otel", channel, "endpoint"] => Self::OtelEndpoint(id(channel)?),
            ["nats", channel, "ca"] => Self::NatsCa(id(channel)?),
            ["nats", channel, "certificate"] => Self::NatsCertificate(id(channel)?),
            ["nats", channel, "key"] => Self::NatsKey(id(channel)?),
            ["pki", "internal_ca.key"] => Self::InternalCaKey,
            ["audit", "webhook_authorization"] => Self::AuditWebhookAuthorization,
            _ => return None,
        })
    }

    /// The key of a file of the store, from its relative path without the extension. The file
    /// name is the path with its extension replaced, so the file of `pki/internal_ca.key` has
    /// lost its `.key`.
    fn of_file(relative: &str) -> Option<Self> {
        if relative == "pki/internal_ca" { Some(Self::InternalCaKey) } else { Self::parse(relative) }
    }
}

pub struct SecretStore {
    root: PathBuf,
    /// The key that encrypts; `others` only decrypt (an interrupted rotation, see `rotate`).
    primary: MasterKey,
    others: Vec<MasterKey>,
}

impl fmt::Debug for SecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretStore").field("root", &self.root).field("key", &self.primary.id).finish_non_exhaustive()
    }
}

impl SecretStore {
    /// Open the store at `root`. With `create`, a missing folder and master key are created (first
    /// start of the orchestrator); otherwise they must exist (admin commands).
    pub fn open(root: &Path, create: bool) -> Result<Self> {
        let key_file = root.join(MASTER_KEY_FILE);
        if create {
            std::fs::create_dir_all(root).with_context(|| format!("create {}", root.display()))?;
            acl::private(root)?;
            if !key_file.exists() {
                MasterKey::generate().save(&key_file)?;
                acl::private(root)?;
                tracing::info!("Created the master key of the secrets store");
            }
        } else if !key_file.is_file() {
            bail!("no secrets store in {}: start the Alyvix Orchestrator once first", root.display());
        }
        remove_leftover(&key_file);
        let primary = MasterKey::load(&key_file)?;
        let next_file = root.join(NEXT_MASTER_KEY_FILE);
        let others = if next_file.is_file() { vec![MasterKey::load(&next_file)?] } else { Vec::new() };
        Ok(Self { root: root.to_path_buf(), primary, others })
    }

    fn file(&self, key: SecretKey) -> PathBuf {
        let mut path = self.root.join(key.path());
        path.set_extension(EXTENSION);
        path
    }

    fn key_by_id(&self, id: &str) -> Option<&MasterKey> {
        std::iter::once(&self.primary).chain(&self.others).find(|key| key.id == id)
    }

    /// Encrypt `value` with `aad` as associated data: the text stored in a file, or in
    /// `config.json` as `encrypted_password`.
    pub fn seal(&self, aad: &str, value: &str) -> Result<String> {
        seal_with(&self.primary, aad, value)
    }

    /// The inverse of [`SecretStore::seal`].
    pub fn unseal(&self, aad: &str, text: &str) -> Result<SecretString> {
        let rest = text.trim().strip_prefix(ENVELOPE_PREFIX).context("not an encrypted value")?;
        let (id, encoded) = rest.split_once(':').context("not an encrypted value")?;
        let key = self
            .key_by_id(id)
            .with_context(|| format!("encrypted with another master key ({id}): restore that key or set the value again"))?;
        let data = BASE64.decode(encoded).context("the encrypted value is damaged")?;
        if data.len() < NONCE_LEN {
            bail!("the encrypted value is truncated");
        }
        let (nonce, ciphertext) = data.split_at(NONCE_LEN);
        let cipher = Aes256Gcm::new_from_slice(&key.bytes).map_err(|_| anyhow!("invalid master key"))?;
        let nonce: [u8; NONCE_LEN] = nonce.try_into().map_err(|_| anyhow!("invalid nonce"))?;
        let plain = cipher
            .decrypt(&Nonce::from(nonce), Payload { msg: ciphertext, aad: aad.as_bytes() })
            .map_err(|_| anyhow!("the value does not decrypt: the file is damaged or belongs to another value"))?;
        Ok(SecretString(String::from_utf8(plain).context("the value is not text")?))
    }

    /// `None` when no value is stored; an error when one is stored but cannot be decrypted.
    pub fn get(&self, key: SecretKey) -> Result<Option<SecretString>> {
        let file = self.file(key);
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("read {}", file.display())),
        };
        self.unseal(&key.path(), &text).map(Some).with_context(|| format!("secret {}", key.path()))
    }

    pub fn contains(&self, key: SecretKey) -> bool {
        self.file(key).is_file()
    }

    pub fn put(&self, key: SecretKey, value: &str) -> Result<()> {
        let file = self.file(key);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let sealed = self.seal(&key.path(), value)?;
        // New files inherit the folder's permissions on Windows and are created 0600 on Linux.
        write_atomic(&file, format!("{sealed}\n").as_bytes())
    }

    pub fn delete(&self, key: SecretKey) -> Result<()> {
        let file = self.file(key);
        match std::fs::remove_file(&file) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                Err(err).with_context(|| format!("delete {}", file.display()))
            }
            _ => Ok(()),
        }
    }

    /// Every stored value, as keys (an unknown file is skipped).
    pub fn list(&self) -> Result<Vec<SecretKey>> {
        let mut keys = Vec::new();
        let mut stack = vec![self.root.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
                let path = entry?.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == EXTENSION) {
                    let relative = path.strip_prefix(&self.root).unwrap_or(&path).with_extension("");
                    let relative = relative.to_string_lossy().replace('\\', "/");
                    keys.extend(SecretKey::of_file(&relative));
                }
            }
        }
        keys.sort_by_key(|key| key.path());
        Ok(keys)
    }

    /// The ids that have a folder in `family` (`tenants/generic` is not an id).
    pub fn ids(&self, family: Family) -> Result<Vec<i32>> {
        let dir = self.root.join(family.folder());
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err).with_context(|| format!("read {}", dir.display())),
        };
        let mut ids: Vec<i32> = entries
            .flatten()
            .filter_map(|entry| entry.file_name().to_str().and_then(|name| name.parse().ok()))
            .collect();
        ids.sort_unstable();
        Ok(ids)
    }

    /// Delete every value of `family` whose id is not in `existing` (the row was deleted).
    pub fn remove_orphans(&self, family: Family, existing: &[i32]) -> Result<Vec<i32>> {
        let mut removed = Vec::new();
        for id in self.ids(family)? {
            if !existing.contains(&id) {
                let dir = self.root.join(family.folder()).join(id.to_string());
                std::fs::remove_dir_all(&dir).with_context(|| format!("delete {}", dir.display()))?;
                removed.push(id);
            }
        }
        Ok(removed)
    }

    /// Re-encrypt every value under a new master key (`--new-master-key`). The new key is written
    /// as `master.key.next` first: if the process stops halfway, the next `open` knows both keys
    /// and the command can simply be run again.
    pub fn rotate(&mut self, also: &mut dyn FnMut(&MasterKey, &SecretStore) -> Result<()>) -> Result<String> {
        let next_file = self.root.join(NEXT_MASTER_KEY_FILE);
        let next = match self.others.pop() {
            Some(existing) => existing,
            None => {
                let key = MasterKey::generate();
                key.save(&next_file)?;
                key
            }
        };
        let keys = self.list()?;
        let values: Vec<(SecretKey, SecretString)> =
            keys.into_iter().map(|key| Ok((key, self.get(key)?.context("value vanished")?))).collect::<Result<_>>()?;
        for (key, value) in &values {
            let sealed = seal_with(&next, &key.path(), value.expose())?;
            write_atomic(&self.file(*key), format!("{sealed}\n").as_bytes())?;
        }
        also(&next, self)?;
        let key_file = self.root.join(MASTER_KEY_FILE);
        // Both files are inside the store folder, so the moved file keeps the folder's permissions.
        std::fs::rename(&next_file, &key_file).with_context(|| format!("replace {}", key_file.display()))?;
        let id = next.id.clone();
        self.primary = next;
        Ok(id)
    }
}

/// Encrypt with a given master key (the next one, during a rotation).
pub fn seal_with(key: &MasterKey, aad: &str, value: &str) -> Result<String> {
    let cipher = Aes256Gcm::new_from_slice(&key.bytes).map_err(|_| anyhow!("invalid master key"))?;
    let mut nonce = [0u8; NONCE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let ciphertext = cipher
        .encrypt(&Nonce::from(nonce), Payload { msg: value.as_bytes(), aad: aad.as_bytes() })
        .map_err(|_| anyhow!("encryption failed"))?;
    let mut data = nonce.to_vec();
    data.extend_from_slice(&ciphertext);
    Ok(format!("{ENVELOPE_PREFIX}{}:{}", key.id, BASE64.encode(data)))
}

/// The store shared by the async tasks of the orchestrator; every call runs on the blocking pool.
#[derive(Clone, Debug)]
pub struct Secrets {
    store: Arc<SecretStore>,
    /// Held by [`Secrets::change`] from its read to its write.
    changing: Arc<Mutex<()>>,
}

impl Secrets {
    pub fn new(store: SecretStore) -> Self {
        Self { store: Arc::new(store), changing: Arc::default() }
    }

    async fn run<T: Send + 'static>(&self, job: impl FnOnce(&SecretStore) -> Result<T> + Send + 'static) -> Result<T> {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || job(&store)).await.context("secrets task panicked")?
    }

    /// Reads a value, gives it to `change`, and stores what `change` gives back (`None` deletes
    /// the value). One change at a time, so that two changes of the same value do not undo each
    /// other.
    pub async fn change<T: Send + 'static>(&self, key: SecretKey, change: impl FnOnce(Option<SecretString>) -> Result<(Option<SecretString>, T)> + Send + 'static) -> Result<T> {
        let changing = Arc::clone(&self.changing);
        self.run(move |store| {
            // A change that panicked wrote nothing: the value is still whole.
            let _one_at_a_time = changing.lock().unwrap_or_else(PoisonError::into_inner);
            let (value, answer) = change(store.get(key)?)?;
            match value {
                Some(value) => store.put(key, value.expose())?,
                None => store.delete(key)?,
            }
            Ok(answer)
        })
        .await
    }

    pub async fn get(&self, key: SecretKey) -> Result<Option<SecretString>> {
        self.run(move |store| store.get(key)).await
    }

    pub async fn put(&self, key: SecretKey, value: SecretString) -> Result<()> {
        self.run(move |store| store.put(key, value.expose())).await
    }

    pub async fn delete(&self, key: SecretKey) -> Result<()> {
        self.run(move |store| store.delete(key)).await
    }

    pub async fn contains(&self, key: SecretKey) -> Result<bool> {
        self.run(move |store| Ok(store.contains(key))).await
    }

    pub async fn ids(&self, family: Family) -> Result<Vec<i32>> {
        self.run(move |store| store.ids(family)).await
    }

    pub async fn remove_orphans(&self, family: Family, existing: Vec<i32>) -> Result<Vec<i32>> {
        self.run(move |store| store.remove_orphans(family, &existing)).await
    }
}

/// A store in a temporary folder, for the tests.
#[cfg(test)]
pub mod testing {
    use std::path::PathBuf;

    use super::{MASTER_KEY_FILE, MasterKey, SecretStore};

    /// The folder of the store, deleted when it is dropped.
    pub struct TempStore(pub PathBuf);

    impl TempStore {
        pub fn new() -> (Self, SecretStore) {
            let dir = std::env::temp_dir().join(format!("alyvix-secrets-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            // The tests do not run as SYSTEM/root, so the folder permissions are not applied.
            MasterKey::generate().save(&dir.join(MASTER_KEY_FILE)).unwrap();
            let store = SecretStore::open(&dir, false).unwrap();
            (Self(dir), store)
        }
    }

    impl Drop for TempStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::TempStore;
    use super::*;

    #[test]
    fn round_trip_and_delete() {
        let (_dir, store) = TempStore::new();
        let key = SecretKey::AgentPassword(12);
        assert!(store.get(key).unwrap().is_none());
        store.put(key, "p4ss w0rd").unwrap();
        assert_eq!(store.get(key).unwrap().unwrap().expose(), "p4ss w0rd");
        assert_eq!(store.list().unwrap(), vec![key]);
        store.delete(key).unwrap();
        assert!(!store.contains(key));
    }

    #[test]
    fn a_file_copied_over_another_value_does_not_decrypt() {
        let (dir, store) = TempStore::new();
        store.put(SecretKey::AgentPassword(12), "twelve").unwrap();
        store.put(SecretKey::AgentPassword(13), "thirteen").unwrap();
        let file = |id: i32| dir.0.join(format!("agents/{id}/password.enc"));
        std::fs::copy(file(12), file(13)).unwrap();
        assert!(store.get(SecretKey::AgentPassword(13)).is_err());
    }

    #[test]
    fn wrong_key_and_truncated_files_are_errors() {
        let (dir, store) = TempStore::new();
        let key = SecretKey::TestcaseKey(KeyOwner::Generic);
        store.put(key, "secret").unwrap();
        let file = dir.0.join("tenants/generic/private_key.enc");
        let text = std::fs::read_to_string(&file).unwrap();

        std::fs::write(&file, &text[..text.len() / 2]).unwrap();
        assert!(store.get(key).is_err());

        let other = seal_with(&MasterKey::generate(), &key.path(), "secret").unwrap();
        std::fs::write(&file, other).unwrap();
        let error = store.get(key).unwrap_err();
        assert!(format!("{error:#}").contains("another master key"));
    }

    #[test]
    fn orphans_are_removed_and_paths_parse_back() {
        let (_dir, store) = TempStore::new();
        for id in [1, 2, 3] {
            store.put(SecretKey::NatsKey(id), "key").unwrap();
        }
        assert_eq!(store.remove_orphans(Family::Nats, &[2]).unwrap(), vec![1, 3]);
        assert_eq!(store.ids(Family::Nats).unwrap(), vec![2]);
        // The secrets of the test cases of a tenant go with the tenant.
        store.put(SecretKey::TenantSecrets(7), "{}").unwrap();
        assert_eq!(store.remove_orphans(Family::Tenants, &[]).unwrap(), vec![7]);
        assert!(!store.contains(SecretKey::TenantSecrets(7)));
        for key in [
            SecretKey::DatabasePassword,
            SecretKey::TestcaseKey(KeyOwner::Tenant(4)),
            SecretKey::TenantSecrets(4),
            SecretKey::OtelCaCertificate(5),
            SecretKey::OtelEndpoint(5),
            SecretKey::InternalCaKey,
            SecretKey::AuditWebhookAuthorization,
        ] {
            assert_eq!(SecretKey::parse(&key.path()), Some(key));
        }
    }

    #[test]
    fn rotation_keeps_every_value() {
        let (_dir, mut store) = TempStore::new();
        store.put(SecretKey::AgentPassword(1), "one").unwrap();
        // Its path ends with an extension of its own, which the file name does not keep.
        store.put(SecretKey::InternalCaKey, "key of the authority").unwrap();
        assert_eq!(store.list().unwrap(), vec![SecretKey::AgentPassword(1), SecretKey::InternalCaKey]);
        let old_id = store.primary.id.clone();
        let new_id = store.rotate(&mut |_, _| Ok(())).unwrap();
        assert_ne!(old_id, new_id);
        assert_eq!(store.get(SecretKey::AgentPassword(1)).unwrap().unwrap().expose(), "one");
        assert_eq!(store.get(SecretKey::InternalCaKey).unwrap().unwrap().expose(), "key of the authority");
    }

    #[test]
    fn secret_string_is_never_printed() {
        let secret = SecretString::new("hunter2");
        assert_eq!(format!("{secret} {secret:?}"), "******** \"********\"");
    }
}
