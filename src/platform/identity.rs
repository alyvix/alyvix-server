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
pub use super::ownership::{ADMINISTRATORS_SID, OwnedSid, SYSTEM_SID, sid_to_string};
#[cfg(windows)]
pub use windows_impl::{
    USERS_SID, account_name, agent_account, current_process_is_admin, runner_service_account, web_server_account,
};
#[cfg(unix)]
pub use unix_impl::{agent_account, current_process_is_admin, web_server_account};

/// The account exists, but no agent may use it.
#[derive(Debug, thiserror::Error)]
pub enum NotForAgents {
    #[error("it is not the account of a user, it is an account of the system, or its name holds a slash: an agent cannot use it")]
    NotAUser,
    #[cfg(windows)]
    #[error("it is an administrator or a backup operator of this machine, so its test cases could read what only the system may read: use the account of a standard user, or set \"allow_administrators\" to true in the section \"agents\" of config.json")]
    Administrator,
}

/// The domain and the name of an account are two values. A name with a slash in it would be
/// a second way to name the account of another row, and on Windows a logon task in a folder
/// of its own.
fn plain_names(domain: &str, username: &str) -> bool {
    ![domain, username].iter().any(|name| name.contains(['\\', '/']))
}

#[cfg(windows)]
mod windows_impl {
    use anyhow::{Context, Result, bail};
    use sha1::{Digest, Sha1};
    use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
    use windows::Win32::NetworkManagement::NetManagement::{LG_INCLUDE_INDIRECT, LOCALGROUP_USERS_INFO_0, MAX_PREFERRED_LENGTH, NERR_Success, NetApiBufferFree, NetUserGetLocalGroups};
    use windows::Win32::Security::{CheckTokenMembership, LookupAccountNameW, PSID, SID_NAME_USE, SidTypeUser};
    use windows::core::{HSTRING, PCWSTR, PWSTR};

    use super::{AccountId, NotForAgents, RUNNER_SERVICE_NAME, WEB_SERVICE_NAME, plain_names};
    use crate::platform::ownership::{self, ADMINISTRATORS_SID, OwnedSid, sid_to_string};

    pub const USERS_SID: &str = "S-1-5-32-545";
    /// The groups of the machine whose members can read every file: Administrators and Backup
    /// Operators.
    const POWERFUL_GROUPS: [&str; 2] = [ADMINISTRATORS_SID, "S-1-5-32-551"];

    /// The account of an agent: a user of this machine or of its domain.
    ///
    /// The account of an agent is let into the folder of its tenant and is sent the key of its
    /// test cases. A group would let in every member, and a service of the system must get
    /// neither: the web server is one, and it can write the row of an agent.
    ///
    /// A test case runs as the account of its agent. An administrator or a backup operator of
    /// the machine can read the secrets of every tenant, so such an account is refused unless
    /// `allow_administrators` (`agents.allow_administrators` of `config.json`) is set.
    pub fn agent_account(domain: &str, username: &str, allow_administrators: bool) -> Result<AccountId> {
        // A SID in place of a name is not looked up, and would be the user of a logon task.
        if !plain_names(domain, username) || OwnedSid::parse(username).is_ok() {
            bail!(NotForAgents::NotAUser);
        }
        let (account, kind) = lookup_account(domain, username)?;
        if kind != SidTypeUser {
            bail!(NotForAgents::NotAUser);
        }
        if !allow_administrators && in_powerful_group(&account)? {
            bail!(NotForAgents::Administrator);
        }
        Ok(account)
    }

    /// The answer of `NetUserGetLocalGroups`, freed when it goes out of scope.
    struct GroupList(*mut u8);

    impl Drop for GroupList {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the buffer was allocated by NetUserGetLocalGroups and is freed once.
                unsafe { NetApiBufferFree(Some(self.0.cast_const().cast())) };
            }
        }
    }

    /// Whether the account is a member of one of `POWERFUL_GROUPS`, by itself or through a
    /// group of its domain. A domain account needs its domain controller.
    fn in_powerful_group(account: &AccountId) -> Result<bool> {
        // The name with its domain: a bare name is looked for among the accounts of this
        // machine only.
        let name = account_name(account);
        let wide = HSTRING::from(name.as_str());
        let mut list = GroupList(std::ptr::null_mut());
        let (mut read, mut total) = (0u32, 0u32);
        // SAFETY: the three pointers are valid for the call; the system allocates the buffer,
        // which `list` frees.
        let status = unsafe { NetUserGetLocalGroups(PCWSTR::null(), &wide, 0, LG_INCLUDE_INDIRECT, &raw mut list.0, MAX_PREFERRED_LENGTH, &raw mut read, &raw mut total) };
        if status != NERR_Success {
            bail!("the groups of the account {name} cannot be read (error {status})");
        }
        if list.0.is_null() {
            return Ok(false);
        }
        // SAFETY: on success the buffer holds `read` entries of level 0, each one pointer wide.
        let groups = unsafe { std::slice::from_raw_parts(list.0.cast::<LOCALGROUP_USERS_INFO_0>(), read as usize) };
        for group in groups {
            // SAFETY: the name of a group is a string with a final zero inside the buffer.
            let group = unsafe { group.lgrui0_name.to_string() }.with_context(|| format!("a group of the account {name} has a name that is not text"))?;
            if lookup_account("", &group).is_ok_and(|(sid, _)| POWERFUL_GROUPS.contains(&sid.0.as_str())) {
                return Ok(true);
            }
        }
        Ok(false)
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

    /// `DOMAIN\name` of an account, for messages. Falls back to the SID itself.
    pub fn account_name(account: &AccountId) -> String {
        ownership::account_name(&account.0)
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
        use super::{AccountId, NotForAgents, USERS_SID, account_name, agent_account, current_process_is_admin, runner_service_account, virtual_account_sid};
        use crate::platform::ownership::{SYSTEM_SID, TRUSTED_INSTALLER_SID};

        #[test]
        fn only_a_user_is_the_account_of_an_agent() {
            // The system, a service and a group, under the names that this Windows gives them.
            for sid in [SYSTEM_SID, TRUSTED_INSTALLER_SID, USERS_SID] {
                let name = account_name(&AccountId(sid.to_owned()));
                let (domain, username) = name.split_once('\\').unwrap_or(("", &name));
                assert!(agent_account(domain, username, true).unwrap_err().is::<NotForAgents>(), "{name}");
            }
            // The user who runs the tests, and the same user with the domain inside the name.
            let me = std::env::var("USERNAME").unwrap();
            assert!(agent_account("", &me, true).unwrap().0.starts_with("S-1-5-21-"), "{me}");
            assert!(agent_account("", &format!(".\\{me}"), true).unwrap_err().is::<NotForAgents>(), "{me}");
            assert!(agent_account("", SYSTEM_SID, true).unwrap_err().is::<NotForAgents>());
        }

        #[test]
        fn an_administrator_is_the_account_of_an_agent_only_when_it_is_allowed() {
            let me = std::env::var("USERNAME").unwrap();
            match agent_account("", &me, false) {
                // A standard user. A process with the rights of an administrator is never one.
                Ok(account) => assert!(!current_process_is_admin() && account.0.starts_with("S-1-5-21-"), "{me}"),
                // A member of the group, also when this process does not have its rights.
                Err(refused) => assert!(matches!(refused.downcast_ref(), Some(NotForAgents::Administrator)), "{me}: {refused:#}"),
            }
            assert!(agent_account("", &me, true).is_ok(), "{me}");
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

    use super::{AccountId, NotForAgents, WEB_SERVER_USER, plain_names};

    /// The accounts of people start here; the accounts of the system (root, the database, xrdp,
    /// the services of Alyvix) are below.
    const FIRST_USER_ID: u32 = 1000;

    /// The account of an agent: a user, never an account of the system (root is one) nor the
    /// account of the web server.
    ///
    /// The account of an agent is let into the folder of its tenant and is sent the key of its
    /// test cases, which then run as that account. The web server must get neither, and it can
    /// write the row of an agent. `allow_administrators` is a setting of Windows: here root is
    /// never accepted.
    pub fn agent_account(domain: &str, username: &str, _allow_administrators: bool) -> Result<AccountId> {
        // xrdp reads a domain that starts with `_` as the address of another machine to connect
        // the session to, and would send the password of the account there.
        if !plain_names(domain, username) || domain.starts_with('_') {
            anyhow::bail!(NotForAgents::NotAUser);
        }
        let account = resolve_account(domain, username)?;
        if account.0 < FIRST_USER_ID || web_server_account().is_ok_and(|web| web == account) {
            anyhow::bail!(NotForAgents::NotAUser);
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
        fn an_account_of_the_system_is_not_the_account_of_an_agent() {
            for (domain, name) in [("", "root"), ("", "daemon"), ("", "a/root"), ("_192.0.2.1", "root")] {
                assert!(agent_account(domain, name, false).unwrap_err().is::<NotForAgents>(), "{domain} {name}");
            }
        }
    }
}

#[cfg(unix)]
pub use unix_impl::account_name;
