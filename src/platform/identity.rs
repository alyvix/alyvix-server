// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! OS accounts: the identity the orchestrator compares when it decides who is calling
//! and who may use a folder.
//!
//! An account is a SID on Windows and a uid on Linux. Names are only for people: two names can
//! point to the same account (`.\bot` and `HOST\bot`), so every check compares the resolved id.

use std::fmt;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

/// Name of the Windows service of the web server, and of its virtual account.
#[cfg(windows)]
pub const WEB_SERVICE_NAME: &str = "AlyvixWebServer";
/// Name of the Windows service of the orchestrator.
#[cfg(windows)]
pub const ORCHESTRATOR_SERVICE_NAME: &str = "AlyvixOrchestrator";
/// Name of the Windows service of a runner, and of its virtual account.
#[cfg(windows)]
pub const RUNNER_SERVICE_NAME: &str = "AlyvixRunner";
/// System user of the web server on Linux.
#[cfg(unix)]
pub const WEB_SERVER_USER: &str = "alyvix-web";

/// A resolved OS account: a SID string on Windows, a uid on Linux.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AccountId(#[cfg(windows)] pub String, #[cfg(unix)] pub u32);

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[cfg(windows)]
        return f.write_str(&self.0);
        #[cfg(unix)]
        return write!(f, "uid {}", self.0);
    }
}

/// SHA-256 of a file, read in chunks, as lowercase hex.
pub fn file_sha256(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).with_context(|| format!("read {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(windows)]
pub use windows_impl::{
    ADMINISTRATORS_SID, SYSTEM_SID, TRUSTED_INSTALLER_SID, USERS_SID, account_name, current_process_is_admin,
    resolve_account, runner_service_account, web_server_account,
};
#[cfg(unix)]
pub use unix_impl::{current_process_is_admin, resolve_account, web_server_account};

#[cfg(windows)]
mod windows_impl {
    use anyhow::{Context, Result, bail};
    use sha1::{Digest, Sha1};
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSidToSidW};
    use windows::Win32::Security::{CheckTokenMembership, LookupAccountNameW, LookupAccountSidW, PSID, SID_NAME_USE};
    use windows::core::{HSTRING, PCWSTR, PWSTR};

    use super::{AccountId, RUNNER_SERVICE_NAME, WEB_SERVICE_NAME};

    pub const SYSTEM_SID: &str = "S-1-5-18";
    pub const ADMINISTRATORS_SID: &str = "S-1-5-32-544";
    pub const USERS_SID: &str = "S-1-5-32-545";
    /// `NT SERVICE\TrustedInstaller`, the installer of Windows: it owns what is under
    /// `Program Files` and the files of Windows.
    pub const TRUSTED_INSTALLER_SID: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

    /// A SID allocated by `ConvertStringSidToSidW`, freed on drop.
    pub struct OwnedSid(PSID);

    impl OwnedSid {
        pub fn parse(sid: &str) -> Result<Self> {
            let mut psid = PSID::default();
            // SAFETY: the input is a valid wide string; the output is freed by Drop.
            unsafe { ConvertStringSidToSidW(&HSTRING::from(sid), &raw mut psid) }
                .with_context(|| format!("invalid SID {sid}"))?;
            Ok(Self(psid))
        }

        pub fn as_psid(&self) -> PSID {
            self.0
        }
    }

    impl Drop for OwnedSid {
        fn drop(&mut self) {
            // SAFETY: allocated by ConvertStringSidToSidW with LocalAlloc, freed once.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0.0)));
            }
        }
    }

    /// The SID of `psid` as a string.
    ///
    /// # Safety
    /// `psid` must point to a valid SID.
    pub unsafe fn sid_to_string(psid: PSID) -> Result<String> {
        let mut text = PWSTR::null();
        // SAFETY: guaranteed by the caller; the output is freed below.
        unsafe {
            ConvertSidToStringSidW(psid, &raw mut text).context("ConvertSidToStringSidW failed")?;
            let value = text.to_string();
            let _ = LocalFree(Some(HLOCAL(text.0.cast())));
            Ok(value?)
        }
    }

    /// `domain\username` (or `username`) to its SID. Works for local and domain accounts; a domain
    /// account needs the domain controller or a cached logon.
    pub fn resolve_account(domain: &str, username: &str) -> Result<AccountId> {
        let name = if domain.is_empty() || domain == "." {
            username.to_owned()
        } else {
            format!("{domain}\\{username}")
        };
        let wide = HSTRING::from(name.as_str());
        let mut sid_size = 0u32;
        let mut domain_size = 0u32;
        let mut use_kind = SID_NAME_USE::default();
        // SAFETY: the first call only asks for the buffer sizes.
        let first = unsafe {
            LookupAccountNameW(
                PCWSTR::null(),
                &wide,
                None,
                &raw mut sid_size,
                None,
                &raw mut domain_size,
                &raw mut use_kind,
            )
        };
        if let Err(err) = first
            && err.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult()
        {
            bail!("unknown account {name}: {err}");
        }
        let mut sid = vec![0u8; sid_size as usize];
        let mut domain_buffer = vec![0u16; domain_size as usize];
        // SAFETY: both buffers have the sizes returned by the first call.
        unsafe {
            LookupAccountNameW(
                PCWSTR::null(),
                &wide,
                Some(PSID(sid.as_mut_ptr().cast())),
                &raw mut sid_size,
                Some(PWSTR(domain_buffer.as_mut_ptr())),
                &raw mut domain_size,
                &raw mut use_kind,
            )
        }
        .with_context(|| format!("unknown account {name}"))?;
        // SAFETY: the buffer holds the SID written by LookupAccountNameW.
        Ok(AccountId(unsafe { sid_to_string(PSID(sid.as_mut_ptr().cast()))? }))
    }

    /// `DOMAIN\name` of a SID, for messages. Falls back to the SID itself.
    pub fn account_name(account: &AccountId) -> String {
        let Ok(sid) = OwnedSid::parse(&account.0) else {
            return account.0.clone();
        };
        let mut name = vec![0u16; 256];
        let mut domain = vec![0u16; 256];
        let mut name_size = name.len() as u32;
        let mut domain_size = domain.len() as u32;
        let mut use_kind = SID_NAME_USE::default();
        // SAFETY: both buffers are writable and their sizes are passed along.
        let found = unsafe {
            LookupAccountSidW(
                PCWSTR::null(),
                sid.as_psid(),
                Some(PWSTR(name.as_mut_ptr())),
                &raw mut name_size,
                Some(PWSTR(domain.as_mut_ptr())),
                &raw mut domain_size,
                &raw mut use_kind,
            )
        };
        if found.is_err() {
            return account.0.clone();
        }
        let name = String::from_utf16_lossy(&name[..name_size as usize]);
        let domain = String::from_utf16_lossy(&domain[..domain_size as usize]);
        if domain.is_empty() { name } else { format!("{domain}\\{name}") }
    }

    /// The SID of `NT SERVICE\<name>`: S-1-5-80 followed by the SHA-1 of the upper-case service
    /// name in UTF-16LE, as five little-endian numbers. No lookup is needed, so it works before the
    /// service exists.
    pub fn virtual_account_sid(service_name: &str) -> String {
        let bytes: Vec<u8> = service_name.to_uppercase().encode_utf16().flat_map(u16::to_le_bytes).collect();
        let digest = Sha1::digest(&bytes);
        let parts: Vec<String> = digest
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| u32::from_le_bytes(*chunk).to_string())
            .collect();
        format!("S-1-5-80-{}", parts.join("-"))
    }

    pub fn web_server_account() -> Result<AccountId> {
        Ok(AccountId(virtual_account_sid(WEB_SERVICE_NAME)))
    }

    /// `NT SERVICE\AlyvixRunner`, the account of the runner service.
    pub fn runner_service_account() -> AccountId {
        AccountId(virtual_account_sid(RUNNER_SERVICE_NAME))
    }

    /// True when this process runs as LocalSystem or with the Administrators group enabled (an
    /// elevated prompt). A filtered UAC token has the group only for deny and gets `false`.
    pub fn current_process_is_admin() -> bool {
        let Ok(admins) = OwnedSid::parse(ADMINISTRATORS_SID) else {
            return false;
        };
        let mut member = windows::core::BOOL::default();
        // SAFETY: no token means the token of the calling thread; the SID is valid.
        unsafe { CheckTokenMembership(None, admins.as_psid(), &raw mut member) }.is_ok() && member.as_bool()
    }

    #[cfg(test)]
    mod tests {
        use super::{runner_service_account, virtual_account_sid};

        #[test]
        fn virtual_account_sid_matches_windows() {
            // Well-known SID of NT SERVICE\TrustedInstaller.
            assert_eq!(
                virtual_account_sid("TrustedInstaller"),
                "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"
            );
        }

        #[test]
        fn the_runner_account_is_the_service_sid_that_windows_gives() {
            // What `sc.exe showsid AlyvixRunner` prints.
            assert_eq!(
                runner_service_account().0,
                "S-1-5-80-963439015-157088595-175492918-414463684-2257535752"
            );
        }
    }
}

#[cfg(unix)]
mod unix_impl {
    use anyhow::{Context, Result};
    use nix::unistd::{Uid, User};

    use super::{AccountId, WEB_SERVER_USER};

    /// The uid of a user. Linux accounts have no domain; for a directory account (SSSD) the name
    /// may also be `username@domain`, which is tried second.
    pub fn resolve_account(domain: &str, username: &str) -> Result<AccountId> {
        let mut names = vec![username.to_owned()];
        if !domain.is_empty() && domain != "." {
            names.push(format!("{username}@{domain}"));
        }
        for name in &names {
            if let Some(user) = User::from_name(name).with_context(|| format!("look up {name}"))? {
                return Ok(AccountId(user.uid.as_raw()));
            }
        }
        anyhow::bail!("unknown account {username}")
    }

    pub fn web_server_account() -> Result<AccountId> {
        resolve_account("", WEB_SERVER_USER)
    }

    pub fn current_process_is_admin() -> bool {
        Uid::effective().is_root()
    }

    /// The user name of a uid, for messages.
    pub fn account_name(account: &AccountId) -> String {
        match User::from_uid(Uid::from_raw(account.0)) {
            Ok(Some(user)) => user.name,
            _ => format!("uid {}", account.0),
        }
    }
}

#[cfg(unix)]
pub use unix_impl::account_name;
#[cfg(windows)]
pub use windows_impl::{OwnedSid, sid_to_string};
