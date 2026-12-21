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
    agent_account, is_full_administrator, runner_service_account, web_server_account,
};
#[cfg(unix)]
pub use unix_impl::{agent_account, current_process_is_admin, web_server_account};

/// The account exists, but no agent may use it.
#[derive(Debug, thiserror::Error)]
#[error("it is not the account of a user, or it is an account of the system: an agent cannot use it")]
pub struct NotForAgents;

#[cfg(windows)]
mod windows_impl {
    use anyhow::{Context, Result, bail};
    use sha1::{Digest, Sha1};
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HLOCAL, LUID, LocalFree};
    use windows::Win32::Security::Authorization::{
        AUTHZ_CLIENT_CONTEXT_HANDLE, AUTHZ_RESOURCE_MANAGER_HANDLE, AUTHZ_RM_FLAG_NO_AUDIT, AuthzContextInfoGroupsSids,
        AuthzFreeContext, AuthzFreeResourceManager, AuthzGetInformationFromContext, AuthzInitializeContextFromSid,
        AuthzInitializeResourceManager, ConvertSidToStringSidW, ConvertStringSidToSidW,
    };
    use windows::Win32::Security::{
        CheckTokenMembership, EqualSid, LookupAccountNameW, LookupAccountSidW, PSID, SID_NAME_USE, SidTypeUser,
        TOKEN_GROUPS,
    };
    use windows::core::{HSTRING, PCWSTR, PWSTR};

    use super::{AccountId, NotForAgents, RUNNER_SERVICE_NAME, WEB_SERVICE_NAME};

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

    /// The account of an agent: a user of this machine or of its domain.
    ///
    /// The account of an agent is let into the folder of its tenant and is sent the key of its
    /// test cases. A group would let in every member, and a service of the system must get
    /// neither: the web server is one, and it can write the row of an agent.
    pub fn agent_account(domain: &str, username: &str) -> Result<AccountId> {
        let (account, kind) = lookup_account(domain, username)?;
        if kind != SidTypeUser {
            bail!(NotForAgents);
        }
        Ok(account)
    }

    /// `domain\username` (or `username`) to its SID and to what it names (a user, a group, ...).
    /// Works for local and domain accounts; a domain account needs the domain controller or a
    /// cached logon.
    fn lookup_account(domain: &str, username: &str) -> Result<(AccountId, SID_NAME_USE)> {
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
        Ok((AccountId(unsafe { sid_to_string(PSID(sid.as_mut_ptr().cast()))? }), use_kind))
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

    /// `SE_GROUP_ENABLED`: the group counts when access is granted.
    const GROUP_ENABLED: u32 = 0x4;

    /// The settings of User Account Control.
    const UAC_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";

    /// True when `account` is the Administrators group, or a member of it whose programs all
    /// run with the rights of an administrator.
    ///
    /// With User Account Control an administrator also runs programs without those rights (a
    /// browser, a mail client), and what belongs to the account is open to them: there only
    /// what belongs to the group is safe, and that is what an elevated program creates.
    /// Without it (`EnableLUA` 0), and for the built-in Administrator (unless
    /// `FilterAdministratorToken` is 1), what an administrator creates belongs to the account,
    /// and no program of the account runs with less. A group inside a group counts. An account
    /// that the system cannot look up (it was deleted, or its domain does not answer) is not
    /// one.
    pub fn is_full_administrator(account: &AccountId) -> bool {
        if account.0 == ADMINISTRATORS_SID {
            return true;
        }
        let setting = |name: &str| crate::platform::detect::registry_number(UAC_KEY, name);
        let built_in = account.0.starts_with("S-1-5-21-") && account.0.ends_with("-500");
        let filtered = setting("EnableLUA") != Some(0) && !(built_in && setting("FilterAdministratorToken") != Some(1));
        !filtered && member_of_administrators(account).unwrap_or(false)
    }

    fn member_of_administrators(account: &AccountId) -> Result<bool> {
        let sid = OwnedSid::parse(&account.0)?;
        let administrators = OwnedSid::parse(ADMINISTRATORS_SID)?;
        let mut manager = AUTHZ_RESOURCE_MANAGER_HANDLE::default();
        // SAFETY: no callbacks and no name; the handle is freed below.
        unsafe { AuthzInitializeResourceManager(AUTHZ_RM_FLAG_NO_AUDIT.0, None, None, None, PCWSTR::null(), &raw mut manager) }
            .context("AuthzInitializeResourceManager failed")?;
        let mut context = AUTHZ_CLIENT_CONTEXT_HANDLE::default();
        let found = (|| {
            // SAFETY: a valid SID and resource manager; the context is freed below.
            unsafe { AuthzInitializeContextFromSid(0, sid.as_psid(), manager, None, LUID::default(), None, &raw mut context) }
                .context("the groups of the account cannot be read")?;
            let mut needed = 0u32;
            // SAFETY: no buffer: the call only says how many bytes the groups take.
            let _ = unsafe { AuthzGetInformationFromContext(context, AuthzContextInfoGroupsSids, 0, &raw mut needed, std::ptr::null_mut()) };
            // Eight-byte items, so that the structure in the buffer is aligned.
            let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
            anyhow::ensure!(!buffer.is_empty(), "the account has no groups");
            let length = (buffer.len() * 8) as u32;
            // SAFETY: the buffer is `length` bytes long and lives until the end of this closure.
            unsafe { AuthzGetInformationFromContext(context, AuthzContextInfoGroupsSids, length, &raw mut needed, buffer.as_mut_ptr().cast()) }
                .context("the groups of the account cannot be read")?;
            // SAFETY: the call filled the buffer with a TOKEN_GROUPS that holds `GroupCount`
            // entries, and their SIDs point into the same buffer.
            Ok(unsafe {
                let groups = &*buffer.as_ptr().cast::<TOKEN_GROUPS>();
                std::slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize)
                    .iter()
                    .any(|group| group.Attributes & GROUP_ENABLED != 0 && EqualSid(group.Sid, administrators.as_psid()).is_ok())
            })
        })();
        // SAFETY: both were made above and are freed once; a context that was not made is null.
        unsafe {
            if !context.0.is_null() {
                let _ = AuthzFreeContext(context);
            }
            let _ = AuthzFreeResourceManager(manager);
        }
        found
    }

    #[cfg(test)]
    mod tests {
        use super::{
            AccountId, NotForAgents, SYSTEM_SID, TRUSTED_INSTALLER_SID, USERS_SID, account_name, agent_account,
            is_full_administrator, member_of_administrators, runner_service_account, virtual_account_sid,
        };

        #[test]
        fn only_a_user_is_the_account_of_an_agent() {
            // The system, a service and a group, under the names that this Windows gives them.
            for sid in [SYSTEM_SID, TRUSTED_INSTALLER_SID, USERS_SID] {
                let name = account_name(&AccountId(sid.to_owned()));
                let (domain, username) = name.split_once('\\').unwrap_or(("", &name));
                assert!(agent_account(domain, username).unwrap_err().is::<NotForAgents>(), "{name}");
            }
            // The user who runs the tests.
            let me = std::env::var("USERNAME").unwrap();
            assert!(agent_account("", &me).unwrap().0.starts_with("S-1-5-21-"), "{me}");
        }

        #[test]
        fn the_members_of_the_administrators_are_found_and_nobody_else() {
            // The system account is a member.
            assert!(member_of_administrators(&AccountId("S-1-5-18".to_owned())).unwrap());
            // The Users group and the local service account are not.
            for other in ["S-1-5-32-545", "S-1-5-19"] {
                assert!(!member_of_administrators(&AccountId(other.to_owned())).unwrap(), "{other}");
            }
            assert!(is_full_administrator(&AccountId("S-1-5-32-544".to_owned())));
            // Whatever User Account Control is set to: no member, and an account that does not exist.
            for other in ["S-1-5-32-545", "S-1-5-19", "S-1-5-21-1-2-3-1234"] {
                assert!(!is_full_administrator(&AccountId(other.to_owned())), "{other}");
            }
        }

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

    use super::{AccountId, NotForAgents, WEB_SERVER_USER};

    /// The account of an agent: a user, never root nor the account of the web server.
    ///
    /// The account of an agent is let into the folder of its tenant and is sent the key of its
    /// test cases, which then run as that account. The web server must get neither, and it can
    /// write the row of an agent.
    pub fn agent_account(domain: &str, username: &str) -> Result<AccountId> {
        let account = resolve_account(domain, username)?;
        if account.0 == 0 || web_server_account().is_ok_and(|web| web == account) {
            anyhow::bail!(NotForAgents);
        }
        Ok(account)
    }

    /// The uid of a user. Linux accounts have no domain; for a directory account (SSSD) the name
    /// may also be `username@domain`, which is tried second.
    fn resolve_account(domain: &str, username: &str) -> Result<AccountId> {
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

    #[cfg(test)]
    mod tests {
        use super::{NotForAgents, agent_account};

        #[test]
        fn root_is_not_the_account_of_an_agent() {
            assert!(agent_account("", "root").unwrap_err().is::<NotForAgents>());
        }
    }
}

#[cfg(unix)]
pub use unix_impl::account_name;
#[cfg(windows)]
pub use windows_impl::{OwnedSid, sid_to_string};
