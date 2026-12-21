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
/// folder of one tenant, and the folders of the runner service on Windows.
pub fn tenant_folder(path: &Path, accounts: &[AccountId]) -> Result<()> {
    let entries: Vec<(AccountId, Right)> = accounts.iter().map(|account| (account.clone(), Right::Modify)).collect();
    imp::apply(path, &entries, Mode::Tenant)
}

/// The accounts that can change a file, or what a folder holds: its owner, who may always
/// rewrite the permissions, and every account that an entry of the permission list lets write
/// the file (in a folder: add a file or delete one), delete it or change its permissions. A file
/// without a permission list is open to everyone. The owner comes first.
#[cfg(windows)]
pub fn writers(path: &Path) -> Result<Vec<AccountId>> {
    imp::writers(path)
}

/// The names of the accounts that can change `path`, without the ones that own the machine
/// anyway (see [`super::ownership::owns_the_machine`]).
#[cfg(windows)]
pub fn others_who_can_change(path: &Path) -> Result<Vec<String>> {
    let mut others: Vec<String> = writers(path)?
        .iter()
        .filter(|account| !super::ownership::owns_the_machine(&account.0))
        .map(super::identity::account_name)
        .collect();
    others.sort();
    others.dedup();
    Ok(others)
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
    use std::ffi::c_void;
    use std::path::Path;

    use anyhow::{Context, Result, bail};
    use windows::Win32::Foundation::{GENERIC_ALL, GENERIC_WRITE, HLOCAL, LocalFree, WIN32_ERROR};
    use windows::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE, ProgressInvokeNever, SE_FILE_OBJECT, SET_ACCESS,
        SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
        TreeResetNamedSecurityInfoW,
    };
    use windows::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_FLAGS, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce, INHERIT_ONLY_ACE,
        NO_INHERITANCE, OBJECT_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    };
    use windows::Win32::Storage::FileSystem::{
        DELETE, FILE_APPEND_DATA, FILE_DELETE_CHILD, FILE_WRITE_DATA, WRITE_DAC, WRITE_OWNER,
    };
    use windows::core::{HSTRING, PWSTR};

    use super::{Mode, Right};
    use crate::platform::identity::{ADMINISTRATORS_SID, AccountId, OwnedSid, SYSTEM_SID, USERS_SID, sid_to_string};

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
        let sids: Vec<OwnedSid> = entries.iter().map(|(sid, _)| OwnedSid::parse(sid)).collect::<windows::core::Result<_>>()?;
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

    /// Writing the content, deleting the file or changing its permissions or its owner. On a
    /// folder the first two add a file and a folder, and the third deletes what it holds.
    const WRITE_RIGHTS: u32 = FILE_WRITE_DATA.0
        | FILE_APPEND_DATA.0
        | FILE_DELETE_CHILD.0
        | DELETE.0
        | WRITE_DAC.0
        | WRITE_OWNER.0
        | GENERIC_WRITE.0
        | GENERIC_ALL.0;
    /// The entry types that allow, and that start with the mask and the SID.
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const ACCESS_ALLOWED_CALLBACK_ACE_TYPE: u8 = 9;
    const EVERYONE_SID: &str = "S-1-1-0";

    fn grants_write(mask: u32) -> bool {
        mask & WRITE_RIGHTS != 0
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

    pub fn writers(path: &Path) -> Result<Vec<AccountId>> {
        let wide = HSTRING::from(path.as_os_str());
        let mut owner = PSID::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `wide` is a NUL-terminated path; the owner and the list point into the
        // descriptor, which lives until the end of this function.
        let status = unsafe {
            GetNamedSecurityInfoW(
                &wide,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                Some(&raw mut owner),
                None,
                Some(&raw mut dacl),
                None,
                &raw mut descriptor,
            )
        };
        check(status, "reading the permissions", path)?;
        let _descriptor = Descriptor(descriptor);
        // SAFETY: the owner SID of the descriptor above.
        let mut accounts = vec![AccountId(unsafe { sid_to_string(owner)? })];
        if dacl.is_null() {
            accounts.push(AccountId(EVERYONE_SID.to_owned()));
            return Ok(accounts);
        }
        // SAFETY: a valid list of the descriptor above.
        let count = unsafe { (*dacl).AceCount };
        for index in 0..u32::from(count) {
            let mut ace: *mut c_void = std::ptr::null_mut();
            // SAFETY: the index is below the count of the list; the entry stays in the descriptor.
            unsafe { GetAce(dacl, index, &raw mut ace) }.with_context(|| format!("read the permissions of {}", path.display()))?;
            // SAFETY: every entry starts with its header.
            let header = unsafe { *ace.cast::<ACE_HEADER>() };
            let applies = u32::from(header.AceFlags) & INHERIT_ONLY_ACE.0 == 0;
            if !applies || !matches!(header.AceType, ACCESS_ALLOWED_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_ACE_TYPE) {
                continue;
            }
            // SAFETY: both allowing types have the layout of ACCESS_ALLOWED_ACE, the SID starts at
            // `SidStart`.
            let (mask, sid) = unsafe {
                let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
                ((*allowed).Mask, PSID((&raw mut (*allowed).SidStart).cast()))
            };
            if grants_write(mask) {
                // SAFETY: the SID of the entry above.
                accounts.push(AccountId(unsafe { sid_to_string(sid)? }));
            }
        }
        Ok(accounts)
    }

    #[cfg(test)]
    mod tests {
        use std::path::Path;

        use super::{FULL_CONTROL, MODIFY, READ_AND_EXECUTE, apply, grants_write, writers};
        use crate::platform::acl::{Mode, Right};
        use crate::platform::identity::{ADMINISTRATORS_SID, AccountId, SYSTEM_SID};
        use crate::platform::ownership::owns_the_machine;

        #[test]
        fn reading_is_not_writing() {
            assert!(!grants_write(READ_AND_EXECUTE));
            assert!(grants_write(MODIFY));
            assert!(grants_write(FULL_CONTROL));
            // Changing the permissions or the owner is as good as writing.
            assert!(grants_write(0x0004_0000));
            assert!(grants_write(0x0008_0000));
        }

        #[test]
        fn the_writers_of_a_file_of_a_user_include_that_user() {
            let file = std::env::temp_dir().join(format!("alyvix-writers-{}", uuid::Uuid::new_v4()));
            std::fs::write(&file, "{}").unwrap();
            let accounts = writers(&file).unwrap();
            std::fs::remove_file(&file).unwrap();
            assert!(accounts.iter().any(|account| account.0 != SYSTEM_SID && account.0 != ADMINISTRATORS_SID));
        }

        /// An account that can write a folder can put a junction into it, and turn the folder
        /// itself into one when it is empty. What the junction names must keep its permissions.
        #[test]
        fn a_junction_keeps_the_permissions_of_the_folder_it_names() {
            const GUESTS_SID: &str = "S-1-5-32-546";
            let root = std::env::temp_dir().join(format!("alyvix-acl-{}", uuid::Uuid::new_v4()));
            let (outside, folder, replaced) = (root.join("outside"), root.join("folder"), root.join("replaced"));
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::create_dir_all(folder.join("plain")).unwrap();
            std::fs::write(outside.join("secret"), "text").unwrap();
            let junction = |link: &Path| {
                // A junction needs no privilege, and the standard library cannot make one.
                let made = std::process::Command::new("cmd.exe").args(["/C", "mklink", "/J"]).arg(link).arg(&outside).output().unwrap();
                assert!(made.status.success(), "{made:?}");
            };
            junction(&folder.join("inside"));
            junction(&replaced);
            let lists = || [writers(&outside).unwrap(), writers(&outside.join("secret")).unwrap()];
            let before = lists();
            // Giving a folder to the Administrators needs an elevated process, as the orchestrator
            // and the builds are: without one there is nothing to compare.
            if owns_the_machine(&before[0][0].0) {
                let guests = [(AccountId(GUESTS_SID.to_owned()), Right::Modify)];
                apply(&folder, &guests, Mode::Tenant).unwrap();
                apply(&replaced, &guests, Mode::Tenant).unwrap();
                apply(&replaced, &[], Mode::Traverse).unwrap();
                assert!(writers(&folder.join("plain")).unwrap().contains(&AccountId(GUESTS_SID.to_owned())));
                assert_eq!(lists(), before);
            }
            std::fs::remove_dir(folder.join("inside")).unwrap();
            std::fs::remove_dir(&replaced).unwrap();
            std::fs::remove_dir_all(&root).unwrap();
        }
    }
}

#[cfg(unix)]
mod imp {
    use std::fs;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, open, openat};
    use nix::sys::stat::{Mode as FileMode, SFlag, fstat};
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

    /// How many levels below its folder `walk` goes. Every level keeps one descriptor open, and
    /// the agents choose how deep a tenant folder is.
    const MAX_DEPTH: usize = 64;

    /// Open one item without following a link and without the right to read or write it: the
    /// descriptor only pins the item, so the next steps cannot be sent to another one.
    /// `parent` is the pinned folder that holds `name`; without it `name` is a whole path.
    fn pin(parent: Option<&OwnedFd>, name: &Path) -> nix::Result<OwnedFd> {
        let flags = OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        match parent {
            Some(parent) => openat(parent, name, flags, FileMode::empty()),
            None => open(name, flags, FileMode::empty()),
        }
    }

    /// Apply `each` to `path` and, for a folder, to everything below it.
    ///
    /// Agents can write inside a tenant folder while this code runs as root, so no step trusts
    /// a name twice. Every item is pinned first, its kind is read from the descriptor, and
    /// `each` gets `/proc/self/fd/N`: a path to the pinned item itself, whatever is under its
    /// name by then. Left as they are: symbolic links and special files, a file with a second
    /// name (a hard link can lead to a file outside the folder), and what is deeper than
    /// `MAX_DEPTH`.
    fn walk(path: &Path, each: &mut dyn FnMut(&Path, bool) -> Result<()>) -> Result<()> {
        let item = pin(None, path).with_context(|| format!("open {}", path.display()))?;
        walk_pinned(&item, path, 0, each)
    }

    fn walk_pinned(item: &OwnedFd, shown: &Path, depth: usize, each: &mut dyn FnMut(&Path, bool) -> Result<()>) -> Result<()> {
        let stat = fstat(item).with_context(|| format!("stat {}", shown.display()))?;
        let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
        let is_dir = kind == SFlag::S_IFDIR;
        if !is_dir && (kind != SFlag::S_IFREG || stat.st_nlink != 1) {
            return Ok(());
        }
        let through = PathBuf::from(format!("/proc/self/fd/{}", item.as_raw_fd()));
        each(&through, is_dir).with_context(|| format!("set the permissions of {} through /proc/self/fd", shown.display()))?;
        if !is_dir {
            return Ok(());
        }
        if depth == MAX_DEPTH {
            tracing::warn!("{} is nested too deeply: the permissions of what it holds are not set", shown.display());
            return Ok(());
        }
        for entry in fs::read_dir(&through).with_context(|| format!("read {}", shown.display()))? {
            let name = entry.with_context(|| format!("read {}", shown.display()))?.file_name();
            match pin(Some(item), Path::new(&name)) {
                Ok(child) => walk_pinned(&child, &shown.join(&name), depth + 1, each)?,
                // Deleted since the folder was listed.
                Err(Errno::ENOENT) => {}
                Err(err) => return Err(err).with_context(|| format!("open {}", shown.join(&name).display())),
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
            exacl::setfacl(&[item], &entries, AclOption::empty()).context("the file system does not accept POSIX ACLs")
        })
    }

    #[cfg(test)]
    mod tests {
        use std::os::unix::fs::symlink;

        use super::*;

        fn mode(path: &Path) -> u32 {
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        #[test]
        fn the_walk_changes_what_it_opened_and_follows_no_link() {
            let root = std::env::temp_dir().join(format!("alyvix-acl-test-{}", uuid::Uuid::new_v4().simple()));
            let (outside, folder) = (root.join("outside"), root.join("folder"));
            fs::create_dir_all(&outside).unwrap();
            fs::create_dir_all(folder.join("sub")).unwrap();
            for file in [outside.join("secret"), outside.join("twice"), folder.join("sub").join("file")] {
                fs::write(&file, "text").unwrap();
                fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
            }
            fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).unwrap();
            symlink(outside.join("secret"), folder.join("link")).unwrap();
            symlink(&outside, folder.join("sub").join("folder-link")).unwrap();
            fs::hard_link(outside.join("twice"), folder.join("second-name")).unwrap();

            let mut seen = Vec::new();
            walk(&folder, &mut |item, is_dir| {
                seen.push((fs::read_link(item)?, is_dir));
                fs::set_permissions(item, fs::Permissions::from_mode(if is_dir { 0o750 } else { 0o640 }))?;
                Ok(())
            })
            .unwrap();

            let folder = folder.canonicalize().unwrap();
            seen.sort();
            assert_eq!(seen, [(folder.clone(), true), (folder.join("sub"), true), (folder.join("sub").join("file"), false)]);
            assert_eq!((mode(&folder), mode(&folder.join("sub").join("file"))), (0o750, 0o640));
            assert_eq!((mode(&outside), mode(&outside.join("secret")), mode(&outside.join("twice"))), (0o700, 0o600, 0o600));
            fs::remove_dir_all(&root).unwrap();
        }
    }
}
