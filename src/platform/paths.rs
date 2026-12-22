// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;

#[cfg(windows)]
use anyhow::Context;
use anyhow::Result;

const ENV_CONFIG_DIR: &str = "ALYVIX_CONFIG_DIR";
const ENV_STATE_DIR: &str = "ALYVIX_STATE_DIR";
const ENV_LOG_DIR: &str = "ALYVIX_LOG_DIR";
const ENV_SERVICE_HOME: &str = "ALYVIX_SERVICE_HOME";
const ENV_CONFIG_FILE: &str = "ALYVIX_CONFIG_FILE";
const ENV_STATIC_DIR: &str = "ALYVIX_STATIC_DIR";

/// Folders used by the service.
///
/// - `config_dir`: files provided by the administrator (config, role mapping, JWT key, web server
///   certificate, Alyvix public keys).
/// - `state_dir`: files written by the service (license, local key pair, channel certificates).
/// - `log_dir`: fallback log files, used when the database is not reachable.
/// - `service_home`: installation folder (fallback location of the static web assets).
///
/// On Windows the first three are all `%ProgramData%\Alyvix`, as for the previous versions.
#[derive(Debug, Clone)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub log_dir: PathBuf,
    pub service_home: PathBuf,
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

impl Paths {
    pub fn resolve() -> Result<Self> {
        let defaults = Self::platform_defaults()?;
        Ok(Self {
            config_dir: env_path(ENV_CONFIG_DIR).unwrap_or(defaults.config_dir),
            state_dir: env_path(ENV_STATE_DIR).unwrap_or(defaults.state_dir),
            log_dir: env_path(ENV_LOG_DIR).unwrap_or(defaults.log_dir),
            service_home: env_path(ENV_SERVICE_HOME).unwrap_or(defaults.service_home),
        })
    }

    #[cfg(windows)]
    fn platform_defaults() -> Result<Self> {
        let data_dir = super::windows::program_data()?.join("Alyvix");
        Ok(Self {
            config_dir: data_dir.clone(),
            state_dir: data_dir.clone(),
            log_dir: data_dir.join("logs"),
            service_home: executable_parent_dir()?,
        })
    }

    #[cfg(unix)]
    fn platform_defaults() -> Result<Self> {
        Ok(Self {
            config_dir: PathBuf::from("/etc/alyvix"),
            state_dir: PathBuf::from("/var/lib/alyvix"),
            log_dir: PathBuf::from("/var/log/alyvix"),
            service_home: PathBuf::from("/usr/lib/alyvix"),
        })
    }

    pub fn config_file(&self) -> PathBuf {
        env_path(ENV_CONFIG_FILE).unwrap_or_else(|| self.config_dir.join("config.json"))
    }

    pub fn mapping_file(&self) -> PathBuf {
        self.config_dir.join("mapping.json")
    }

    /// The `certs` folder of the configuration (JWT key, web server certificates, Alyvix keys).
    pub fn config_certs(&self) -> PathBuf {
        self.config_dir.join("certs")
    }

    /// The `certs` folder of the state (internal CA, local keys, certificates of old versions).
    pub fn state_certs(&self) -> PathBuf {
        self.state_dir.join("certs")
    }

    pub fn jwt_public_key_file(&self) -> PathBuf {
        self.config_certs().join("jwt").join("public.pem")
    }

    pub fn cert_webserver_dir(&self) -> PathBuf {
        self.config_certs().join("webserver")
    }

    /// Web server certificate signed by a certificate authority.
    pub fn cert_webserver_ca_dir(&self) -> PathBuf {
        self.cert_webserver_dir().join("from_ca")
    }

    /// Self-signed web server certificate, used when `cert_webserver_ca_dir` is empty.
    pub fn cert_webserver_selfsigned_dir(&self) -> PathBuf {
        self.cert_webserver_dir().join("self_signed")
    }

    /// Public keys of Alyvix: `public.pem` encrypts the license request,
    /// `signature/public.pem` verifies the license signature.
    pub fn cert_alyvix_dir(&self) -> PathBuf {
        self.config_certs().join("alyvix")
    }

    /// Local key pair: the private key decrypts the license.
    pub fn cert_local_dir(&self) -> PathBuf {
        self.state_certs().join("local")
    }

    /// Channel certificates of the previous versions, moved into the secrets store.
    pub fn cert_nats_dir(&self) -> PathBuf {
        self.state_certs().join("nats")
    }

    /// Channel certificates of the previous versions, moved into the secrets store.
    pub fn cert_otel_dir(&self) -> PathBuf {
        self.state_certs().join("otel")
    }

    /// The secrets store of the orchestrator.
    pub fn secrets_dir(&self) -> PathBuf {
        self.state_dir.join("secrets")
    }

    /// Windows: one file for each account that calls the orchestrator, which only that account
    /// reads: the proof that a caller is the account the system names.
    pub fn proof_dir(&self) -> PathBuf {
        self.state_dir.join("proofs")
    }

    /// The internal CA certificate, readable by every local user.
    pub fn internal_ca_file(&self) -> PathBuf {
        self.state_certs().join("internal").join("ca.crt")
    }

    /// Fallback log files of the orchestrator.
    pub fn orchestrator_log_dir(&self) -> PathBuf {
        self.log_dir.join("orchestrator")
    }

    /// Fallback log files of the web server, the only folder it may write.
    pub fn webserver_log_dir(&self) -> PathBuf {
        self.log_dir.join("webserver")
    }

    /// Fallback log files of the runner service on Windows. On Linux the runner logs to the
    /// journal.
    #[cfg(windows)]
    pub fn runner_log_dir(&self) -> PathBuf {
        self.log_dir.join("runner")
    }

    /// The runners that the orchestrator accepts, each with the hash of its token.
    pub fn runners_file(&self) -> PathBuf {
        self.config_dir.join("runners.json")
    }

    /// The settings of a runner.
    pub fn runner_settings_file(&self) -> PathBuf {
        self.config_dir.join("runner.json")
    }

    pub fn license_dir(&self) -> PathBuf {
        self.state_dir.join("license")
    }

    pub fn license_file(&self) -> PathBuf {
        self.license_dir().join("license.txt")
    }

    /// File holding the server id on Linux (the registry value `HKLM\Software\Alyvix\server_id` on Windows).
    #[cfg(unix)]
    pub fn server_id_file(&self) -> PathBuf {
        self.config_dir.join("server_id")
    }

    /// Static web assets served under `/static`: next to the executable on Windows.
    pub fn static_dir(&self) -> PathBuf {
        if let Some(dir) = env_path(ENV_STATIC_DIR) {
            return dir;
        }
        if cfg!(windows) {
            std::env::current_exe()
                .ok()
                .and_then(|executable| executable.parent().map(|dir| dir.join("static")))
                .unwrap_or_else(|| self.service_home.join("static"))
        } else {
            PathBuf::from("/usr/share/alyvix/static")
        }
    }

    /// The agent started by the logon task of every Alyvix session.
    pub fn client_script(&self) -> PathBuf {
        self.service_home.join("alyvix_client").join("alyvix_client.py")
    }

    /// Folders the orchestrator writes into; they are created at its start.
    pub fn writable_dirs(&self) -> [PathBuf; 3] {
        [self.license_dir(), self.cert_local_dir(), self.internal_ca_file().parent().map(PathBuf::from).unwrap_or_default()]
    }
}

/// The service is installed as `<service home>/<program folder>/alyvix-server[.exe]`.
#[cfg(windows)]
fn executable_parent_dir() -> Result<PathBuf> {
    let executable = std::env::current_exe().context("resolve the path of the executable")?;
    executable
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .context("the executable has no parent folder")
}
