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
/// file is created with mode 0600; callers set the final permissions.
pub fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    let temp = temporary(path);
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp).with_context(|| format!("create {}", temp.display()))?;
        file.write_all(content).with_context(|| format!("write {}", temp.display()))?;
        file.sync_all().with_context(|| format!("flush {}", temp.display()))?;
    }
    replace(&temp, path).with_context(|| format!("replace {}", path.display()))
}

/// Remove a `<path>.tmp` left by a crash during [`write_atomic`].
pub fn remove_leftover(path: &Path) {
    let _ = std::fs::remove_file(temporary(path));
}

#[cfg(windows)]
fn replace(from: &Path, to: &Path) -> Result<()> {
    use windows::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW};
    use windows::core::HSTRING;

    // SAFETY: two NUL-terminated paths that live for the whole call.
    unsafe {
        MoveFileExW(
            &HSTRING::from(from.as_os_str()),
            &HSTRING::from(to.as_os_str()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .context("MoveFileExW failed")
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
}
