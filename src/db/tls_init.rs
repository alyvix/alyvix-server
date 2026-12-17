// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `--db-tls-init DIR`: certificates to turn TLS on in a local PostgreSQL.
//!
//! PostgreSQL itself is set up by the installer or the admin (owner's decision); this command only
//! makes it easy: a private CA, a server certificate for `localhost`, `127.0.0.1` and the host
//! name, and the configuration lines to copy.

use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;

use anyhow::{Context, Result};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SanType,
};
use time::{Duration, OffsetDateTime};

use crate::platform::files::write_atomic;

const CA_FILE: &str = "root.crt";
const CERT_FILE: &str = "server.crt";
const KEY_FILE: &str = "server.key";

fn name(common_name: &str) -> DistinguishedName {
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, common_name);
    name
}

/// Windows: a new file takes the permissions of its folder, and this folder is one that the
/// administrator chose. So the key is written in a new folder that is closed first, gets
/// permissions of its own there, and is moved into place with them.
#[cfg(windows)]
fn write_key(file: &Path, pem: &[u8]) -> Result<()> {
    use crate::platform::acl;

    let dir = file.parent().context("the key file has no folder")?;
    let closed = dir.join(format!(".alyvix-key-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&closed).with_context(|| format!("create {}", closed.display()))?;
    let written = (|| {
        acl::private(&closed)?;
        let inside = closed.join(KEY_FILE);
        write_atomic(&inside, pem)?;
        acl::private(&inside)?;
        std::fs::rename(&inside, file).with_context(|| format!("move the key to {}", file.display()))
    })();
    let _ = std::fs::remove_dir_all(&closed);
    written
}

/// Linux: a file of `write_atomic` is born with mode 0600.
#[cfg(unix)]
fn write_key(file: &Path, pem: &[u8]) -> Result<()> {
    write_atomic(file, pem)
}

pub fn run(dir: &Path) -> Result<()> {
    // Windows: only an administrator can close the key, and a data folder made by somebody else
    // is refused later by the installation.
    #[cfg(windows)]
    crate::commands::require_admin("--db-tls-init")?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let now = OffsetDateTime::now_utc();

    let ca_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let mut ca = CertificateParams::default();
    ca.distinguished_name = name("Alyvix PostgreSQL CA");
    ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca.not_before = now - Duration::minutes(5);
    ca.not_after = now + Duration::days(3650);
    let ca_certificate = ca.self_signed(&ca_key)?;
    let issuer = Issuer::new(ca, ca_key);

    let host = crate::platform::hostname().unwrap_or_default();
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let mut server = CertificateParams::default();
    server.distinguished_name = name("localhost");
    server.is_ca = IsCa::ExplicitNoCa;
    server.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    server.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    server.use_authority_key_identifier_extension = true;
    server.not_before = now - Duration::minutes(5);
    server.not_after = now + Duration::days(3650);
    server.subject_alt_names = vec![SanType::DnsName("localhost".try_into()?), SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST))];
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        server.subject_alt_names.push(SanType::DnsName(host.as_str().try_into()?));
    }
    let certificate = server.signed_by(&key, &issuer)?;

    let ca_file = dir.join(CA_FILE);
    write_atomic(&ca_file, ca_certificate.pem().as_bytes())?;
    write_atomic(&dir.join(CERT_FILE), certificate.pem().as_bytes())?;
    write_key(&dir.join(KEY_FILE), key.serialize_pem().as_bytes())?;

    let ca_path = std::path::absolute(&ca_file).unwrap_or(ca_file);
    println!("Created {CA_FILE}, {CERT_FILE} and {KEY_FILE} in {}.", dir.display());
    println!();
    println!("1. Move {CERT_FILE} and {KEY_FILE} into the PostgreSQL data folder. The key must be readable");
    println!("   only by the PostgreSQL service account (Linux: owner postgres, mode 0600).");
    #[cfg(windows)]
    {
        println!("   Here only the administrators can read {KEY_FILE}, and a move keeps that. After the move let the");
        println!("   account of the PostgreSQL service read it (services.msc shows the account in \"Log On As\"):");
        println!("     icacls \"<data folder>\\{KEY_FILE}\" /grant \"<account>:R\"");
    }
    println!("2. postgresql.conf:");
    println!("     ssl = on");
    println!("     ssl_cert_file = '{CERT_FILE}'");
    println!("     ssl_key_file = '{KEY_FILE}'");
    println!("3. pg_hba.conf: accept the Alyvix role only over TLS, refuse everything without TLS:");
    println!("     hostssl   <alyvix_server_db_name>       <db_username>  127.0.0.1/32  scram-sha-256");
    println!("     hostssl   <alyvix_server_db_name>       <db_username>  ::1/128       scram-sha-256");
    println!("     hostssl   postgres                      <db_username>  127.0.0.1/32  scram-sha-256");
    println!("     hostssl   postgres                      <db_username>  ::1/128       scram-sha-256");
    println!("     hostssl   <alyvix_service_old_db_name>  <db_username>  127.0.0.1/32  scram-sha-256");
    println!("     hostssl   <alyvix_service_old_db_name>  <db_username>  ::1/128       scram-sha-256");
    println!("     hostnossl all                           all            0.0.0.0/0     reject");
    println!("     hostnossl all                           all            ::/0          reject");
    println!("   <db_username>: the PostgreSQL role of Alyvix, server.database.username in config.json.");
    println!("   <alyvix_server_db_name>: server.database.name in config.json (default alyvix_server).");
    println!("   <alyvix_service_old_db_name>: the database of the previous version, alyvix_service. Its");
    println!("   lines are needed only by --migrate-legacy: remove them after the import.");
    println!("   The postgres lines let the orchestrator create <alyvix_server_db_name> when it is missing.");
    println!("4. Restart PostgreSQL.");
    println!("5. config.json, in server.database:");
    println!("     \"ssl_root_cert\": {}", serde_json::to_string(&ca_path.display().to_string())?);
    println!("   and keep \"host\" equal to a name of the certificate: localhost, 127.0.0.1 or {host}.");
    Ok(())
}
