// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The admin commands of the executable. The WiX package, the Linux
//! package and an admin all run the same code. Every command needs an elevated prompt or root;
//! passphrases are read with a hidden prompt, never from the command line.

use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context, Result, anyhow, bail};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::config::{self, Overrides, Settings};
use crate::db::legacy::{self, MigrateOptions};
use crate::license::LicenseService;
use crate::orchestrator::permissions;
use crate::platform::identity;
use crate::platform::{self, Paths};
use crate::secrets::{SecretKey, SecretStore, SecretString};

const EXPORT_PREFIX: &str = "alyvix-secrets-export:v1:";
const EXPORT_AAD: &[u8] = b"alyvix-secrets-export:v1";
const MIN_PASSPHRASE: usize = 12;
/// Argon2id with 64 MiB and 3 passes.
const ARGON2_MEMORY_KIB: u32 = 64 * 1024;
const ARGON2_PASSES: u32 = 3;

pub fn require_admin(what: &str) -> Result<()> {
    if !identity::current_process_is_admin() {
        bail!("{what} needs an elevated prompt (Windows) or root (Linux)");
    }
    Ok(())
}

/// `--webserver`: an administrator by hand, or (Linux) the `alyvix-web` user of the systemd unit.
/// The orchestrator checks the account again and refuses anybody else; this only gives a clear
/// message early.
pub fn require_web_server_account() -> Result<()> {
    if identity::current_process_is_admin() {
        return Ok(());
    }
    #[cfg(unix)]
    if identity::web_server_account().is_ok_and(|account| account.0 == nix::unistd::Uid::effective().as_raw()) {
        return Ok(());
    }
    bail!("--webserver needs an elevated prompt (Windows) or root (Linux); as a service it runs under its own account")
}

/// The orchestrator answers on its port: commands that rewrite the store must not run then.
fn refuse_while_orchestrator_runs(settings: &Settings) -> Result<()> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, settings.orchestrator.port));
    if TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_ok() {
        bail!("the Alyvix Orchestrator is running: stop it first");
    }
    Ok(())
}

fn settings(paths: &Paths, overrides: &Overrides) -> Result<Settings> {
    Settings::load(paths, overrides)
}

/// The database password for a command: the clear one when the orchestrator has not encrypted it
/// yet, otherwise the one of the password file or the encrypted one.
fn database_password(settings: &Settings, store: &SecretStore) -> Result<SecretString> {
    match &settings.server.database.password {
        Some(password) => Ok(SecretString::new(password.clone())),
        None => config::database_password(&settings.server.database, store),
    }
}

fn license_service() -> Result<(Paths, LicenseService)> {
    let paths = Paths::resolve()?;
    platform::ensure_server_id(&paths)?;
    let license = LicenseService::new(&paths);
    Ok((paths, license))
}

pub async fn license_request() -> Result<()> {
    require_admin("--license-request")?;
    crate::logging::init_console();
    let (_, license) = tokio::task::spawn_blocking(license_service).await??;
    license.ensure_local_keys().await?;
    println!("{}", license.build_request().await?);
    Ok(())
}

pub async fn import_license(file: PathBuf) -> Result<()> {
    require_admin("--import-license")?;
    crate::logging::init_console();
    let content = tokio::fs::read_to_string(&file).await.with_context(|| format!("read {}", file.display()))?;
    let (paths, license) = tokio::task::spawn_blocking(license_service).await??;
    license.activate(content).await?;
    let state = license.state();
    println!("License installed in {}", paths.license_file().display());
    println!(
        "valid: {} | status: {:?} | expiration: {} | sessions: {} | plan: {}",
        state.is_valid,
        state.expiration_tag,
        state.expiration_date.map(|date| date.to_rfc3339()).unwrap_or_default(),
        state.sessions_number,
        state.subscription_plan
    );
    anyhow::ensure!(state.is_valid, "the license is not valid on this machine");
    println!("The running orchestrator reads it within 10 minutes; restart it to use it at once.");
    Ok(())
}

pub async fn migrate_legacy(overrides: &Overrides, options: MigrateOptions) -> Result<()> {
    require_admin("--migrate-legacy")?;
    crate::logging::init_console();
    let paths = Paths::resolve()?;
    let settings = settings(&paths, overrides)?;
    let store = SecretStore::open(&paths.secrets_dir(), true)?;
    let password = database_password(&settings, &store)?;
    let report = legacy::migrate(&settings.server.database, &password, &store, options).await?;
    println!("{report}");
    Ok(())
}

pub fn fix_permissions() -> Result<()> {
    require_admin("--fix-permissions")?;
    let paths = Paths::resolve()?;
    permissions::create_folders(&paths)?;
    SecretStore::open(&paths.secrets_dir(), true)?;
    let web_account = identity::web_server_account().ok();
    let problems = permissions::apply_all(&paths, web_account.as_ref());
    for problem in &problems {
        eprintln!("cannot protect {problem}");
    }
    if !problems.is_empty() {
        bail!("{} items could not be protected", problems.len());
    }
    println!("Permissions applied. The tenant folders are protected by the orchestrator at its next start.");
    Ok(())
}

pub async fn new_master_key(overrides: &Overrides) -> Result<()> {
    require_admin("--new-master-key")?;
    let paths = Paths::resolve()?;
    let settings = settings(&paths, overrides)?;
    refuse_while_orchestrator_runs(&settings)?;
    let config_file = paths.config_file();
    let id = tokio::task::spawn_blocking(move || {
        let mut store = SecretStore::open(&paths.secrets_dir(), false)?;
        store.rotate(&mut |next, store| config::reseal_database_password(&config_file, store, next))
    })
    .await??;
    println!("Every secret is now encrypted with the master key {id}.");
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Export {
    /// Relative path of each value (see `SecretKey::path`) and the value.
    values: std::collections::BTreeMap<String, String>,
}

fn derive_key(passphrase: &str, salt: &[u8]) -> Result<[u8; 32]> {
    let params = Params::new(ARGON2_MEMORY_KIB, ARGON2_PASSES, 1, Some(32)).map_err(|err| anyhow!("{err}"))?;
    let mut key = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|err| anyhow!("key derivation failed: {err}"))?;
    Ok(key)
}

fn ask_passphrase(confirm: bool) -> Result<String> {
    let passphrase = rpassword::prompt_password("Passphrase: ").context("cannot read the passphrase")?;
    if confirm {
        if passphrase.chars().count() < MIN_PASSPHRASE {
            bail!("the passphrase must have at least {MIN_PASSPHRASE} characters");
        }
        let again = rpassword::prompt_password("Passphrase again: ").context("cannot read the passphrase")?;
        if again != passphrase {
            bail!("the two passphrases differ");
        }
    }
    Ok(passphrase)
}

/// Encrypt an export with a passphrase: Argon2id key, AES-256-GCM.
fn seal_export(export: &Export, passphrase: &str) -> Result<String> {
    let mut salt = [0u8; 16];
    let mut nonce = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let key = derive_key(passphrase, &salt)?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| anyhow!("invalid key"))?;
    let plain = serde_json::to_vec(export)?;
    let sealed = cipher
        .encrypt(&Nonce::from(nonce), Payload { msg: &plain, aad: EXPORT_AAD })
        .map_err(|_| anyhow!("encryption failed"))?;
    let mut data = nonce.to_vec();
    data.extend_from_slice(&sealed);
    Ok(format!("{EXPORT_PREFIX}{}:{}\n", BASE64.encode(salt), BASE64.encode(data)))
}

fn open_export(text: &str, passphrase: &str) -> Result<Export> {
    let rest = text.trim().strip_prefix(EXPORT_PREFIX).context("not an Alyvix secrets export")?;
    let (salt, data) = rest.split_once(':').context("not an Alyvix secrets export")?;
    let salt = BASE64.decode(salt).context("the export is damaged")?;
    let data = BASE64.decode(data).context("the export is damaged")?;
    if data.len() < 12 {
        bail!("the export is truncated");
    }
    let (nonce, sealed) = data.split_at(12);
    let nonce: [u8; 12] = nonce.try_into().map_err(|_| anyhow!("invalid nonce"))?;
    let key = derive_key(passphrase, &salt)?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| anyhow!("invalid key"))?;
    let plain = cipher
        .decrypt(&Nonce::from(nonce), Payload { msg: sealed, aad: EXPORT_AAD })
        .map_err(|_| anyhow!("wrong passphrase, or the export is damaged"))?;
    Ok(serde_json::from_slice(&plain)?)
}

/// Every secret, decrypted, into one file encrypted with a passphrase. The internal CA is
/// not exported: a new machine creates its own.
pub fn export_secrets(file: &Path) -> Result<()> {
    require_admin("--export-secrets")?;
    let paths = Paths::resolve()?;
    let store = SecretStore::open(&paths.secrets_dir(), false)?;
    let mut export = Export { values: std::collections::BTreeMap::new() };
    for key in store.list()? {
        if key == SecretKey::InternalCaKey {
            continue;
        }
        if let Some(value) = store.get(key)? {
            export.values.insert(key.path(), value.expose().to_owned());
        }
    }
    println!("{} secrets will be exported. Choose a passphrase and keep it apart from the file.", export.values.len());
    let passphrase = ask_passphrase(true)?;
    let sealed = seal_export(&export, &passphrase)?;
    platform::files::write_atomic(file, sealed.as_bytes())?;
    platform::acl::private(file)?;
    println!("Written {} (readable by administrators only).", file.display());
    Ok(())
}

pub async fn import_secrets(overrides: &Overrides, file: &Path) -> Result<()> {
    require_admin("--import-secrets")?;
    let paths = Paths::resolve()?;
    let settings = settings(&paths, overrides)?;
    refuse_while_orchestrator_runs(&settings)?;
    let text = std::fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?;
    let passphrase = ask_passphrase(false)?;
    let export = open_export(&text, &passphrase)?;
    let store = SecretStore::open(&paths.secrets_dir(), true)?;
    let mut imported = 0;
    for (path, value) in &export.values {
        let Some(key) = SecretKey::parse(path) else {
            eprintln!("skipped an unknown value: {path}");
            continue;
        };
        store.put(key, value)?;
        imported += 1;
    }
    println!("Imported {imported} secrets with the master key of this machine. Start the Alyvix Orchestrator.");
    Ok(())
}

#[cfg(windows)]
pub use windows_services::{install_services, uninstall_services};

#[cfg(unix)]
pub fn install_services() -> Result<()> {
    println!(
        "On Linux the services are systemd units of the package: systemctl enable --now alyvix-orchestrator \
         alyvix-web-server"
    );
    Ok(())
}

#[cfg(unix)]
pub fn uninstall_services() -> Result<()> {
    println!("On Linux: systemctl disable --now alyvix-web-server alyvix-orchestrator");
    Ok(())
}

#[cfg(windows)]
mod windows_services {
    use anyhow::{Context, Result};
    use windows::Win32::Foundation::{ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS};
    use windows::Win32::System::Services::{
        ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
        OpenSCManagerW, OpenServiceW, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_ALL_ACCESS,
        SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION, SERVICE_CONFIG_FAILURE_ACTIONS,
        SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO, SERVICE_CONFIG_SERVICE_SID_INFO, SERVICE_CONTROL_STOP,
        SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_REQUIRED_PRIVILEGES_INFOW,
        SERVICE_SID_INFO, SERVICE_STATUS, SERVICE_WIN32_OWN_PROCESS,
    };
    use windows::core::{HSTRING, PCWSTR, PWSTR};

    use super::require_admin;
    use crate::platform::identity::{ORCHESTRATOR_SERVICE_NAME, WEB_SERVICE_NAME};

    /// Names of the single service of the previous versions.
    const OLD_SERVICES: [&str; 2] = ["AlyvixServer", "Alyvix Server"];
    const SERVICE_SID_TYPE_UNRESTRICTED: u32 = 1;

    struct Handle(SC_HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: handle opened by this module, closed once.
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }

    fn open(manager: &Handle, name: &str) -> Result<Option<Handle>> {
        // SAFETY: valid manager handle and wide string.
        match unsafe { OpenServiceW(manager.0, &HSTRING::from(name), SERVICE_ALL_ACCESS) } {
            Ok(handle) => Ok(Some(Handle(handle))),
            Err(err) if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => Ok(None),
            Err(err) => Err(err).with_context(|| format!("open the service {name}")),
        }
    }

    fn stop_and_delete(manager: &Handle, name: &str) -> Result<bool> {
        let Some(service) = open(manager, name)? else {
            return Ok(false);
        };
        let mut status = SERVICE_STATUS::default();
        // SAFETY: valid service handle; a service already stopped only returns an error.
        unsafe {
            let _ = ControlService(service.0, SERVICE_CONTROL_STOP, &raw mut status);
            DeleteService(service.0).with_context(|| format!("delete the service {name}"))?;
        }
        Ok(true)
    }

    struct Spec<'a> {
        name: &'a str,
        display: &'a str,
        description: &'a str,
        /// `None`: LocalSystem.
        account: Option<String>,
        /// Double-NUL-terminated list.
        dependencies: Option<&'a str>,
    }

    fn create_or_update(manager: &Handle, spec: &Spec<'_>, command: &str) -> Result<Handle> {
        let name = HSTRING::from(spec.name);
        let display = HSTRING::from(spec.display);
        let command = HSTRING::from(command);
        let account = spec.account.as_deref().map(HSTRING::from);
        let dependencies: Option<Vec<u16>> = spec.dependencies.map(|list| list.encode_utf16().collect());
        let account_ptr = account.as_ref().map_or(PCWSTR::null(), |value| PCWSTR(value.as_ptr()));
        let dependencies_ptr = dependencies.as_ref().map_or(PCWSTR::null(), |value| PCWSTR(value.as_ptr()));
        // SAFETY: every string lives until the end of this function.
        let created = unsafe {
            CreateServiceW(
                manager.0,
                &name,
                &display,
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                &command,
                PCWSTR::null(),
                None,
                dependencies_ptr,
                account_ptr,
                PCWSTR::null(),
            )
        };
        let service = match created {
            Ok(handle) => Handle(handle),
            Err(err) if err.code() == ERROR_SERVICE_EXISTS.to_hresult() => {
                let service = open(manager, spec.name)?.context("the service vanished")?;
                let change_account = HSTRING::from(spec.account.as_deref().unwrap_or("LocalSystem"));
                // SAFETY: as above.
                unsafe {
                    ChangeServiceConfigW(
                        service.0,
                        SERVICE_WIN32_OWN_PROCESS,
                        SERVICE_AUTO_START,
                        SERVICE_ERROR_NORMAL,
                        &command,
                        PCWSTR::null(),
                        None,
                        dependencies_ptr,
                        &change_account,
                        PCWSTR::null(),
                        &display,
                    )
                }
                .with_context(|| format!("update the service {}", spec.name))?;
                service
            }
            Err(err) => return Err(err).with_context(|| format!("create the service {}", spec.name)),
        };
        describe(&service, spec.description)?;
        Ok(service)
    }

    fn describe(service: &Handle, description: &str) -> Result<()> {
        let mut text: Vec<u16> = description.encode_utf16().chain(std::iter::once(0)).collect();
        let info = SERVICE_DESCRIPTIONW { lpDescription: PWSTR(text.as_mut_ptr()) };
        // SAFETY: the structure points to `text`, alive during the call.
        unsafe { ChangeServiceConfig2W(service.0, SERVICE_CONFIG_DESCRIPTION, Some((&raw const info).cast())) }
            .context("set the description")?;
        let mut actions = [SC_ACTION { Type: SC_ACTION_RESTART, Delay: 60_000 }; 3];
        let failure = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 86_400,
            lpRebootMsg: PWSTR::null(),
            lpCommand: PWSTR::null(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        // SAFETY: the structure points to `actions`, alive during the call.
        unsafe { ChangeServiceConfig2W(service.0, SERVICE_CONFIG_FAILURE_ACTIONS, Some((&raw const failure).cast())) }
            .context("set the restart on failure")
    }

    /// The web server: its own service SID, and no privilege but "Bypass traverse checking".
    fn restrict_web_server(service: &Handle) -> Result<()> {
        let sid = SERVICE_SID_INFO { dwServiceSidType: SERVICE_SID_TYPE_UNRESTRICTED };
        // SAFETY: plain structure, alive during the call.
        unsafe { ChangeServiceConfig2W(service.0, SERVICE_CONFIG_SERVICE_SID_INFO, Some((&raw const sid).cast())) }
            .context("set the service SID")?;
        let mut privileges: Vec<u16> = "SeChangeNotifyPrivilege\0\0".encode_utf16().collect();
        let info = SERVICE_REQUIRED_PRIVILEGES_INFOW { pmszRequiredPrivileges: PWSTR(privileges.as_mut_ptr()) };
        // SAFETY: the structure points to `privileges`, alive during the call.
        unsafe {
            ChangeServiceConfig2W(service.0, SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO, Some((&raw const info).cast()))
        }
        .context("set the required privileges")
    }

    fn manager() -> Result<Handle> {
        // SAFETY: plain call; the handle is closed by `Handle`.
        Ok(Handle(unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS) }.context("open the Service Control Manager")?))
    }

    pub fn install_services() -> anyhow::Result<()> {
        require_admin("--install-service")?;
        let executable = std::env::current_exe().context("resolve the path of the executable")?;
        let command = format!("\"{}\"", executable.display());
        let manager = manager()?;
        for old in OLD_SERVICES {
            if stop_and_delete(&manager, old)? {
                println!("Removed the service {old} of the previous version.");
            }
        }
        let orchestrator = create_or_update(
            &manager,
            &Spec {
                name: ORCHESTRATOR_SERVICE_NAME,
                display: "Alyvix Orchestrator",
                description: "Keeps the agent desktops, schedules the test cases, holds the secrets of Alyvix.",
                account: None,
                dependencies: None,
            },
            &command,
        )?;
        drop(orchestrator);
        let dependency = format!("{ORCHESTRATOR_SERVICE_NAME}\0\0");
        let web = create_or_update(
            &manager,
            &Spec {
                name: WEB_SERVICE_NAME,
                display: "Alyvix Web Server",
                description: "The public API of Alyvix. Runs without administrator rights.",
                account: Some(format!("NT SERVICE\\{WEB_SERVICE_NAME}")),
                dependencies: Some(&dependency),
            },
            &command,
        )?;
        restrict_web_server(&web)?;
        println!("Installed the services {ORCHESTRATOR_SERVICE_NAME} (LocalSystem) and {WEB_SERVICE_NAME} (NT SERVICE\\{WEB_SERVICE_NAME}).");
        super::fix_permissions()
    }

    pub fn uninstall_services() -> anyhow::Result<()> {
        require_admin("--uninstall-service")?;
        let manager = manager()?;
        for name in [WEB_SERVICE_NAME, ORCHESTRATOR_SERVICE_NAME] {
            if stop_and_delete(&manager, name)? {
                println!("Removed the service {name}.");
            }
        }
        Ok(())
    }
}
