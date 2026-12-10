// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use anyhow::{Context, Result};

use super::Paths;

/// The hex string stored by the installer in `<config dir>/server_id`.
pub fn read_server_id(paths: &Paths) -> Result<String> {
    let file = paths.server_id_file();
    let value = std::fs::read_to_string(&file)
        .with_context(|| format!("cannot read the server id from {}", file.display()))?;
    Ok(value.trim().to_owned())
}

pub fn write_server_id(paths: &Paths, id: &str) -> Result<()> {
    let file = paths.server_id_file();
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    std::fs::write(&file, id).with_context(|| format!("write the server id to {}", file.display()))
}

/// `socket.gethostname()`.
pub fn hostname() -> Result<String> {
    dns_lookup::get_hostname().context("gethostname failed")
}

/// Same name `socket.getfqdn()` returns: hostname, then the reverse-lookup name of its first
/// address when it contains a dot.
pub fn fqdn() -> Result<String> {
    let hostname = hostname()?;
    let Ok(addresses) = dns_lookup::lookup_host(&hostname) else {
        return Ok(hostname);
    };
    let Some(address) = addresses.into_iter().next() else {
        return Ok(hostname);
    };
    match dns_lookup::lookup_addr(&address) {
        Ok(name) if name.contains('.') => Ok(name),
        _ => Ok(hostname),
    }
}
