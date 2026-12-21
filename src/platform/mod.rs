// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Operating system specific parts: folders, permissions, accounts, the owner of a loopback
//! connection, the server id used by the license, the host name, and what the set-up finds on
//! the machine.

pub mod acl;
pub mod detect;
pub mod files;
pub mod identity;
#[cfg(windows)]
pub mod ownership;
mod paths;
pub mod peer;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

pub use paths::Paths;

#[cfg(unix)]
pub use unix::{fqdn, hostname, read_server_id};
#[cfg(windows)]
pub use windows::{data_folder_closed, fqdn, hostname, mark_data_folder_closed, read_server_id, write_installer_values};

use anyhow::Result;

/// DLLs loaded later (delay-loaded ones too, like `webauthn.dll`) come only from System32, never
/// from the current folder or `PATH`. Nothing to do on Linux.
pub fn harden_dll_search() {
    #[cfg(windows)]
    {
        use ::windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories};
        // SAFETY: process-wide setting with a valid flag; no pointer is involved.
        if let Err(err) = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) } {
            eprintln!("cannot restrict the DLL search path: {err}");
        }
    }
}

/// Create the server id when it is missing. The license instance code depends on it, so an
/// existing id is never replaced.
pub fn ensure_server_id(paths: &Paths) -> Result<()> {
    if read_server_id(paths).is_ok_and(|id| !id.is_empty()) {
        return Ok(());
    }
    let id = new_server_id();
    #[cfg(windows)]
    windows::write_server_id(&id)?;
    #[cfg(unix)]
    unix::write_server_id(paths, &id)?;
    tracing::info!("Created the server id");
    Ok(())
}

/// Same format as the old installer: the local time `yyyyMMddHHmmssffff` as ASCII, filled up to
/// 32 bytes with random bytes, written as upper-case hex.
fn new_server_id() -> String {
    use rand::RngCore;

    use chrono::Timelike;

    let now = chrono::Local::now();
    let ten_thousandths = (now.nanosecond() % 1_000_000_000) / 100_000;
    let mut bytes = format!("{}{ten_thousandths:04}", now.format("%Y%m%d%H%M%S")).into_bytes();
    let mut random = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut random);
    let missing = 32usize.saturating_sub(bytes.len());
    bytes.extend_from_slice(&random[..missing]);
    bytes.iter().map(|byte| format!("{byte:02X}")).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn server_id_is_64_hex_chars_starting_with_the_timestamp() {
        let id = super::new_server_id();
        assert_eq!(id.len(), 64);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()));
        // "2" of the year, as ASCII hex.
        assert!(id.starts_with("32"));
    }
}
