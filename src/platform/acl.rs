// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Permissions of the files and folders of Alyvix.
//!
//! Every function sets the whole permission list, it never adds to what is there: a folder that
//! somebody opened up is closed again at the next start of the orchestrator. Administrators and
//! SYSTEM (Linux: root) always have full control.
//!
//! Windows: protected DACLs (no inheritance from the parent), entries by SID; on folders the
//! children are reset to inherit from the folder, so files moved in from elsewhere lose the
//! permissions they had. Linux: owner, group and mode, plus POSIX ACLs on the tenant folders.

use std::path::Path;

use anyhow::Result;

use super::identity::AccountId;

/// What one account may do with a file or folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Right {
    /// Read the content; on a folder also list it.
    Read,
    /// Read, write, create and delete, but not change the permissions.
    Modify,
}

/// Admins only: the secrets store, the orchestrator logs.
pub fn private(path: &Path) -> Result<()> {
    imp::apply(path, &[], Mode::Private)
}

/// Admins, plus read access for the web server account: `config.json`, `mapping.json`, the JWT key
/// and the public HTTPS certificate.
pub fn readable_by_web_server(path: &Path, web_server: Option<&AccountId>) -> Result<()> {
    let entries: Vec<(AccountId, Right)> = web_server.map(|account| (account.clone(), Right::Read)).into_iter().collect();
    imp::apply(path, &entries, Mode::WebServerGroup)
}

/// Admins, plus modify access for the web server account: its log folder.
pub fn writable_by_web_server(path: &Path, web_server: Option<&AccountId>) -> Result<()> {
    let entries: Vec<(AccountId, Right)> = web_server.map(|account| (account.clone(), Right::Modify)).into_iter().collect();
    imp::apply(path, &entries, Mode::WebServerOwned)
}

/// Admins, plus read access for every local user and, named explicitly, the web server account
/// (a service account may not be in Users): the internal CA certificate.
pub fn readable_by_everyone(path: &Path, web_server: Option<&AccountId>) -> Result<()> {
    let entries: Vec<(AccountId, Right)> = web_server.map(|account| (account.clone(), Right::Read)).into_iter().collect();
    imp::apply(path, &entries, Mode::Public)
}

/// Admins only, but other users may go through the folder to a subfolder they have rights on:
/// `test_case_path` and `test_case_path/tenants`. Only the folder itself is changed: its
/// children keep their own permissions.
pub fn traverse_only(path: &Path) -> Result<()> {
    imp::apply(path, &[], Mode::Traverse)
}

/// The data folder of Alyvix (`%ProgramData%\Alyvix`, `/var/lib/alyvix`): every user may read,
/// only admins may create or change anything. Only the folder itself is changed; the files and
/// folders that need other permissions get them from their own call.
pub fn data_root(path: &Path) -> Result<()> {
    imp::apply(path, &[], Mode::Root)
}

/// Admins, plus read and write for the given accounts, on the folder and everything inside: the
/// folder of one tenant.
pub fn tenant_folder(path: &Path, accounts: &[AccountId]) -> Result<()> {
    let entries: Vec<(AccountId, Right)> = accounts.iter().map(|account| (account.clone(), Right::Modify)).collect();
    imp::apply(path, &entries, Mode::Tenant)
}

/// How the owner and the mode are chosen on Linux; on Windows the entries, and whether the
/// children are reset too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Private,
    WebServerGroup,
    WebServerOwned,
    Public,
    Traverse,
    Root,
    Tenant,
}

#[cfg(windows)]
mod imp {
    use std::path::Path;

    use anyhow::{Context, Result, bail};
    use windows::Win32::Foundation::{HLOCAL, LocalFree, WIN32_ERROR};
    use windows::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, NO_MULTIPLE_TRUSTEE, ProgressInvokeNever, SE_FILE_OBJECT, SET_ACCESS, SetEntriesInAclW,
        SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W, TreeResetNamedSecurityInfoW,
    };
    use windows::Win32::Security::{
        ACE_FLAGS, ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE, OBJECT_SECURITY_INFORMATION,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    };
    use windows::core::{HSTRING, PWSTR};

    use super::{Mode, Right};
    use crate::platform::identity::{ADMINISTRATORS_SID, AccountId, OwnedSid, SYSTEM_SID, USERS_SID};

    const FULL_CONTROL: u32 = 0x001F_01FF;
    const MODIFY: u32 = 0x0013_01BF;
    const READ_AND_EXECUTE: u32 = 0x0012_00A9;

    fn mask(right: Right) -> u32 {
        match right {
            Right::Read => READ_AND_EXECUTE,
            Right::Modify => MODIFY,
        }
    }

    fn check(status: WIN32_ERROR, what: &str, path: &Path) -> Result<()> {
        if status.is_err() {
            bail!("{what} on {} failed (Win32 error {})", path.display(), status.0);
        }
        Ok(())
    }

    pub fn apply(path: &Path, extra: &[(AccountId, Right)], mode: Mode) -> Result<()> {
        let mut entries: Vec<(String, u32)> =
            vec![(SYSTEM_SID.to_owned(), FULL_CONTROL), (ADMINISTRATORS_SID.to_owned(), FULL_CONTROL)];
        if matches!(mode, Mode::Public | Mode::Root) {
            entries.push((USERS_SID.to_owned(), READ_AND_EXECUTE));
        }
        // The owner may always change the permissions, so it is set to Administrators: an agent
        // that created a file or folder here first must not keep that power.
        let owner = OwnedSid::parse(ADMINISTRATORS_SID)?;
        // Folders that only exist to be traversed, or that hold other protected folders, change
        // alone; the others reset their whole content.
        let reset_children = !matches!(mode, Mode::Traverse | Mode::Root);
        entries.extend(extra.iter().map(|(account, right)| (account.0.clone(), mask(*right))));

        let is_dir = path.is_dir();
        let inheritance: ACE_FLAGS = if is_dir { SUB_CONTAINERS_AND_OBJECTS_INHERIT } else { NO_INHERITANCE };
        let sids: Vec<OwnedSid> = entries.iter().map(|(sid, _)| OwnedSid::parse(sid)).collect::<Result<_>>()?;
        let explicit: Vec<EXPLICIT_ACCESS_W> = sids
            .iter()
            .zip(&entries)
            .map(|(sid, (_, access))| EXPLICIT_ACCESS_W {
                grfAccessPermissions: *access,
                grfAccessMode: SET_ACCESS,
                grfInheritance: inheritance,
                Trustee: TRUSTEE_W {
                    pMultipleTrustee: std::ptr::null_mut(),
                    MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                    TrusteeForm: TRUSTEE_IS_SID,
                    TrusteeType: TRUSTEE_IS_UNKNOWN,
                    ptstrName: PWSTR(sid.as_psid().0.cast()),
                },
            })
            .collect();

        let mut acl: *mut ACL = std::ptr::null_mut();
        // SAFETY: the entries point to SIDs that live until the end of this function; the new ACL
        // is freed below.
        let status = unsafe { SetEntriesInAclW(Some(&explicit), None, &raw mut acl) };
        check(status, "building the permission list", path)?;
        let wide = HSTRING::from(path.as_os_str());
        let info: OBJECT_SECURITY_INFORMATION =
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION;
        // SAFETY: `acl` is the valid ACL built above, `owner` a valid SID and `wide` a
        // NUL-terminated path.
        let status = unsafe {
            if is_dir && reset_children {
                // The folder gets the list, every child is reset to inherit it (explicit entries
                // that someone added to a child are removed).
                TreeResetNamedSecurityInfoW(
                    &wide,
                    SE_FILE_OBJECT,
                    info,
                    Some(owner.as_psid()),
                    None,
                    Some(acl),
                    None,
                    false,
                    None,
                    ProgressInvokeNever,
                    None,
                )
            } else {
                SetNamedSecurityInfoW(&wide, SE_FILE_OBJECT, info, Some(owner.as_psid()), None, Some(acl), None)
            }
        };
        // SAFETY: allocated by SetEntriesInAclW with LocalAlloc.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(acl.cast())));
        }
        check(status, "setting the permissions", path).context("permissions not applied")
    }
}

#[cfg(unix)]
mod imp {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use anyhow::{Context, Result};
    use nix::unistd::{Gid, Uid, User, chown};

    use super::{Mode, Right};
    use crate::platform::identity::AccountId;

    fn set(path: &Path, uid: u32, gid: u32, mode: u32) -> Result<()> {
        chown(path, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid))).with_context(|| format!("chown {}", path.display()))?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).with_context(|| format!("chmod {}", path.display()))
    }

    fn primary_group(uid: u32) -> u32 {
        match User::from_uid(Uid::from_raw(uid)) {
            Ok(Some(user)) => user.gid.as_raw(),
            _ => 0,
        }
    }

    /// Apply `each` to `path` and, for a folder, to everything below it (symbolic links are
    /// skipped, so a link cannot redirect the change to another file).
    fn walk(path: &Path, each: &mut dyn FnMut(&Path, bool) -> Result<()>) -> Result<()> {
        let metadata = fs::symlink_metadata(path).with_context(|| format!("stat {}", path.display()))?;
        if metadata.file_type().is_symlink() {
            return Ok(());
        }
        let is_dir = metadata.is_dir();
        each(path, is_dir)?;
        if is_dir {
            for entry in fs::read_dir(path).with_context(|| format!("read {}", path.display()))? {
                walk(&entry?.path(), each)?;
            }
        }
        Ok(())
    }

    pub fn apply(path: &Path, extra: &[(AccountId, Right)], mode: Mode) -> Result<()> {
        match mode {
            Mode::Private => walk(path, &mut |item, is_dir| set(item, 0, 0, if is_dir { 0o700 } else { 0o600 })),
            Mode::Public => walk(path, &mut |item, is_dir| set(item, 0, 0, if is_dir { 0o755 } else { 0o644 })),
            Mode::Traverse => set(path, 0, 0, 0o711),
            Mode::Root => set(path, 0, 0, 0o755),
            Mode::WebServerGroup => {
                let gid = extra.first().map_or(0, |(account, _)| primary_group(account.0));
                walk(path, &mut |item, is_dir| set(item, 0, gid, if is_dir { 0o750 } else { 0o640 }))
            }
            Mode::WebServerOwned => {
                let (uid, gid) = extra.first().map_or((0, 0), |(account, _)| (account.0, primary_group(account.0)));
                set(path, uid, gid, 0o750)
            }
            Mode::Tenant => tenant(path, extra),
        }
    }

    /// Owner root, mode 0700 on folders and 0600 on files, plus one ACL entry per agent account,
    /// an explicit mask (`cp` would otherwise copy the group bits of the source into it) and the
    /// same entries as default ACL of every folder, so new files get them too.
    fn tenant(path: &Path, accounts: &[(AccountId, Right)]) -> Result<()> {
        use exacl::{AclEntry, AclOption, Flag, Perm};

        let all = Perm::READ | Perm::WRITE | Perm::EXECUTE;
        let read_write = Perm::READ | Perm::WRITE;
        walk(path, &mut |item, is_dir| {
            // A file keeps its owner (the agent that wrote it); a folder goes back to root.
            if is_dir {
                chown(item, Some(Uid::from_raw(0)), Some(Gid::from_raw(0))).with_context(|| format!("chown {}", item.display()))?;
            }
            let perms = if is_dir { all } else { read_write };
            let mut entries = vec![
                AclEntry::allow_user("", perms, None),
                AclEntry::allow_group("", Perm::empty(), None),
                AclEntry::allow_other(Perm::empty(), None),
                AclEntry::allow_mask(all, None),
            ];
            entries.extend(accounts.iter().map(|(account, _)| AclEntry::allow_user(&account.0.to_string(), perms, None)));
            if is_dir {
                entries.push(AclEntry::allow_user("", all, Flag::DEFAULT));
                entries.push(AclEntry::allow_group("", Perm::empty(), Flag::DEFAULT));
                entries.push(AclEntry::allow_other(Perm::empty(), Flag::DEFAULT));
                entries.push(AclEntry::allow_mask(all, Flag::DEFAULT));
                entries.extend(
                    accounts.iter().map(|(account, _)| AclEntry::allow_user(&account.0.to_string(), all, Flag::DEFAULT)),
                );
            }
            exacl::setfacl(&[item], &entries, AclOption::empty())
                .with_context(|| format!("the file system of {} does not accept POSIX ACLs", item.display()))
        })
    }
}
