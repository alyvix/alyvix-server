// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The permissions of every file and folder of Alyvix,
//! applied at every start of the orchestrator and by `--fix-permissions`.
//!
//! | Item | Windows | Linux |
//! | --- | --- | --- |
//! | data folder, the `certs` folders themselves | Admins full, Users read, nobody else creates | root 0755 |
//! | `config.json`, `mapping.json`, `certs/jwt`, `certs/webserver` | Admins full, web server read | root:alyvix-web 0640 / 0750 |
//! | `server_id` (a file on Linux only) | a registry value that users read | root:alyvix-web 0640 |
//! | `certs/internal/ca.crt` | Admins full, Users read | root 0644 |
//! | `secrets/`, `license/`, `certs/local/`, orchestrator logs | Admins only | root 0700 / 0600 |
//! | `proofs/` (made by `super::proof`) | Admins only; each file also read by its account | none |
//! | web server logs | Admins full, web server modify | alyvix-web 0750 |
//! | the file of `server.database.password_file` | Admins only, content encrypted with DPAPI | checked, not set: root 0400 or 0600 |

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

#[cfg(windows)]
use anyhow::bail;
use anyhow::{Context, Result};
use rcgen::{CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, KeyPair, PKCS_ECDSA_P256_SHA256, SanType};
use time::{Duration, OffsetDateTime};

use crate::platform::files::write_atomic;
use crate::platform::identity::AccountId;
use crate::platform::{Paths, acl};

const CERT_FILE: &str = "cert.crt";
const KEY_FILE: &str = "cert.key";

fn apply(errors: &mut Vec<String>, path: &Path, what: &str, set: impl FnOnce(&Path) -> Result<()>) {
    if !path.exists() {
        return;
    }
    if let Err(err) = set(path) {
        errors.push(format!("{what} ({}): {err:#}", path.display()));
    }
}

/// Refuses an item that the services trust when it is a link, or does not belong to an
/// administrator or to the system. Returns whether it is a folder.
#[cfg(windows)]
fn refuse_foreign(path: &Path, data: &Path) -> Result<bool> {
    use crate::platform::identity::{ADMINISTRATORS_SID, account_name};

    const TRUSTED: &str = "The services trust what the data folder holds (the configuration, the keys, the certificates), \
                           and before Alyvix is installed every user of this machine can put files there.";
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return Ok(false);
    };
    if metadata.file_type().is_symlink() {
        bail!(
            "{} is a link. {TRUSTED} Put the real file or folder in its place, or delete the link, then run this again.",
            path.display()
        );
    }
    let owner = acl::owner(path).with_context(|| format!("read the owner of {}", path.display()))?;
    if !acl::owns_the_machine(&owner) {
        bail!(
            "{} belongs to {}, not to the Administrators or to the system. {TRUSTED} If you put it there yourself, give the \
             data folder to the Administrators from an elevated prompt with: icacls \"{}\" /setowner *{ADMINISTRATORS_SID} /T /L. \
             Otherwise look at what it holds and delete it. Then run this again.",
            path.display(),
            account_name(&owner),
            data.display()
        );
    }
    Ok(metadata.is_dir())
}

/// `refuse_foreign` for each item, and for everything that a folder holds.
#[cfg(windows)]
fn refuse_foreign_trees(items: Vec<PathBuf>, data: &Path) -> Result<()> {
    let mut pending = items;
    while let Some(path) = pending.pop() {
        if refuse_foreign(&path, data)? {
            for entry in std::fs::read_dir(&path).with_context(|| format!("read {}", path.display()))? {
                pending.push(entry.with_context(|| format!("read {}", path.display()))?.path());
            }
        }
    }
    Ok(())
}

/// Windows, until the orchestrator has started once: every user can create a folder in
/// `%ProgramData%`, so the data folder of Alyvix can be there before Alyvix is installed, with a
/// configuration, a master key or a certificate authority that somebody else chose. The owner of
/// an item is who created it, so what the services trust must belong to the administrators or
/// to the system. The first start gives everything to the Administrators, closes the folder and
/// writes the server id: from then on nothing is checked here.
#[cfg(windows)]
pub fn refuse_foreign_items(paths: &Paths) -> Result<()> {
    if crate::platform::read_server_id(paths).is_ok() {
        return Ok(());
    }
    let mut roots = vec![&paths.config_dir, &paths.state_dir, &paths.log_dir];
    roots.dedup();
    for root in roots {
        // The folder is closed before what it holds is read, so that nothing new appears meanwhile.
        if refuse_foreign(root, root)? {
            acl::data_root(root).with_context(|| format!("protect {}", root.display()))?;
        }
    }
    let trusted = vec![
        paths.config_file(),
        paths.mapping_file(),
        paths.config_certs(),
        paths.state_certs(),
        paths.secrets_dir(),
        paths.license_dir(),
        paths.proof_dir(),
    ];
    refuse_foreign_trees(trusted, &paths.state_dir)
}

/// Apply the whole table. Returns the items that could not be protected; the caller logs them.
pub fn apply_all(paths: &Paths, web_server: Option<&AccountId>) -> Vec<String> {
    let mut errors = Vec::new();
    for root in [&paths.config_dir, &paths.state_dir, &paths.log_dir] {
        apply(&mut errors, root, "data folder", acl::data_root);
    }
    apply(&mut errors, &paths.config_file(), "config.json", |path| acl::readable_by_web_server(path, web_server));
    apply(&mut errors, &paths.mapping_file(), "mapping.json", |path| acl::readable_by_web_server(path, web_server));
    // The web server names this server in the reports it takes, and the orchestrator creates the
    // file for root only.
    #[cfg(unix)]
    apply(&mut errors, &paths.server_id_file(), "server id", |path| acl::readable_by_web_server(path, web_server));
    // The web server must pass through certs to its certificate and to the JWT key. The folder is
    // created with the file mask of the service, so for root only, when the certificate is made.
    apply(&mut errors, &paths.config_certs(), "certificates folder of the configuration", acl::data_root);
    let jwt_dir = paths.jwt_public_key_file().parent().map(Path::to_path_buf).unwrap_or_default();
    apply(&mut errors, &jwt_dir, "JWT key", |path| acl::readable_by_web_server(path, web_server));
    apply(&mut errors, &paths.cert_webserver_dir(), "web server certificate", |path| {
        acl::readable_by_web_server(path, web_server)
    });
    let internal_dir = paths.internal_ca_file().parent().map(Path::to_path_buf).unwrap_or_default();
    // The agents must reach certs/internal/ca.crt; the other folders of certs keep their own rights.
    if let Some(certs_dir) = internal_dir.parent() {
        apply(&mut errors, certs_dir, "certificates folder", acl::data_root);
    }
    apply(&mut errors, &internal_dir, "internal CA certificate", |path| acl::readable_by_everyone(path, web_server));
    apply(&mut errors, &paths.secrets_dir(), "secrets store", acl::private);
    apply(&mut errors, &paths.license_dir(), "license", acl::private);
    apply(&mut errors, &paths.cert_local_dir(), "license keys", acl::private);
    apply(&mut errors, &paths.orchestrator_log_dir(), "orchestrator logs", acl::private);
    apply(&mut errors, &paths.webserver_log_dir(), "web server logs", |path| acl::writable_by_web_server(path, web_server));
    errors
}

/// The code that every service and every agent runs (the install folder, the Python of
/// the agents) must be writable only by root (Windows: by the administrators and the system).
/// Returns the folders that are not; the caller logs them. Only the folder itself is read, not
/// what it holds.
pub fn shared_code_problems(paths: &Paths, python_home: &str) -> Vec<String> {
    let mut folders = vec![paths.service_home.clone()];
    if !python_home.is_empty() {
        folders.push(PathBuf::from(python_home));
    }
    folders
        .iter()
        .filter_map(|folder| {
            let others = others_who_can_change(folder)?;
            Some(format!("{} can be changed by {others}: every agent runs code from it", folder.display()))
        })
        .collect()
}

/// Who else can change `folder`, for the message; `None` when nobody can, or when the folder
/// cannot be read (a missing folder is reported where it is used).
fn others_who_can_change(folder: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let metadata = std::fs::metadata(folder).ok()?;
        (metadata.uid() != 0 || metadata.mode() & 0o022 != 0).then(|| "users other than root".to_owned())
    }
    #[cfg(windows)]
    {
        let others = acl::others_who_can_change(folder).ok()?;
        (!others.is_empty()).then(|| others.join(", "))
    }
}

/// The file of `server.database.password_file` must be closed to everybody but the
/// administrators, so that the web server account cannot read it. Windows: the permissions are
/// set here. Linux: they are only checked, because a secret mounted by a container platform is
/// read-only.
pub fn protect_password_file(file: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let metadata = std::fs::metadata(file).with_context(|| format!("read the database password file {}", file.display()))?;
        anyhow::ensure!(
            metadata.uid() == 0 && metadata.mode() & 0o077 == 0,
            "the database password file {} must belong to root and have mode 0400 or 0600",
            file.display()
        );
        Ok(())
    }
    #[cfg(windows)]
    acl::private(file)
}

/// Create the folders both services need, before the permissions are applied.
pub fn create_folders(paths: &Paths) -> Result<()> {
    for dir in paths.writable_dirs().iter().chain([&paths.orchestrator_log_dir(), &paths.webserver_log_dir()]) {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    Ok(())
}

/// The web server's public HTTPS certificate: a certificate of a recognised CA in
/// `certs/webserver/from_ca` wins; otherwise a self-signed one is created once in
/// `certs/webserver/self_signed`. Returns whether one was created.
pub fn ensure_web_certificate(paths: &Paths) -> Result<bool> {
    let present = |dir: &Path| dir.join(CERT_FILE).is_file() && dir.join(KEY_FILE).is_file();
    if present(&paths.cert_webserver_ca_dir()) || present(&paths.cert_webserver_selfsigned_dir()) {
        return Ok(false);
    }
    let dir = paths.cert_webserver_selfsigned_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    // A new file takes the permissions of its folder on Windows, and a new folder those of the
    // data folder, which every user reads: the folder is closed before the key exists.
    // `apply_all` gives the web server its right to read afterwards.
    #[cfg(windows)]
    acl::private(&dir)?;
    let host = crate::platform::hostname().unwrap_or_else(|_| "localhost".to_owned());
    let fqdn = crate::platform::fqdn().unwrap_or_else(|_| host.clone());
    let mut names = vec![host.clone()];
    if !fqdn.eq_ignore_ascii_case(&host) {
        names.push(fqdn);
    }
    names.push("localhost".to_owned());
    let now = OffsetDateTime::now_utc();
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let mut params = CertificateParams::default();
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, host.as_str());
    params.distinguished_name = name;
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.not_before = now - Duration::minutes(5);
    params.not_after = now + Duration::days(3650);
    params.subject_alt_names = names
        .iter()
        .filter_map(|name| name.as_str().try_into().ok().map(SanType::DnsName))
        .chain([SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST))])
        .collect();
    let certificate = params.self_signed(&key)?;
    write_atomic(&dir.join(KEY_FILE), key.serialize_pem().as_bytes())?;
    write_atomic(&dir.join(CERT_FILE), certificate.pem().as_bytes())?;
    Ok(true)
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::path::PathBuf;

    use super::refuse_foreign_trees;
    use crate::platform::acl;

    #[test]
    fn only_what_the_administrators_or_the_system_own_is_trusted() {
        let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        refuse_foreign_trees(vec![windows.join("System32").join("kernel32.dll"), windows.join("no such file")], &windows).unwrap();

        // What this test creates belongs to its account, or to the Administrators group when
        // it runs elevated. Without User Account Control an account of the group is trusted as
        // the group is.
        let folder = std::env::temp_dir().join(format!("alyvix-planted-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(folder.join("certs")).unwrap();
        std::fs::write(folder.join("certs").join("ca.crt"), "planted").unwrap();
        let outcome = refuse_foreign_trees(vec![folder.clone()], &folder);
        if acl::owns_the_machine(&acl::owner(&folder).unwrap()) {
            outcome.unwrap();
        } else {
            let message = format!("{:#}", outcome.unwrap_err());
            assert!(message.contains("not to the Administrators or to the system"), "{message}");
            assert!(message.contains("/setowner *S-1-5-32-544"), "{message}");
        }
        std::fs::remove_dir_all(&folder).unwrap();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    use super::protect_password_file;

    #[test]
    fn a_password_file_that_other_users_can_read_is_refused() {
        let file = std::env::temp_dir().join(format!("alyvix-password-{}", uuid::Uuid::new_v4()));
        std::fs::write(&file, "s3cret").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(protect_password_file(&file).is_err());
        // Closed to the others, it passes only when it belongs to root.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let owned_by_root = std::fs::metadata(&file).unwrap().uid() == 0;
        assert_eq!(protect_password_file(&file).is_ok(), owned_by_root);
        std::fs::remove_file(&file).unwrap();
    }
}
