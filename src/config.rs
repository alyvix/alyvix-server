// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Typed view of `config.json`.
//!
//! Every value can be overridden with an `ALYVIX_` environment variable, using `__` as the nesting
//! separator, e.g. `ALYVIX_SERVER__DATABASE__NAME`, except the database password: on Windows the
//! environment of a service is stored in the registry, readable by every user.
//!
//! The database password is written in clear text by the admin as `server.database.password`;
//! the orchestrator encrypts it at its next start into `encrypted_password`
//! ([`encrypt_database_password`]). With `server.database.password_file` the password comes from
//! its own file; `config.json` then holds no password and is never rewritten. On Linux that file
//! is a secret mounted by the platform and is only read; on Windows the orchestrator encrypts it
//! ([`encrypt_password_file`]).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
#[cfg(windows)]
use base64::Engine as _;
#[cfg(windows)]
use base64::engine::general_purpose::STANDARD as BASE64;
use figment::Figment;
use figment::providers::{Data, Env, Format, Json};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::auth::MappingRules;
use crate::platform::Paths;
use crate::platform::files::write_atomic;
#[cfg(windows)]
use crate::secrets::dpapi;
use crate::secrets::{MasterKey, SecretKey, SecretStore, SecretString};

/// Associated data of `encrypted_password`, so the value cannot be moved to another secret.
const PASSWORD_AAD: &str = "config.json:server.database.password";
/// Start of a password file that the orchestrator encrypted; the rest is the DPAPI blob in base64.
const PASSWORD_FILE_PREFIX: &str = "alyvix-password-file:v1:dpapi:";
/// Not a secret: it ties the DPAPI blob to this use.
#[cfg(windows)]
const PASSWORD_FILE_ENTROPY: &[u8] = b"Alyvix Server database password file v1";

#[derive(Debug, Clone, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub system: SystemConfig,
    pub server: ServerConfig,
    /// `"sessions"` in the files of the previous versions.
    #[serde(default, alias = "sessions")]
    pub agents: AgentsConfig,
    #[serde(default)]
    pub orchestrator: OrchestratorConfig,
    #[serde(default)]
    pub alpha: AlphaConfig,
}

/// Desktop sessions of the agents, kept alive by the orchestrator. Durations are in seconds; zero
/// or a missing value means the default, as in the previous service.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AgentsConfig {
    #[serde(default)]
    pub rdp_availability_check_period: u64,
    #[serde(default)]
    pub rdp_disconnection_check_attempts: u32,
    #[serde(default)]
    pub rdp_disconnection_check_period: u64,
    #[serde(default)]
    pub delay_start: u64,
    /// Windows: an account that is an administrator or a backup operator of the machine may be
    /// the account of an agent. Off by default: a test case of such an agent could read what
    /// only the system may read.
    #[serde(default)]
    pub allow_administrators: bool,
}

fn seconds_or(value: u64, default: u64) -> Duration {
    Duration::from_secs(if value == 0 { default } else { value })
}

impl AgentsConfig {
    pub fn check_period(&self) -> Duration {
        seconds_or(self.rdp_availability_check_period, 8)
    }

    pub fn check_attempts(&self) -> u32 {
        if self.rdp_disconnection_check_attempts == 0 { 3 } else { self.rdp_disconnection_check_attempts }
    }

    pub fn retry_period(&self) -> Duration {
        seconds_or(self.rdp_disconnection_check_period, 2)
    }

    pub fn delay_start(&self) -> Duration {
        seconds_or(self.delay_start, 3)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SystemConfig {
    #[serde(default)]
    pub test_case_path: String,
    /// Folder with the Python executable of Alyvix; empty means the default one (see
    /// `Settings::python_home`).
    #[serde(default)]
    pub python_home: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    pub database: DatabaseConfig,
    #[serde(default)]
    pub web_api: WebApiConfig,
    #[serde(default = "default_log_level")]
    pub log_level: String,
    /// Print one line per HTTP request on the console. The lines stay out of the `log` table.
    #[serde(default)]
    pub access_log: bool,
    // The alias is the name as the environment gives it: its keys arrive in lower case.
    #[serde(rename = "webapi_payload_MB", alias = "webapi_payload_mb", default = "default_payload_mb")]
    pub webapi_payload_mb: f64,
    #[serde(default = "default_port")]
    pub port: u16,
    /// The disk space that a tenant may use in the database, in MiB, when the tenant has no
    /// quota of its own. 0: no limit.
    #[serde(default = "default_tenant_storage_quota_mb")]
    pub tenant_storage_quota_mb: u32,
    /// Removed: every request needs a valid token. Read only to warn that it is ignored.
    #[serde(default)]
    pub jwt_bypass_address: Option<serde_json::Value>,
    /// Python folder of the old service; still honoured when `system.python_home` is empty.
    #[serde(default)]
    pub python_home: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseConfig {
    pub username: String,
    /// Clear text, only until the orchestrator encrypts it.
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub encrypted_password: Option<String>,
    /// A file that holds the password and nothing else, read by the orchestrator at every start.
    /// It takes the place of `password` and `encrypted_password`.
    #[serde(default)]
    pub password_file: Option<PathBuf>,
    #[serde(default = "default_db_port")]
    pub port: u16,
    #[serde(default = "default_db_host")]
    pub host: String,
    #[serde(default = "default_db_name")]
    pub name: String,
    #[serde(default = "default_pool_size")]
    pub pool_size: u32,
    /// CA certificate that signed the PostgreSQL server certificate. TLS with a verified
    /// certificate is mandatory.
    #[serde(default)]
    pub ssl_root_cert: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WebApiConfig {
    /// Timeout, in seconds, of the requests sent to the agents.
    #[serde(default = "default_agent_timeout")]
    pub timeout_ext_to_int: f64,
}

impl Default for WebApiConfig {
    fn default() -> Self {
        Self {
            timeout_ext_to_int: default_agent_timeout(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct OrchestratorConfig {
    /// Port of the orchestrator's internal endpoint, always on 127.0.0.1.
    #[serde(default = "default_orchestrator_port")]
    pub port: u16,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self { port: default_orchestrator_port() }
    }
}

/// The new test cases, which run headless (`src/alpha`). Nothing of them exists while `enabled`
/// is false.
#[derive(Debug, Clone, Deserialize)]
pub struct AlphaConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Folder of the Python executable of the runtime of the new test cases: its own environment,
    /// apart from `system.python_home` of Alyvix 3. Empty: no test case runs on this machine.
    #[serde(default)]
    pub runtime_home: String,
    /// The longest time of one run, in minutes. After it the run is killed and stored as failed.
    #[serde(default = "default_run_time_limit_minutes")]
    pub run_time_limit_minutes: u32,
    #[serde(default)]
    pub runner: AlphaRunnerConfig,
    /// A second issuer of signed tokens, for the routes of the new test cases only. Missing:
    /// only the tokens of the key file and the personal access tokens are taken.
    #[serde(default)]
    pub identity_provider: Option<IdentityProviderConfig>,
}

impl Default for AlphaConfig {
    fn default() -> Self {
        Self { enabled: false, runtime_home: String::new(), run_time_limit_minutes: default_run_time_limit_minutes(), runner: AlphaRunnerConfig::default(), identity_provider: None }
    }
}

/// An identity provider that speaks OpenID Connect, where the users of the new test cases sign
/// in.
#[derive(Debug, Clone, Deserialize)]
pub struct IdentityProviderConfig {
    /// The `iss` of its tokens, letter for letter.
    pub issuer: String,
    /// Where its public keys are read (`jwks_uri` of its discovery document), over HTTPS.
    pub jwks_url: String,
    /// The `aud` that its tokens must name: the client of Alyvix at the provider.
    pub audience: String,
    /// The roles and the tenants in the claims of its tokens, written as `mapping.json`.
    pub mapping: MappingRules,
}

/// The runners: places outside the server that execute runs.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AlphaRunnerConfig {
    /// Address and port where the orchestrator listens for runners, for example
    /// `0.0.0.0:7444`. Empty: no runner can connect.
    #[serde(default)]
    pub listen: String,
}

fn default_log_level() -> String {
    "error".to_owned()
}
fn default_payload_mb() -> f64 {
    10.0
}
fn default_port() -> u16 {
    443
}
fn default_tenant_storage_quota_mb() -> u32 {
    51_200
}
fn default_orchestrator_port() -> u16 {
    7443
}
fn default_run_time_limit_minutes() -> u32 {
    30
}
fn default_db_port() -> u16 {
    5432
}
fn default_db_host() -> String {
    "localhost".to_owned()
}
fn default_db_name() -> String {
    "alyvix_server".to_owned()
}
fn default_pool_size() -> u32 {
    10
}
fn default_agent_timeout() -> f64 {
    60.0
}

/// Values given on the command line, stronger than `config.json` and the environment.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub port: Option<u16>,
    pub database: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Off,
    Error,
    Debug,
}

impl Settings {
    pub fn load(paths: &Paths, overrides: &Overrides) -> Result<Self> {
        let file = paths.config_file();
        let mut settings = Self::read(Json::file_exact(&file), &file)?;
        if let Some(port) = overrides.port {
            settings.server.port = port;
        }
        if let Some(name) = &overrides.database {
            settings.server.database.name.clone_from(name);
        }
        if settings.server.jwt_bypass_address.is_some() {
            tracing::warn!("server.jwt_bypass_address in config.json is ignored: every request needs a valid token");
        }
        Ok(settings)
    }

    /// `text` read as the content of `file` at a start of the server: `--configure` checks a new
    /// configuration with it before writing it.
    pub fn from_text(text: &str, file: &Path) -> Result<Self> {
        Self::read(Json::string(text), file)
    }

    /// The members of `config.json`, with the `ALYVIX_` variables over them (never a password:
    /// see `names_a_password`), and the checks that
    /// do not fit in the types.
    fn read(source: Data<Json>, file: &Path) -> Result<Self> {
        let environment = Env::prefixed("ALYVIX_").filter(|key| !names_a_password(key.as_str())).split("__");
        let settings: Self = Figment::new()
            .merge(source)
            .merge(environment)
            .extract()
            .with_context(|| format!("invalid configuration in {}", file.display()))?;
        settings.server.database.check_password_source().with_context(|| format!("invalid configuration in {}", file.display()))?;
        Ok(settings)
    }

    /// Folder of the Python of Alyvix (today used by the agent logon task); empty means
    /// `python.exe` on `PATH` (Windows) or `/usr/bin/python3` (Linux).
    pub fn python_home(&self) -> &str {
        if self.system.python_home.is_empty() {
            &self.server.python_home
        } else {
            &self.system.python_home
        }
    }

    /// `off`, `debug` or `error`; any other value means `error`.
    pub fn log_level(&self) -> LogLevel {
        match self.server.log_level.to_ascii_lowercase().as_str() {
            "off" => LogLevel::Off,
            "debug" => LogLevel::Debug,
            _ => LogLevel::Error,
        }
    }

    pub fn testcase_path(&self) -> &str {
        &self.system.test_case_path
    }

    pub fn agent_timeout(&self) -> Duration {
        Duration::try_from_secs_f64(self.server.web_api.timeout_ext_to_int)
            .unwrap_or(Duration::from_secs(60))
    }

    pub fn webapi_payload_bytes(&self) -> f64 {
        self.server.webapi_payload_mb * 1_000_000.0
    }
}

impl DatabaseConfig {
    /// The password comes from one place: with two, nobody could tell which one is in use.
    fn check_password_source(&self) -> Result<()> {
        if self.password_file.is_some() && (self.password.is_some() || self.encrypted_password.is_some()) {
            bail!("server.database.password_file is set: remove password and encrypted_password from server.database");
        }
        Ok(())
    }
}

/// The content of a password file, without the line end that editors and secret tools add.
fn read_password_text(file: &Path) -> Result<String> {
    let mut text = std::fs::read_to_string(file).with_context(|| format!("read the database password file {}", file.display()))?;
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    if text.is_empty() {
        bail!("the database password file {} is empty", file.display());
    }
    Ok(text)
}

/// The password in `server.database.password_file`: the file as it is, or decrypted when the
/// orchestrator encrypted it ([`encrypt_password_file`]).
fn read_password_file(file: &Path) -> Result<SecretString> {
    let text = read_password_text(file)?;
    let Some(encoded) = text.strip_prefix(PASSWORD_FILE_PREFIX) else {
        return Ok(SecretString::new(text));
    };
    #[cfg(windows)]
    {
        let blob = BASE64.decode(encoded).with_context(|| format!("the database password file {} is damaged", file.display()))?;
        let clear = dpapi::unprotect(&blob, PASSWORD_FILE_ENTROPY).with_context(|| {
            format!("the database password file {} cannot be decrypted on this machine: write the password in it again", file.display())
        })?;
        Ok(SecretString::new(String::from_utf8(clear).context("the decrypted database password is not text")?))
    }
    #[cfg(unix)]
    {
        let _ = encoded;
        bail!("the database password file {} was encrypted on a Windows machine: write the password in it again", file.display())
    }
}

/// Windows: a clear password file becomes one line, [`PASSWORD_FILE_PREFIX`] and the password
/// wrapped with DPAPI in machine scope, so a copy or a backup of the file is useless on another
/// machine. To change the password, write the clear one in the file again. Returns whether the
/// file was rewritten.
///
/// Linux: nothing is done. A secret mounted by a container platform is read-only, and there is
/// no protection bound to the machine.
pub fn encrypt_password_file(file: &Path) -> Result<bool> {
    #[cfg(windows)]
    {
        let text = read_password_text(file)?;
        if text.starts_with(PASSWORD_FILE_PREFIX) {
            return Ok(false);
        }
        let blob = dpapi::protect(text.as_bytes(), PASSWORD_FILE_ENTROPY)?;
        // Every program of this machine can unwrap the blob: it is as secret as the password.
        crate::platform::files::write_secret(file, format!("{PASSWORD_FILE_PREFIX}{}\n", BASE64.encode(blob)).as_bytes())?;
        Ok(true)
    }
    #[cfg(unix)]
    {
        let _ = file;
        Ok(false)
    }
}

/// The database password, as the orchestrator sees it: the content of `password_file`, or
/// `encrypted_password` of `config.json`, or the copy in the secrets store when the file has
/// none or it does not decrypt.
pub fn database_password(config: &DatabaseConfig, store: &SecretStore) -> Result<SecretString> {
    if let Some(file) = &config.password_file {
        return read_password_file(file);
    }
    if let Some(sealed) = &config.encrypted_password {
        match store.unseal(PASSWORD_AAD, sealed) {
            Ok(password) => return Ok(password),
            Err(err) => tracing::error!("encrypted_password of config.json cannot be decrypted, the stored copy is used: {err:#}"),
        }
    }
    store.get(SecretKey::DatabasePassword)?.context(
        "no database password: write it as server.database.password in config.json and start the Alyvix Orchestrator",
    )
}

/// The orchestrator encrypts the database password: a clear `server.database.password` in `config.json` becomes
/// `encrypted_password` (and a copy in the secrets store). Only that member changes; every other
/// byte of the file, formatting and order included, stays as it is. Returns whether the file was
/// rewritten.
pub fn encrypt_database_password(file: &Path, store: &SecretStore) -> Result<bool> {
    let text = std::fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?;
    let Some(password) = find_member(&text, "password")? else {
        // Keep the stored copy in step with the file, in case the file is restored from a backup.
        if let Some(sealed) = find_member(&text, "encrypted_password")? {
            let value: String = serde_json::from_str(&text[sealed.value.clone()])?;
            if let Ok(password) = store.unseal(PASSWORD_AAD, &value)
                && store.get(SecretKey::DatabasePassword).ok().flatten().as_ref() != Some(&password)
            {
                store.put(SecretKey::DatabasePassword, password.expose())?;
            }
        }
        return Ok(false);
    };
    let clear: String = serde_json::from_str(&text[password.value.clone()]).context("server.database.password must be a string")?;
    if clear.is_empty() {
        bail!("server.database.password in {} is empty", file.display());
    }
    store.put(SecretKey::DatabasePassword, &clear)?;
    let sealed = serde_json::to_string(&store.seal(PASSWORD_AAD, &clear)?)?;

    // An older encrypted_password is replaced by the new one.
    let text = match find_member(&text, "encrypted_password")? {
        Some(old) => remove_member(&text, &old)?,
        None => text,
    };
    let password = find_member(&text, "password")?.context("server.database.password vanished")?;
    let mut rewritten = String::with_capacity(text.len() + sealed.len());
    rewritten.push_str(&text[..password.key.start]);
    rewritten.push_str("\"encrypted_password\"");
    rewritten.push_str(&text[password.key.end..password.value.start]);
    rewritten.push_str(&sealed);
    rewritten.push_str(&text[password.value.end..]);
    serde_json::from_str::<serde_json::Value>(&rewritten).context("the rewritten configuration is not valid JSON")?;
    write_atomic(file, rewritten.as_bytes())?;
    Ok(true)
}

/// `--new-master-key`: encrypt `encrypted_password` again with the next master key.
pub fn reseal_database_password(file: &Path, store: &SecretStore, next: &MasterKey) -> Result<()> {
    let text = std::fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?;
    let Some(member) = find_member(&text, "encrypted_password")? else {
        return Ok(());
    };
    let sealed: String = serde_json::from_str(&text[member.value.clone()])?;
    let password = store.unseal(PASSWORD_AAD, &sealed)?;
    let resealed = serde_json::to_string(&crate::secrets::seal_with(next, PASSWORD_AAD, password.expose())?)?;
    let rewritten = format!("{}{resealed}{}", &text[..member.value.start], &text[member.value.end..]);
    write_atomic(file, rewritten.as_bytes())
}

/// Byte ranges of one member of `server.database` in the text of `config.json`: the key with its
/// quotes, and the value.
struct Member {
    key: std::ops::Range<usize>,
    value: std::ops::Range<usize>,
}

type Object<'a> = IndexMap<String, &'a RawValue>;

/// Offset of `inner` inside `outer`, both slices of the same string.
fn offset(outer: &str, inner: &str) -> usize {
    inner.as_ptr() as usize - outer.as_ptr() as usize
}

fn find_member(text: &str, name: &str) -> Result<Option<Member>> {
    let root: Object<'_> = serde_json::from_str(text).context("config.json is not a JSON object")?;
    let Some(server) = root.get("server") else {
        return Ok(None);
    };
    let server: Object<'_> = serde_json::from_str(server.get()).context("server must be an object")?;
    let Some(database) = server.get("database") else {
        return Ok(None);
    };
    let database: Object<'_> = serde_json::from_str(database.get()).context("server.database must be an object")?;
    let Some(value) = database.get(name) else {
        return Ok(None);
    };
    let start = offset(text, value.get());
    let value = start..start + value.get().len();
    // Between the key and its value there are only blanks and the colon.
    let before = text[..start].trim_end();
    let before = before.strip_suffix(':').context("unexpected text before a value")?.trim_end();
    let quoted = format!("\"{name}\"");
    if !before.ends_with(&quoted) {
        bail!("server.database.{name}: the key is written with escape sequences, rewrite it plainly");
    }
    let key = before.len() - quoted.len()..before.len();
    Ok(Some(Member { key, value }))
}

/// The text without one member, together with the comma that separated it from its neighbour.
fn remove_member(text: &str, member: &Member) -> Result<String> {
    let after = &text[member.value.end..];
    let trimmed = after.trim_start();
    if let Some(rest) = trimmed.strip_prefix(',') {
        // Not the last member: from its key to the next key, so the next one takes its place
        // (and its indentation).
        let resume = text.len() - rest.trim_start().len();
        return Ok(format!("{}{}", &text[..member.key.start], &text[resume..]));
    }
    // The last member: drop the comma before it.
    let before = text[..member.key.start].trim_end();
    let comma = before.strip_suffix(',').context("unexpected text before a member")?;
    Ok(format!("{}{}", comma, &text[member.value.end..]))
}

/// True for a variable that would set a password. The name is compared without its case: the
/// variables are usually written in capitals.
fn names_a_password(variable: &str) -> bool {
    variable.to_ascii_lowercase().contains("password")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::MasterKey;

    #[test]
    fn a_password_is_never_read_from_the_environment() {
        for variable in ["SERVER__DATABASE__PASSWORD", "server__database__password", "Server__Database__Password_File"] {
            assert!(names_a_password(variable), "{variable}");
        }
        assert!(!names_a_password("SERVER__DATABASE__NAME"));
    }

    #[test]
    fn the_payload_limit_has_the_name_the_environment_gives_it_too() {
        for name in ["webapi_payload_MB", "webapi_payload_mb"] {
            let settings: Settings =
                serde_json::from_str(&format!(r#"{{"server": {{"{name}": 7, "database": {{"username": "alyvix"}}}}}}"#)).unwrap();
            assert_eq!(settings.server.webapi_payload_mb, 7.0, "{name}");
        }
    }

    fn store() -> (PathBuf, SecretStore) {
        let dir = std::env::temp_dir().join(format!("alyvix-config-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("secrets")).unwrap();
        MasterKey::generate().save(&dir.join("secrets").join("master.key")).unwrap();
        let store = SecretStore::open(&dir.join("secrets"), false).unwrap();
        (dir, store)
    }

    const ORIGINAL: &str = "{\n  \"system\": {\"test_case_path\": \"C:\\\\tests\"},\n  \"server\": {\n    \"port\": 443,\n    \"database\": {\n      \"username\": \"alyvix\",\n      \"password\": \"s3cret \\\" pass\",\n      \"host\": \"localhost\"\n    }\n  }\n}\n";

    #[test]
    fn the_new_test_cases_are_off_until_the_switch_is_on() {
        let off: Settings = serde_json::from_str(r#"{"server": {"database": {"username": "alyvix"}}}"#).unwrap();
        assert!(!off.alpha.enabled);
        assert!(off.alpha.runtime_home.is_empty());
        assert!(off.alpha.runner.listen.is_empty());
        assert_eq!(off.alpha.run_time_limit_minutes, 30);
        let on: Settings = serde_json::from_str(
            r#"{"server": {"database": {"username": "alyvix"}}, "alpha": {"enabled": true, "runtime_home": "/opt/alyvix/bin"}}"#,
        )
        .unwrap();
        assert!(on.alpha.enabled);
        assert_eq!(on.alpha.runtime_home, "/opt/alyvix/bin");
        assert_eq!(on.alpha.run_time_limit_minutes, 30);
    }

    #[test]
    fn clear_password_becomes_encrypted_and_nothing_else_changes() {
        let (dir, store) = store();
        let file = dir.join("config.json");
        std::fs::write(&file, ORIGINAL).unwrap();
        assert!(encrypt_database_password(&file, &store).unwrap());
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains("s3cret"));
        let before = ORIGINAL.split("\"password\"").next().unwrap();
        assert!(text.starts_with(before));
        assert!(text.ends_with(",\n      \"host\": \"localhost\"\n    }\n  }\n}\n"));
        let settings: serde_json::Value = serde_json::from_str(&text).unwrap();
        let sealed = settings["server"]["database"]["encrypted_password"].as_str().unwrap();
        assert_eq!(store.unseal(PASSWORD_AAD, sealed).unwrap().expose(), "s3cret \" pass");
        assert_eq!(store.get(SecretKey::DatabasePassword).unwrap().unwrap().expose(), "s3cret \" pass");
        // Nothing to do the second time.
        assert!(!encrypt_database_password(&file, &store).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_new_clear_password_replaces_the_encrypted_one() {
        let (dir, store) = store();
        let file = dir.join("config.json");
        std::fs::write(&file, ORIGINAL).unwrap();
        encrypt_database_password(&file, &store).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        let changed = text.replace("\"host\": \"localhost\"", "\"host\": \"localhost\",\n      \"password\": \"new one\"");
        std::fs::write(&file, &changed).unwrap();
        assert!(encrypt_database_password(&file, &store).unwrap());
        let text = std::fs::read_to_string(&file).unwrap();
        let settings: serde_json::Value = serde_json::from_str(&text).unwrap();
        let database = settings["server"]["database"].as_object().unwrap();
        assert!(!database.contains_key("password"));
        assert_eq!(text.matches("encrypted_password").count(), 1);
        let sealed = database["encrypted_password"].as_str().unwrap();
        assert_eq!(store.unseal(PASSWORD_AAD, sealed).unwrap().expose(), "new one");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn database(members: serde_json::Value) -> DatabaseConfig {
        let mut config = serde_json::json!({"username": "alyvix"});
        config.as_object_mut().unwrap().extend(members.as_object().unwrap().clone());
        serde_json::from_value(config).unwrap()
    }

    #[test]
    fn the_password_file_is_read_and_config_json_stays_as_it_is() {
        let (dir, store) = store();
        let secret = dir.join("db_password");
        let file = dir.join("config.json");
        let text = serde_json::json!({"server": {"database": {"username": "alyvix", "password_file": secret}}}).to_string();
        std::fs::write(&file, &text).unwrap();

        // Only the last line end is dropped: blanks can be part of a password.
        std::fs::write(&secret, " s3cret \r\n").unwrap();
        let config = database(serde_json::json!({"password_file": secret}));
        assert_eq!(database_password(&config, &store).unwrap().expose(), " s3cret ");

        assert!(!encrypt_database_password(&file, &store).unwrap());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        assert!(store.get(SecretKey::DatabasePassword).unwrap().is_none());

        // An empty file is an error, also when the secrets store has an older password.
        store.put(SecretKey::DatabasePassword, "older").unwrap();
        std::fs::write(&secret, "\n").unwrap();
        assert!(database_password(&config, &store).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_clear_password_file_becomes_encrypted_and_is_still_read() {
        // The encrypted file is written closed, with the Administrators as its owner: that needs
        // an administrator.
        if !crate::platform::identity::current_process_is_admin() {
            return;
        }
        let (dir, store) = store();
        let secret = dir.join("db_password");
        std::fs::write(&secret, "s3cret \" pass\r\n").unwrap();
        let config = database(serde_json::json!({"password_file": secret}));

        assert!(encrypt_password_file(&secret).unwrap());
        let text = std::fs::read_to_string(&secret).unwrap();
        assert!(text.starts_with(PASSWORD_FILE_PREFIX));
        assert!(!text.contains("s3cret"));
        assert_eq!(database_password(&config, &store).unwrap().expose(), "s3cret \" pass");
        // Nothing to do the second time.
        assert!(!encrypt_password_file(&secret).unwrap());
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), text);

        // A blob that DPAPI does not accept is an error, not a password.
        std::fs::write(&secret, format!("{PASSWORD_FILE_PREFIX}AAAA")).unwrap();
        assert!(database_password(&config, &store).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_password_file_excludes_the_other_two_members() {
        assert!(database(serde_json::json!({"password_file": "secret"})).check_password_source().is_ok());
        assert!(database(serde_json::json!({"password": "clear"})).check_password_source().is_ok());
        for other in ["password", "encrypted_password"] {
            let config = database(serde_json::json!({"password_file": "secret", other: "value"}));
            assert!(config.check_password_source().is_err(), "{other}");
        }
    }
}
