// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The admin commands of the executable. The WiX package, the Linux
//! package and an admin all run the same code. Every command needs an elevated prompt or root,
//! but `--new-runner-token`, which the account of a runner may run; passphrases are read with a
//! hidden prompt, never from the command line.

use std::io::Write;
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

use crate::alpha::runs::declared;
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

/// Before the first start of the orchestrator the key pair of the license is made here, so its
/// folder is checked and closed first, as the orchestrator does it.
fn license_service() -> Result<(Paths, LicenseService)> {
    let paths = Paths::resolve()?;
    #[cfg(windows)]
    permissions::refuse_foreign_items(&paths)?;
    let keys = paths.cert_local_dir();
    platform::files::create_dir_closed(&keys)?;
    platform::acl::private(&keys).with_context(|| format!("protect {}", keys.display()))?;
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
    #[cfg(windows)]
    permissions::refuse_foreign_items(&paths)?;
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
    platform::files::write_secret(file, sealed.as_bytes())?;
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

/// `--new-runner-token FILE`: a new token for a runner in `FILE`, and the line with its hash for
/// the entry of the runner in `runners.json`. On the machine of the runner only the hash leaves
/// it, never the token.
pub fn new_runner_token(file: &Path) -> Result<()> {
    let sha256 = write_new_runner_token(file)?;
    eprintln!("Written a new runner token into {}. Put this line into the entry of the runner in runners.json on the server:", file.display());
    println!("{}", token_line(&sha256));
    Ok(())
}

fn token_line(sha256: &str) -> String {
    format!("\"token_sha256\": \"{sha256}\"")
}

/// Writes a new token into `file`, a new file or an empty one, and returns its SHA-256 in hex.
/// A file that is not empty is refused: it may hold the token of a runner. Linux: the file has
/// mode 0600, so that only its owner reads it. Windows: it takes the permissions of its folder,
/// such as the state folder that `--install-runner-service` closes to all but the runner, the
/// Administrators and SYSTEM.
fn write_new_runner_token(file: &Path) -> Result<String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(file).with_context(|| format!("create {}", file.display()))?;
    if out.metadata().with_context(|| format!("read {}", file.display()))?.len() > 0 {
        bail!("{} is not empty: it may hold the token of a runner, so it is not overwritten. Give the name of a new file, or empty this one first.", file.display());
    }
    // An empty file that was there keeps its owner, and gets the mode of a new one.
    #[cfg(unix)]
    out.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600)).with_context(|| format!("make {} readable by its owner only", file.display()))?;
    let (token, sha256) = declared::new_token();
    out.write_all(token.expose().as_bytes()).with_context(|| format!("write {}", file.display()))?;
    out.sync_all().with_context(|| format!("flush {}", file.display()))?;
    Ok(sha256)
}

#[cfg(windows)]
pub use windows_services::{install_runner_service, install_services, uninstall_runner_service, uninstall_services};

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

#[cfg(unix)]
pub fn install_runner_service() -> Result<()> {
    println!("On Linux the runner is the systemd unit alyvix-runner of the package: systemctl enable --now alyvix-runner");
    Ok(())
}

#[cfg(unix)]
pub fn uninstall_runner_service() -> Result<()> {
    println!("On Linux: systemctl disable --now alyvix-runner");
    Ok(())
}

#[cfg(windows)]
mod windows_services {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, bail};
    use windows::Win32::Foundation::{ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS};
    use windows::Win32::System::Services::{
        ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
        OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE,
        SC_MANAGER_ALL_ACCESS, SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
        SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO, SERVICE_CONFIG_SERVICE_SID_INFO,
        SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW,
        SERVICE_REQUIRED_PRIVILEGES_INFOW, SERVICE_SID_INFO, SERVICE_STATUS, SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS,
    };
    use windows::core::{HSTRING, PCWSTR, PWSTR};

    use super::require_admin;
    use crate::alpha::runner::RunnerSettings;
    use crate::desktop::logon_task::{delete_agent_tasks, delete_task};
    use crate::platform::acl::others_who_can_change;
    use crate::platform::identity::{self, ORCHESTRATOR_SERVICE_NAME, RUNNER_SERVICE_NAME, WEB_SERVICE_NAME};
    use crate::platform::{Paths, acl};

    /// Names of the services of the previous versions: the single service of the first versions
    /// of this server, and `Alyvix Service` of the older product.
    const OLD_SERVICES: [&str; 3] = ["AlyvixServer", "Alyvix Server", "Alyvix Service"];
    /// The scheduled task of the older product that starts `Alyvix Service` again every minute.
    const OLD_CHECK_TASK: &str = "alyvix_check_service";
    /// How long a service may take to stop before its removal fails.
    const STOP_TIMEOUT: Duration = Duration::from_secs(30);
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

    /// Stop the service, wait until it has stopped, and delete it. Returns whether it was there.
    fn stop_and_delete(manager: &Handle, name: &str) -> Result<bool> {
        let Some(service) = open(manager, name)? else {
            return Ok(false);
        };
        let mut status = SERVICE_STATUS::default();
        // SAFETY: valid service handle; a service already stopped only returns an error.
        let _ = unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &raw mut status) };
        wait_until_stopped(&service, name)?;
        // SAFETY: valid service handle.
        unsafe { DeleteService(service.0) }.with_context(|| format!("delete the service {name}"))?;
        Ok(true)
    }

    /// Its program and its files are free only once the service has stopped.
    fn wait_until_stopped(service: &Handle, name: &str) -> Result<()> {
        let deadline = Instant::now() + STOP_TIMEOUT;
        loop {
            let mut status = SERVICE_STATUS::default();
            // SAFETY: valid service handle; the structure lives for the call.
            unsafe { QueryServiceStatus(service.0, &raw mut status) }.with_context(|| format!("read the state of the service {name}"))?;
            if status.dwCurrentState == SERVICE_STOPPED {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "the service {name} did not stop within {} seconds: stop it (sc.exe stop \"{name}\"), then run the command again",
                    STOP_TIMEOUT.as_secs()
                );
            }
            std::thread::sleep(Duration::from_millis(500));
        }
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

    /// A service of a virtual account (the web server, a runner): its own service SID, and no
    /// privilege but "Bypass traverse checking".
    fn restrict(service: &Handle) -> Result<()> {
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

    /// The command line of every service: the executable alone, because the service name says
    /// the role.
    fn command_line(executable: &Path) -> String {
        format!("\"{}\"", executable.display())
    }

    fn service_command() -> Result<String> {
        Ok(command_line(&std::env::current_exe().context("resolve the path of the executable")?))
    }

    /// The services run as the system account from the folder of this program. Nobody but the
    /// administrators and the system may be able to change the folder or anything it holds:
    /// who can, can run a program of their own as the system.
    fn check_program_folder(executable: &Path) -> Result<()> {
        let mut pending = vec![executable.parent().context("the executable has no folder")?.to_path_buf()];
        while let Some(path) = pending.pop() {
            let others = others_who_can_change(&path).with_context(|| format!("check who can change {}", path.display()))?;
            if !others.is_empty() {
                bail!(
                    "{} can be changed by {}. The services run as the system account from the folder of this program, \
                     so only the Administrators and the system may be able to change it and what it holds. Put the \
                     server into a folder that only administrators can change (the installer makes one), or take \
                     the rights of the others away from this one, then run the command again.",
                    path.display(),
                    others.join(", ")
                );
            }
            // A link is not followed: what it names is not a part of the folder.
            if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
                for entry in std::fs::read_dir(&path).with_context(|| format!("read {}", path.display()))? {
                    pending.push(entry.with_context(|| format!("read {}", path.display()))?.path());
                }
            }
        }
        Ok(())
    }

    pub fn install_services() -> anyhow::Result<()> {
        require_admin("--install-service")?;
        check_program_folder(&std::env::current_exe().context("resolve the path of the executable")?)?;
        let command = service_command()?;
        let manager = manager()?;
        // First the task, or it starts the old service again.
        if delete_task(OLD_CHECK_TASK).with_context(|| format!("remove the scheduled task {OLD_CHECK_TASK} of the old Alyvix Service"))? {
            println!("Removed the scheduled task {OLD_CHECK_TASK}, which started the old Alyvix Service again.");
        }
        for old in OLD_SERVICES {
            if stop_and_delete(&manager, old).with_context(|| format!("remove the service {old} of a previous version"))? {
                println!("Removed the service {old} of a previous version. Its program folder is kept.");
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
        restrict(&web)?;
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
        // After the orchestrator, which would make them again: without it a task would go on
        // starting the agent from the program folder at every logon of its account.
        for task in delete_agent_tasks().context("remove the logon tasks of the agents")? {
            println!("Removed the logon task {task}.");
        }
        Ok(())
    }

    /// `runner.json` as the runner service will read it. The runner starts the programs of the
    /// folders that the file names and trusts the orchestrator that its authority file names, so
    /// only the administrators and the system may change the file and what it names. The folders
    /// that the runner writes get permissions of their own: they cannot be relative or hold the
    /// file.
    fn runner_settings(file: &Path) -> Result<RunnerSettings> {
        let text = std::fs::read_to_string(file)
            .with_context(|| format!("cannot read {}: write the settings of the runner there first", file.display()))?;
        let settings: RunnerSettings = serde_json::from_str(&text)
            .with_context(|| format!("{} does not hold the settings of a runner", file.display()))?;
        for (key, folder) in [("state_dir", &settings.state_dir), ("work_dir", &settings.work_dir)] {
            if !folder.is_absolute() {
                bail!("{key} of {} must be an absolute path: the service does not start in the folder of this prompt", file.display());
            }
            if file.starts_with(folder) {
                bail!("{key} of {} holds the settings file: the account of the runner would be able to change it", file.display());
            }
        }
        // Only the folder itself is read, not what it holds: the guide asks for a whole
        // installation that only the administrators can change.
        for path in [file, &settings.authority_file, &settings.runtime_home, &settings.browsers] {
            let others = others_who_can_change(path).with_context(|| format!("check who can change {}", path.display()))?;
            if !others.is_empty() {
                bail!(
                    "{} can be changed by {}: let only the Administrators own and change the settings of the runner, \
                     the certificate of the authority and the folders of the runtime and of its browsers, because the \
                     runner starts the programs that they hold",
                    path.display(),
                    others.join(", ")
                );
            }
        }
        Ok(settings)
    }

    pub fn install_runner_service() -> Result<()> {
        require_admin("--install-runner-service")?;
        let paths = Paths::resolve()?;
        let settings = runner_settings(&paths.runner_settings_file())?;
        let account = identity::runner_service_account();
        for folder in [&settings.state_dir, &settings.work_dir, &paths.runner_log_dir()] {
            std::fs::create_dir_all(folder).with_context(|| format!("create {}", folder.display()))?;
            acl::tenant_folder(folder, std::slice::from_ref(&account)).with_context(|| format!("protect {}", folder.display()))?;
        }
        let manager = manager()?;
        let runner = create_or_update(
            &manager,
            &Spec {
                name: RUNNER_SERVICE_NAME,
                display: "Alyvix Runner",
                description: "Executes the runs that the orchestrator of an Alyvix server gives it. Runs without administrator rights.",
                account: Some(format!("NT SERVICE\\{RUNNER_SERVICE_NAME}")),
                dependencies: None,
            },
            &service_command()?,
        )?;
        restrict(&runner)?;
        println!(
            "Installed the service {RUNNER_SERVICE_NAME} (NT SERVICE\\{RUNNER_SERVICE_NAME}); its folders are {}, {} and {}. \
             Start it with: sc.exe start {RUNNER_SERVICE_NAME}",
            settings.state_dir.display(),
            settings.work_dir.display(),
            paths.runner_log_dir().display()
        );
        Ok(())
    }

    pub fn uninstall_runner_service() -> Result<()> {
        require_admin("--uninstall-runner-service")?;
        if stop_and_delete(&manager()?, RUNNER_SERVICE_NAME)? {
            println!("Removed the service {RUNNER_SERVICE_NAME}. Its folders are kept: they hold its key and certificate.");
        } else {
            println!("The service {RUNNER_SERVICE_NAME} is not installed.");
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use std::path::{Path, PathBuf};

        use super::{check_program_folder, command_line, others_who_can_change, runner_settings};

        #[test]
        fn a_service_starts_the_executable_without_arguments() {
            assert_eq!(
                command_line(Path::new(r"C:\Program Files\Alyvix\server\alyvix-server.exe")),
                r#""C:\Program Files\Alyvix\server\alyvix-server.exe""#
            );
        }

        /// A settings file in a new folder of `ProgramData`, where every user can add a file
        /// to a folder. The file itself can be changed only by the account of the test.
        fn settings_file(content: &str) -> (PathBuf, PathBuf) {
            let shared = PathBuf::from(std::env::var_os("ProgramData").unwrap());
            let folder = shared.join(format!("alyvix-runner-settings-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&folder).unwrap();
            let file = folder.join("runner.json");
            std::fs::write(&file, content).unwrap();
            (folder, file)
        }

        fn refusal(content: &str) -> String {
            let (folder, file) = settings_file(content);
            let error = runner_settings(&file).err().map(|error| format!("{error:#}"));
            std::fs::remove_dir_all(&folder).unwrap();
            error.expect("the settings were taken")
        }

        fn settings(state_dir: &str, work_dir: &str) -> String {
            serde_json::json!({
                "orchestrator": "server.example:7444",
                "authority_file": r"C:\Alyvix\ca.crt",
                "state_dir": state_dir,
                "runtime_home": r"C:\Alyvix\runtime\Scripts",
                "browsers": r"C:\Alyvix\browsers",
                "work_dir": work_dir,
            })
            .to_string()
        }

        #[test]
        fn missing_or_broken_settings_are_refused() {
            let missing = std::env::temp_dir().join(format!("alyvix-missing-{}", uuid::Uuid::new_v4())).join("runner.json");
            assert!(format!("{:#}", runner_settings(&missing).unwrap_err()).contains("write the settings of the runner there first"));
            assert!(refusal("{").contains("does not hold the settings of a runner"));
            assert!(refusal("{}").contains("does not hold the settings of a runner"));
        }

        #[test]
        fn folders_that_are_relative_or_hold_the_settings_are_refused() {
            assert!(refusal(&settings("state", r"C:\Alyvix\work")).contains("state_dir of"));
            assert!(refusal(&settings(r"C:\Alyvix\state", "work")).contains("work_dir of"));
            let (folder, file) = settings_file("");
            std::fs::write(&file, settings(&folder.to_string_lossy(), r"C:\Alyvix\work")).unwrap();
            let error = format!("{:#}", runner_settings(&file).unwrap_err());
            std::fs::remove_dir_all(&folder).unwrap();
            assert!(error.contains("holds the settings file"), "{error}");
        }

        #[test]
        fn a_folder_of_windows_is_changed_by_nobody_else_and_one_of_a_user_is() {
            let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
            assert_eq!(others_who_can_change(&windows).unwrap(), Vec::<String>::new());
            // Every user may add a file here, which a program started from here would load.
            let shared = PathBuf::from(std::env::var_os("ProgramData").unwrap());
            assert!(!others_who_can_change(&shared).unwrap().is_empty());
            let (folder, _) = settings_file("");
            let others = others_who_can_change(&folder);
            std::fs::remove_dir_all(&folder).unwrap();
            assert!(!others.unwrap().is_empty());
        }

        #[test]
        fn the_services_are_installed_only_from_a_folder_that_nobody_else_changes() {
            // A small folder of Windows: only the system and the administrators change it.
            let hosts = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\drivers\etc\hosts");
            check_program_folder(&hosts).unwrap();
            // A folder where every user can add a file, as one made at the root of a disk.
            let (folder, _) = settings_file("");
            let refused = check_program_folder(&folder.join("alyvix-server.exe")).map_err(|error| format!("{error:#}"));
            std::fs::remove_dir_all(&folder).unwrap();
            assert!(refused.unwrap_err().contains("can be changed by"));
        }

        #[test]
        fn settings_that_another_account_can_change_are_refused() {
            // The file belongs to the account of the test: with User Account Control that is
            // refused already. Without it the file passes, and the folder of the runtime, where
            // every user can add a file, is refused.
            let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
            let content = serde_json::json!({
                "orchestrator": "server.example:7444",
                "authority_file": windows.join(r"System32\drivers\etc\hosts"),
                "state_dir": r"C:\Alyvix\state",
                "runtime_home": std::env::var_os("ProgramData").unwrap().to_string_lossy(),
                "browsers": r"C:\Alyvix\browsers",
                "work_dir": r"C:\Alyvix\work",
            });
            let error = refusal(&content.to_string());
            assert!(error.contains("can be changed by"), "{error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use super::{token_line, write_new_runner_token};
    use crate::platform::identity::hex;

    #[test]
    fn a_new_runner_token_goes_into_a_new_or_empty_file_and_its_line_has_the_hash_of_the_file() {
        let folder = std::env::temp_dir().join(format!("alyvix-runner-token-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("token");
        let sha256 = write_new_runner_token(&file).unwrap();
        let token = std::fs::read_to_string(&file).unwrap();
        assert!(token.len() == 64 && token.bytes().all(|digit| digit.is_ascii_hexdigit()), "{token}");
        assert_eq!(sha256, hex(&Sha256::digest(token.as_bytes())));
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&file).unwrap().permissions()) & 0o777, 0o600);
        // The line goes into an entry of runners.json as it is.
        let entry: serde_json::Value = serde_json::from_str(&format!("{{{}}}", token_line(&sha256))).unwrap();
        assert_eq!(entry["token_sha256"], sha256.as_str());

        // A file with a token is not overwritten.
        let error = format!("{:#}", write_new_runner_token(&file).unwrap_err());
        assert!(error.contains("is not empty"), "{error}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), token);
        // An empty file takes a token.
        let empty = folder.join("empty");
        std::fs::write(&empty, "").unwrap();
        let other = write_new_runner_token(&empty).unwrap();
        assert!(other != sha256 && std::fs::metadata(&empty).unwrap().len() == 64);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
