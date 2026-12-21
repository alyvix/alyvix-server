// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Writing files safely: atomic replacement (a crash leaves either the old or the new content,
//! never half a file), secrets that nobody else can open while they are written, and folders
//! that are born closed.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

fn temporary(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    path.with_file_name(name)
}

/// Write `content` to `<path>.tmp`, flush it to disk, then move it over `path`. On Linux the new
/// file is created with mode 0600; callers set the final permissions. On Windows the new file
/// takes the permissions of its folder: a secret is written with [`write_secret`] instead.
/// The temporary file is always a new one: a `<path>.tmp` that was there already is deleted
/// first, and one that cannot be deleted (another program has it open) is an error.
pub fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    let temp = temporary(path);
    remove_leftover(path);
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp).with_context(|| format!("create {}", temp.display()))?;
        file.write_all(content).with_context(|| format!("write {}", temp.display()))?;
        file.sync_all().with_context(|| format!("flush {}", temp.display()))?;
        drop(file);
        replace(&temp, path).with_context(|| format!("replace {}", path.display()))
    })();
    if written.is_err() {
        // The content may be a secret: it does not stay beside the file it could not replace.
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// Write a secret (a password, a key) to `file`, whatever the permissions of its folder.
///
/// Windows: a new file takes the permissions of its folder, which other users may read, and a
/// program that opens the file while it is written keeps its handle. So the secret is written
/// in a new folder that is closed first (administrators and the system only), gets the same
/// permissions of its own there, and is moved into place with them; the caller widens them when
/// another account must read the file. Needs an administrator. Linux: [`write_atomic`], whose
/// file is born with mode 0600.
pub fn write_secret(file: &Path, content: &[u8]) -> Result<()> {
    #[cfg(windows)]
    {
        use super::acl;

        let dir = file.parent().context("the file has no folder")?;
        let closed = dir.join(format!(".alyvix-secret-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&closed).with_context(|| format!("create {}", closed.display()))?;
        let written = (|| {
            acl::private(&closed)?;
            let inside = closed.join(file.file_name().context("the file has no name")?);
            write_atomic(&inside, content)?;
            acl::private(&inside)?;
            replace(&inside, file).with_context(|| format!("move the new content to {}", file.display()))
        })();
        let _ = std::fs::remove_dir_all(&closed);
        written
    }
    #[cfg(unix)]
    write_atomic(file, content)
}

/// Create `dir` and the folders above it that are missing. Windows: the highest folder that is
/// made gets the permissions of a data folder (administrators and the system change it, every
/// user reads it, nobody else adds to it) before anything is made inside, so that the others
/// take them. Without this a folder made in `%ProgramData%` lets every user add files and folders
/// to it. Needs an administrator. Linux: the folders are made with the file mask.
pub fn create_dir_closed(dir: &Path) -> Result<()> {
    #[cfg(windows)]
    if let Some(highest) = dir.ancestors().take_while(|folder| !folder.as_os_str().is_empty() && !folder.exists()).last() {
        std::fs::create_dir_all(highest).with_context(|| format!("create {}", highest.display()))?;
        super::acl::data_root(highest).with_context(|| format!("protect {}", highest.display()))?;
    }
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))
}

/// Remove a `<path>.tmp` left by a crash during [`write_atomic`].
pub fn remove_leftover(path: &Path) {
    let _ = std::fs::remove_file(temporary(path));
}

#[cfg(windows)]
fn replace(from: &Path, to: &Path) -> Result<()> {
    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
    use windows::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW};
    use windows::core::HSTRING;

    // Windows refuses the move while another program has the old file open, even for a moment: a
    // reader of this server, a virus scanner, a backup. The move is tried again for half a second.
    const TRIES: u64 = 10;
    let busy = [ERROR_ACCESS_DENIED.to_hresult(), ERROR_SHARING_VIOLATION.to_hresult()];
    let (from, to) = (HSTRING::from(from.as_os_str()), HSTRING::from(to.as_os_str()));
    let mut tried = 0;
    loop {
        // SAFETY: two NUL-terminated paths that live for the whole call.
        let moved = unsafe { MoveFileExW(&from, &to, MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) };
        match moved {
            Err(error) if tried < TRIES && busy.contains(&error.code()) => {
                tried += 1;
                std::thread::sleep(std::time::Duration::from_millis(10 * tried));
            }
            moved => return moved.context("MoveFileExW failed"),
        }
    }
}

#[cfg(unix)]
fn replace(from: &Path, to: &Path) -> Result<()> {
    std::fs::rename(from, to)?;
    // The rename itself is durable only once the folder is flushed.
    if let Some(parent) = to.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{write_atomic, write_secret};

    #[test]
    fn a_secret_is_closed_from_its_birth_and_leaves_nothing_beside_it() {
        // Closing a file gives it to the Administrators: that needs an administrator.
        #[cfg(windows)]
        if !crate::platform::identity::current_process_is_admin() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("alyvix-secret-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.json");
        std::fs::write(&file, "old").unwrap();
        write_secret(&file, b"new").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        #[cfg(windows)]
        assert_eq!(crate::platform::acl::others_who_can_change(&file).unwrap(), Vec::<String>::new());
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&file).unwrap().permissions()) & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_temporary_file_that_was_there_is_not_written_into() {
        use std::io::{Read, Seek, SeekFrom};

        let dir = std::env::temp_dir().join(format!("alyvix-atomic-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("value.txt");
        // As a program that made the temporary file first and keeps it open does.
        let mut planted =
            std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(dir.join("value.txt.tmp")).unwrap();
        // The write may fail (the name is still taken) or go to a new file: either way the
        // program that holds the old one does not see the content.
        let _ = write_atomic(&file, b"secret");
        let mut seen = Vec::new();
        planted.seek(SeekFrom::Start(0)).unwrap();
        planted.read_to_end(&mut seen).unwrap();
        drop(planted);
        assert_eq!(seen, b"");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_write_that_fails_leaves_no_temporary_file() {
        let dir = std::env::temp_dir().join(format!("alyvix-files-{}", uuid::Uuid::new_v4()));
        // The target is a folder that is not empty: no file can take its place.
        let target = dir.join("taken");
        std::fs::create_dir_all(target.join("inside")).unwrap();
        assert!(write_atomic(&target, b"secret").is_err());
        assert!(!dir.join("taken.tmp").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn replaces_the_content() {
        let dir = std::env::temp_dir().join(format!("alyvix-atomic-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("value.txt");
        write_atomic(&file, b"first").unwrap();
        write_atomic(&file, b"second").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"second");
        assert!(!dir.join("value.txt.tmp").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn replaces_a_file_that_another_program_has_open_for_a_moment() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let dir = std::env::temp_dir().join(format!("alyvix-atomic-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("value.txt");
        write_atomic(&file, b"first").unwrap();
        // As a scanner opens it: others may read the file, not move or delete it.
        let reader = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ.0).open(&file).unwrap();
        let closes = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(reader);
        });
        write_atomic(&file, b"second").unwrap();
        closes.join().unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"second");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
