// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Filesystem operations, run on the blocking thread pool.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;

/// Timestamped copies saved by the editor, e.g. `name_20240101_120000_UTC+1.alyvix`.
static TIMESTAMPED_COPY: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)_\d{8}_\d{6}_UTC\+\d{1,4}\.").ok());

pub fn tenant_folder(testcase_path: &str, tenant_name: &str, tenant_id: i32) -> PathBuf {
    Path::new(testcase_path).join(format!("{tenant_name}-{tenant_id}"))
}

pub async fn remove_tree(path: PathBuf) -> Result<()> {
    match tokio::fs::remove_dir_all(&path).await {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            Err(err).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn is_testcase_file(name: &str) -> bool {
    name.to_lowercase().ends_with("alyvix")
        && !TIMESTAMPED_COPY.as_ref().is_some_and(|copy| copy.is_match(name))
}

/// The `.alyvix` files of a folder, without the timestamped copies saved by the editor.
pub async fn list_testcase_filenames(folder: PathBuf) -> Result<Vec<String>> {
    tokio::task::spawn_blocking(move || {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&folder).with_context(|| format!("read {}", folder.display()))? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            if let Some(name) = entry.file_name().to_str().filter(|name| is_testcase_file(name)) {
                names.push(name.to_owned());
            }
        }
        names.sort();
        Ok(names)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::is_testcase_file;

    #[test]
    fn testcase_files() {
        assert!(is_testcase_file("login.alyvix"));
        assert!(is_testcase_file("LOGIN.ALYVIX"));
        assert!(!is_testcase_file("login_20240101_120000_UTC+1.alyvix"));
        assert!(!is_testcase_file("login.txt"));
    }
}
