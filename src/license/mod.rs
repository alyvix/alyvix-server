// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! License activation and status.
//!
//! Crypto, registry and file access are blocking, so they run on the blocking thread pool. The
//! current license is an immutable snapshot replaced atomically: any task can read it without locks.

mod crypto;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use arc_swap::ArcSwap;
use chrono::{DateTime, FixedOffset, Utc};

pub use crypto::ExpirationTag;
use crypto::{KeyFiles, LicenseDetails};

use crate::platform::{self, Paths};

#[derive(Debug, Clone)]
pub struct LicenseState {
    pub is_valid: bool,
    pub expiration_tag: ExpirationTag,
    pub expiration_date: Option<DateTime<FixedOffset>>,
    pub instance_code: String,
    pub sessions_number: i64,
    pub subscription_plan: String,
}

impl Default for LicenseState {
    fn default() -> Self {
        Self {
            is_valid: false,
            expiration_tag: ExpirationTag::Disabled,
            expiration_date: None,
            instance_code: String::new(),
            sessions_number: 0,
            subscription_plan: String::new(),
        }
    }
}

impl LicenseState {
    fn from_details(details: LicenseDetails, server_code: &str) -> Self {
        let (is_valid, expiration_tag) = crypto::evaluate_expiration(
            &details.instance_code,
            Some(details.expiration_date),
            server_code,
            Utc::now(),
        );
        Self {
            is_valid,
            expiration_tag,
            expiration_date: Some(details.expiration_date),
            instance_code: details.instance_code,
            sessions_number: details.sessions_number,
            subscription_plan: details.subscription_plan,
        }
    }

    /// Refuses a genuine license that would run nothing on this server.
    fn usable(&self, server_code: &str) -> Result<()> {
        match self.expiration_tag {
            ExpirationTag::Active | ExpirationTag::Expiring => Ok(()),
            ExpirationTag::Expired => bail!(
                "the license expired on {}: ask Alyvix for a new one",
                self.expiration_date.map(|date| date.to_rfc3339()).unwrap_or_default()
            ),
            ExpirationTag::Disabled => bail!(
                "the license is for another server: it was made for the instance code {}, and this server has {server_code}. \
                 Make a new request on this server with --license-request",
                self.instance_code
            ),
        }
    }

    /// Number of sessions the license allows to run.
    pub fn licensed_sessions(&self) -> usize {
        if self.is_valid {
            usize::try_from(self.sessions_number).unwrap_or(0)
        } else {
            0
        }
    }
}

/// Files of the license exchange, resolved once.
#[derive(Debug, Clone)]
struct LicenseFiles {
    paths: Paths,
    license_file: PathBuf,
    alyvix_public_key: PathBuf,
    alyvix_signature_key: PathBuf,
    local_public_key: PathBuf,
    local_private_key: PathBuf,
}

impl LicenseFiles {
    fn new(paths: &Paths) -> Self {
        let alyvix = paths.cert_alyvix_dir();
        let local = paths.cert_local_dir();
        Self {
            paths: paths.clone(),
            license_file: paths.license_file(),
            alyvix_public_key: alyvix.join("public.pem"),
            alyvix_signature_key: alyvix.join("signature").join("public.pem"),
            local_public_key: local.join("public.pem"),
            local_private_key: local.join("private.key"),
        }
    }

    fn keys(&self) -> KeyFiles<'_> {
        KeyFiles {
            alyvix_public_key: &self.alyvix_public_key,
            alyvix_signature_key: &self.alyvix_signature_key,
            local_public_key: &self.local_public_key,
            local_private_key: &self.local_private_key,
        }
    }

    fn server_identity(&self) -> Result<(String, String)> {
        let fqdn = platform::fqdn()?;
        let server_id = platform::read_server_id(&self.paths)?;
        let code = crypto::instance_code(&fqdn, &server_id)?;
        Ok((fqdn, code))
    }

    fn server_instance_code(&self) -> Result<String> {
        self.server_identity().map(|(_, code)| code)
    }

    fn load(&self) -> Result<LicenseState> {
        if !self.license_file.is_file() {
            return Ok(LicenseState::default());
        }
        let content = std::fs::read_to_string(&self.license_file)
            .with_context(|| format!("read {}", self.license_file.display()))?;
        let details = crypto::decode_license(&content, &self.keys())?;
        Ok(LicenseState::from_details(
            details,
            &self.server_instance_code()?,
        ))
    }

    fn activate(&self, content: &str) -> Result<LicenseState> {
        let details = crypto::decode_license(content, &self.keys())?;
        let server_code = self.server_instance_code()?;
        let state = LicenseState::from_details(details, &server_code);
        // A license that cannot work here never takes the place of the one in use.
        state.usable(&server_code)?;
        if let Some(parent) = self.license_file.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        std::fs::write(&self.license_file, content.trim().as_bytes())
            .with_context(|| format!("write {}", self.license_file.display()))?;
        Ok(state)
    }

    fn build_request(&self) -> Result<String> {
        let (fqdn, code) = self.server_identity()?;
        crypto::create_request(&code, &fqdn, &self.keys())
    }
}

pub struct LicenseService {
    files: Arc<LicenseFiles>,
    state: ArcSwap<LicenseState>,
}

async fn blocking<T, F>(files: &Arc<LicenseFiles>, job: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&LicenseFiles) -> Result<T> + Send + 'static,
{
    let files = Arc::clone(files);
    tokio::task::spawn_blocking(move || job(&files))
        .await
        .context("license task panicked")?
}

impl LicenseService {
    pub fn new(paths: &Paths) -> Self {
        Self {
            files: Arc::new(LicenseFiles::new(paths)),
            state: ArcSwap::from_pointee(LicenseState::default()),
        }
    }

    pub fn state(&self) -> Arc<LicenseState> {
        self.state.load_full()
    }

    /// Create the local key pair used to decrypt the licenses, if missing.
    pub async fn ensure_local_keys(&self) -> Result<()> {
        let created = blocking(&self.files, |files| {
            crypto::ensure_local_keys(&files.local_private_key, &files.local_public_key)
        })
        .await?;
        if created {
            tracing::info!("Created the local license key pair");
        }
        Ok(())
    }

    pub async fn instance_code(&self) -> Result<String> {
        blocking(&self.files, LicenseFiles::server_instance_code).await
    }

    pub async fn reload(&self) {
        let state = match blocking(&self.files, LicenseFiles::load).await {
            Ok(state) => state,
            Err(err) => {
                tracing::error!("Unable to load the license: {err:#}");
                LicenseState::default()
            }
        };
        self.state.store(Arc::new(state));
    }

    /// Validate the license and, when it is genuine and works on this server, store it and
    /// make it current. A refused license leaves the one in use as it is.
    pub async fn activate(&self, content: String) -> Result<()> {
        let state = blocking(&self.files, move |files| files.activate(&content)).await?;
        self.state.store(Arc::new(state));
        Ok(())
    }

    pub async fn build_request(&self) -> Result<String> {
        blocking(&self.files, LicenseFiles::build_request).await
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;

    fn state(instance_code: &str, expires_in_days: i64) -> LicenseState {
        let details = LicenseDetails {
            expiration_date: (Utc::now() + Duration::days(expires_in_days)).fixed_offset(),
            instance_code: instance_code.to_owned(),
            sessions_number: 2,
            subscription_plan: "plan".to_owned(),
        };
        LicenseState::from_details(details, "this-server")
    }

    #[test]
    fn only_a_license_that_works_here_is_usable() {
        assert!(state("this-server", 365).usable("this-server").is_ok());
        assert!(state("this-server", 5).usable("this-server").is_ok());
        let expired = state("this-server", -1).usable("this-server").unwrap_err().to_string();
        assert!(expired.contains("expired on"), "{expired}");
        let other = state("another-server", 365).usable("this-server").unwrap_err().to_string();
        assert!(other.contains("another-server") && other.contains("this-server") && other.contains("--license-request"), "{other}");
    }
}
