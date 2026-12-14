// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Atomic file replacement: a crash leaves either the old or the new content, never half a file.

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
/// takes the permissions of its folder: a secret in clear is written only into a folder that is
/// already private.
pub fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    let temp = temporary(path);
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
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
    use super::write_atomic;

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
