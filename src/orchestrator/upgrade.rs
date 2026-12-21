// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Upgrade of an installation of the previous version: the secrets of
//! the database columns and of the certificate files move into the secrets store.
//!
//! Each value is written to the store and read back before the next step; the columns are dropped
//! (`m0003`) only after every value is in, and the old files deleted only after that. Every step
//! can run again after a crash.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sea_orm::{ConnectionTrait, DatabaseConnection, EntityTrait};

use crate::db::statement;
use crate::entities::open_telemetry;
use crate::integrations::{nats, otel};
use crate::platform::Paths;
use crate::secrets::{KeyOwner, SecretKey, SecretString, Secrets};

async fn column_exists(db: &DatabaseConnection, table: &str, column: &str) -> Result<bool> {
    let row = db
        .query_one_raw(statement(
            "SELECT 1 FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = $1 AND column_name = $2",
            [table.into(), column.into()],
        ))
        .await?;
    Ok(row.is_some())
}

/// `(id, value)` of the non-empty values of a column.
async fn column_values(db: &DatabaseConnection, table: &str, column: &str) -> Result<Vec<(i32, String)>> {
    if !column_exists(db, table, column).await? {
        return Ok(Vec::new());
    }
    // Both names are constants of this module, never user input.
    let sql = format!("SELECT id, {column} FROM {table} WHERE {column} IS NOT NULL AND {column} <> '' ORDER BY id");
    let rows = db.query_all_raw(statement(sql, [])).await?;
    rows.iter()
        .map(|row| Ok((row.try_get_by::<i32, _>(0usize)?, row.try_get_by::<String, _>(1usize)?)))
        .collect()
}

/// Write a value and read it back.
async fn store(secrets: &Secrets, key: SecretKey, value: &str) -> Result<()> {
    secrets.put(key, crate::secrets::SecretString::new(value)).await?;
    let stored = secrets.get(key).await?.with_context(|| format!("{} vanished after writing", key.path()))?;
    if stored.expose() != value {
        bail!("{} does not read back as written", key.path());
    }
    Ok(())
}

/// Upgrade: a channel whose credentials were stored by a version that did not note their
/// endpoint is bound to the endpoint it has now. Returns how many were bound.
pub async fn bind_otel_endpoints(db: &DatabaseConnection, secrets: &Secrets) -> Result<usize> {
    let mut bound = 0;
    for row in open_telemetry::Entity::find().all(db).await? {
        let stored = secrets.contains(SecretKey::OtelAuthorization(row.id)).await? || secrets.contains(SecretKey::OtelTenantSecret(row.id)).await?;
        if stored && !secrets.contains(SecretKey::OtelEndpoint(row.id)).await? {
            secrets.put(SecretKey::OtelEndpoint(row.id), SecretString::new(row.endpoint)).await?;
            bound += 1;
        }
    }
    Ok(bound)
}

/// Upgrade: every secret of the old columns and files goes into the store.
pub async fn move_secrets(db: &DatabaseConnection, secrets: &Secrets, paths: &Paths) -> Result<usize> {
    let mut moved = 0;
    for (id, password) in column_values(db, "agents", "password").await? {
        store(secrets, SecretKey::AgentPassword(id), &password).await?;
        moved += 1;
    }
    for (_, key) in column_values(db, "settings", "private_key").await? {
        store(secrets, SecretKey::TestcaseKey(KeyOwner::Generic), &key).await?;
        moved += 1;
    }
    for (id, value) in column_values(db, "open_telemetry", "authorization_header").await? {
        store(secrets, SecretKey::OtelAuthorization(id), &value).await?;
        moved += 1;
    }
    for (id, value) in column_values(db, "open_telemetry", "tenant_secret").await? {
        store(secrets, SecretKey::OtelTenantSecret(id), &value).await?;
        moved += 1;
    }
    let paths = paths.clone();
    for (key, file) in tokio::task::spawn_blocking(move || old_certificate_files(&paths)).await?? {
        let content = tokio::fs::read_to_string(&file).await.with_context(|| format!("read {}", file.display()))?;
        store(secrets, key, &content).await?;
        moved += 1;
    }
    if moved > 0 {
        tracing::info!("Moved {moved} secrets of the previous version into the secrets store");
    }
    Ok(moved)
}

/// The channel id of a `channel_<id>` folder.
fn channel_id(dir: &Path) -> Option<i32> {
    dir.file_name()?.to_str()?.strip_prefix("channel_")?.parse().ok()
}

fn channel_dirs(root: &Path) -> Result<Vec<(i32, PathBuf)>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("read {}", root.display())),
    };
    Ok(entries.flatten().filter_map(|entry| channel_id(&entry.path()).map(|id| (id, entry.path()))).collect())
}

/// The certificate files the previous versions wrote for the channels, with their new keys.
fn old_certificate_files(paths: &Paths) -> Result<Vec<(SecretKey, PathBuf)>> {
    let mut files = Vec::new();
    for (id, _) in channel_dirs(&paths.cert_nats_dir())? {
        let (ca, key, certificate) = nats::channel_cert_files(&paths.cert_nats_dir(), id);
        files.extend([(SecretKey::NatsCa(id), ca), (SecretKey::NatsKey(id), key), (SecretKey::NatsCertificate(id), certificate)]);
    }
    for (id, _) in channel_dirs(&paths.cert_otel_dir())? {
        files.push((SecretKey::OtelCaCertificate(id), otel::channel_cert_file(&paths.cert_otel_dir(), id)));
    }
    Ok(files.into_iter().filter(|(_, file)| file.is_file()).collect())
}

/// Upgrade, after `m0003`: the old certificate files are deleted.
pub fn remove_old_certificate_files(paths: &Paths) -> Result<()> {
    for dir in [paths.cert_nats_dir(), paths.cert_otel_dir()] {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => tracing::info!("Deleted {} (its files are in the secrets store)", dir.display()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("delete {}", dir.display())),
        }
    }
    Ok(())
}
