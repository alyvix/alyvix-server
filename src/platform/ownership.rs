// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Who owns a file or folder, and whether a folder that a program of the system trusts holds
//! something that another account could have put there.
//!
//! Who created an item owns it, and an owner can always change its permissions back: so what a
//! program of the system trusts must belong to an account that owns the machine anyway.
//!
//! This file stands alone (the standard library and the `windows` crate only): the custom
//! actions of the Windows installer, `packaging/windows/actions`, compile it too, and check the
//! program folder with the same rule as the server checks its data folder.

use std::io;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{HLOCAL, LUID, LocalFree};
use windows::Win32::Security::Authorization::{
    AUTHZ_CLIENT_CONTEXT_HANDLE, AUTHZ_RESOURCE_MANAGER_HANDLE, AUTHZ_RM_FLAG_NO_AUDIT, AuthzContextInfoGroupsSids,
    AuthzFreeContext, AuthzFreeResourceManager, AuthzGetInformationFromContext, AuthzInitializeContextFromSid,
    AuthzInitializeResourceManager, ConvertSidToStringSidW, ConvertStringSidToSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    EqualSid, LookupAccountSidW, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SID_NAME_USE, TOKEN_GROUPS,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

pub const SYSTEM_SID: &str = "S-1-5-18";
pub const ADMINISTRATORS_SID: &str = "S-1-5-32-544";
/// `NT SERVICE\TrustedInstaller`, the installer of Windows: it owns what is under
/// `Program Files` and the files of Windows.
pub const TRUSTED_INSTALLER_SID: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

/// A SID allocated by `ConvertStringSidToSidW`, freed on drop.
pub struct OwnedSid(PSID);

impl OwnedSid {
    pub fn parse(sid: &str) -> windows::core::Result<Self> {
        let mut psid = PSID::default();
        // SAFETY: the input is a valid wide string; the output is freed by Drop.
        unsafe { ConvertStringSidToSidW(&HSTRING::from(sid), &raw mut psid) }?;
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
pub unsafe fn sid_to_string(psid: PSID) -> windows::core::Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: guaranteed by the caller; the output is freed below.
    unsafe {
        ConvertSidToStringSidW(psid, &raw mut text)?;
        let value = text.to_string();
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        Ok(value?)
    }
}

/// The security descriptor of `GetNamedSecurityInfoW`, freed on drop.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by GetNamedSecurityInfoW with LocalAlloc, freed once.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

/// The SID of the owner of a file or folder: the account that created it, until somebody gives
/// it away.
pub fn owner(path: &Path) -> io::Result<String> {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: a NUL-terminated path; the owner points into the descriptor, which lives until the
    // end of this function.
    let status = unsafe {
        GetNamedSecurityInfoW(
            &HSTRING::from(path.as_os_str()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&raw mut owner),
            None,
            None,
            None,
            &raw mut descriptor,
        )
    };
    if status.is_err() {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    let _descriptor = Descriptor(descriptor);
    // SAFETY: the owner SID of the descriptor above.
    unsafe { sid_to_string(owner) }.map_err(io::Error::other)
}

/// `DOMAIN\name` of a SID, for messages. Falls back to the SID itself.
pub fn account_name(sid: &str) -> String {
    let Ok(parsed) = OwnedSid::parse(sid) else {
        return sid.to_owned();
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
            parsed.as_psid(),
            Some(PWSTR(name.as_mut_ptr())),
            &raw mut name_size,
            Some(PWSTR(domain.as_mut_ptr())),
            &raw mut domain_size,
            &raw mut use_kind,
        )
    };
    if found.is_err() {
        return sid.to_owned();
    }
    let name = String::from_utf16_lossy(&name[..name_size as usize]);
    let domain = String::from_utf16_lossy(&domain[..domain_size as usize]);
    if domain.is_empty() { name } else { format!("{domain}\\{name}") }
}

/// Whether the account `sid` owns the machine anyway: the system, the Windows installer, the
/// Administrators, and a member of them whose programs all run with the rights of one.
pub fn owns_the_machine(sid: &str) -> bool {
    [SYSTEM_SID, TRUSTED_INSTALLER_SID].contains(&sid) || is_full_administrator(sid)
}

/// `SE_GROUP_ENABLED`: the group counts when access is granted.
const GROUP_ENABLED: u32 = 0x4;

/// The settings of User Account Control.
const UAC_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";

/// True when `sid` is the Administrators group, or a member of it whose programs all run with
/// the rights of an administrator.
///
/// With User Account Control an administrator also runs programs without those rights (a
/// browser, a mail client), and what belongs to the account is open to them: there only what
/// belongs to the group is safe, and that is what an elevated program creates. Without it
/// (`EnableLUA` 0), and for the built-in Administrator (unless `FilterAdministratorToken` is 1),
/// what an administrator creates belongs to the account, and no program of the account runs
/// with less. A group inside a group counts. An account that the system cannot look up (it was
/// deleted, or its domain does not answer) is not one.
fn is_full_administrator(sid: &str) -> bool {
    if sid == ADMINISTRATORS_SID {
        return true;
    }
    let setting = |name: &str| super::detect::registry_number(UAC_KEY, name);
    let built_in = sid.starts_with("S-1-5-21-") && sid.ends_with("-500");
    let filtered = setting("EnableLUA") != Some(0) && !(built_in && setting("FilterAdministratorToken") != Some(1));
    !filtered && member_of_administrators(sid)
}

/// Whether the groups of the account `sid` hold the Administrators. An account whose groups
/// cannot be read is not a member.
fn member_of_administrators(sid: &str) -> bool {
    let (Ok(account), Ok(administrators)) = (OwnedSid::parse(sid), OwnedSid::parse(ADMINISTRATORS_SID)) else {
        return false;
    };
    let mut manager = AUTHZ_RESOURCE_MANAGER_HANDLE::default();
    // SAFETY: no callbacks and no name; the handle is freed below.
    if unsafe { AuthzInitializeResourceManager(AUTHZ_RM_FLAG_NO_AUDIT.0, None, None, None, PCWSTR::null(), &raw mut manager) }.is_err() {
        return false;
    }
    let mut context = AUTHZ_CLIENT_CONTEXT_HANDLE::default();
    let found = (|| {
        // SAFETY: a valid SID and resource manager; the context is freed below.
        unsafe { AuthzInitializeContextFromSid(0, account.as_psid(), manager, None, LUID::default(), None, &raw mut context) }.ok()?;
        let mut needed = 0u32;
        // SAFETY: no buffer: the call only says how many bytes the groups take.
        let _ = unsafe { AuthzGetInformationFromContext(context, AuthzContextInfoGroupsSids, 0, &raw mut needed, std::ptr::null_mut()) };
        // Eight-byte items, so that the structure in the buffer is aligned.
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
        if buffer.is_empty() {
            return None;
        }
        let length = (buffer.len() * 8) as u32;
        // SAFETY: the buffer is `length` bytes long and lives until the end of this closure.
        unsafe { AuthzGetInformationFromContext(context, AuthzContextInfoGroupsSids, length, &raw mut needed, buffer.as_mut_ptr().cast()) }
            .ok()?;
        // SAFETY: the call filled the buffer with a TOKEN_GROUPS that holds `GroupCount` entries,
        // and their SIDs point into the same buffer.
        Some(unsafe {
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
    found.unwrap_or(false)
}

/// The first item that a program of the system must not trust.
#[derive(Debug, PartialEq, Eq)]
pub enum Foreign {
    /// A link, or a junction: what it names is not a part of the folder.
    Link(PathBuf),
    /// An item and the SID of its owner, an account that does not own the machine.
    Owner(PathBuf, String),
}

/// The item itself, not what a link names; `None` when it does not exist.
fn metadata(path: &Path) -> io::Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io::Error::new(error.kind(), format!("read {}: {error}", path.display()))),
    }
}

/// Why the item `path` must not be trusted; `None` when it can be. See [`find_foreign`].
fn judge(path: &Path, metadata: &std::fs::Metadata, allowed: &[(PathBuf, String)]) -> io::Result<Option<Foreign>> {
    if metadata.file_type().is_symlink() {
        return Ok(Some(Foreign::Link(path.to_path_buf())));
    }
    let sid = owner(path).map_err(|error| io::Error::new(error.kind(), format!("read the owner of {}: {error}", path.display())))?;
    let written_by_a_service = allowed.iter().any(|(folder, account)| path.starts_with(folder) && path != folder && sid == *account);
    Ok((!written_by_a_service && !owns_the_machine(&sid)).then(|| Foreign::Owner(path.to_path_buf(), sid)))
}

/// The first link, or item of an account that does not own the machine, among `roots` and
/// everything they hold; `None` when there is none. A missing root is skipped, and a link is
/// not followed. `allowed` names folders whose content may also belong to one more account,
/// the one of the service that writes there (the folder itself may not).
pub fn find_foreign(roots: Vec<PathBuf>, allowed: &[(PathBuf, String)]) -> io::Result<Option<Foreign>> {
    let mut pending = roots;
    while let Some(path) = pending.pop() {
        let Some(metadata) = metadata(&path)? else {
            continue;
        };
        if let Some(foreign) = judge(&path, &metadata, allowed)? {
            return Ok(Some(foreign));
        }
        if metadata.is_dir() {
            let read = |error: io::Error| io::Error::new(error.kind(), format!("read {}: {error}", path.display()));
            for entry in std::fs::read_dir(&path).map_err(read)? {
                pending.push(entry.map_err(read)?.path());
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{ADMINISTRATORS_SID, Foreign, find_foreign, is_full_administrator, member_of_administrators, owner, owns_the_machine};

    /// A new folder of the temporary folder. The installer library has no crate for unique names.
    fn new_folder(name: &str) -> PathBuf {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let folder = std::env::temp_dir().join(format!("alyvix-{name}-{}-{now}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[test]
    fn the_members_of_the_administrators_are_found_and_nobody_else() {
        // The system account is a member.
        assert!(member_of_administrators("S-1-5-18"));
        // The Users group and the local service account are not.
        for other in ["S-1-5-32-545", "S-1-5-19"] {
            assert!(!member_of_administrators(other), "{other}");
        }
        assert!(is_full_administrator(ADMINISTRATORS_SID));
        // Whatever User Account Control is set to: no member, and an account that does not exist.
        for other in ["S-1-5-32-545", "S-1-5-19", "S-1-5-21-1-2-3-1234"] {
            assert!(!is_full_administrator(other), "{other}");
        }
    }

    #[test]
    fn only_what_the_administrators_or_the_system_own_is_trusted() {
        let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        assert_eq!(find_foreign(vec![windows.join("System32").join("kernel32.dll"), windows.join("no such file")], &[]).unwrap(), None);

        // What this test creates belongs to its account, or to the Administrators group when it
        // runs elevated. Without User Account Control an account of the group is trusted as the
        // group is.
        let folder = new_folder("planted");
        let planted = folder.join("logs").join("service.log");
        std::fs::create_dir_all(planted.parent().unwrap()).unwrap();
        std::fs::write(&planted, "planted").unwrap();
        let mine = owner(&planted).unwrap();
        let found = find_foreign(vec![folder.clone()], &[]).unwrap();
        // The content of a folder of a service may belong to that service; the folder itself not.
        let service = [(folder.join("logs"), mine.clone())];
        let found_with_service = find_foreign(vec![folder.clone()], &service).unwrap();
        let only_the_content = find_foreign(vec![planted.clone()], &service).unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        if owns_the_machine(&mine) {
            assert_eq!(found, None);
        } else {
            assert!(matches!(found, Some(Foreign::Owner(_, ref sid)) if *sid == mine), "{found:?}");
            assert!(matches!(found_with_service, Some(Foreign::Owner(ref path, _)) if *path != planted), "{found_with_service:?}");
            assert_eq!(only_the_content, None);
        }
    }

    #[test]
    fn a_junction_is_refused_and_not_followed() {
        let folder = new_folder("junction");
        // A link to a folder needs no privilege when it is a junction; `mklink /J` makes one.
        let link = folder.join("alpha");
        let made = std::process::Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(std::env::var_os("SystemRoot").unwrap())
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        let found = find_foreign(vec![link.clone()], &[]).unwrap();
        std::fs::remove_dir(&link).unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(found, Some(Foreign::Link(link)));
    }
}
