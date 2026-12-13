// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What `--setup` finds on the machine and proposes as answers. Nothing here is written to the
//! configuration unless the administrator takes it.

#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;

/// The proposals; empty when nothing was found.
#[derive(Debug, Default)]
pub struct Found {
    /// Folders that hold a Python, the newest version first.
    pub python_homes: Vec<String>,
    pub test_case_path: Option<String>,
    /// `root.crt` in the data folder of a local PostgreSQL.
    pub ssl_root_cert: Option<String>,
    pub database_port: Option<u16>,
}

fn existing_file(path: PathBuf) -> Option<String> {
    path.is_file().then(|| path.display().to_string())
}

/// Windows: the Python and the PostgreSQL that their installers wrote in the registry (64-bit
/// view), and `C:\alyvix_testcases` when it exists.
#[cfg(windows)]
pub fn found() -> Found {
    use super::windows::{registry_number, registry_subkeys, registry_text};

    let mut pythons: Vec<(Vec<u32>, String)> = Vec::new();
    for company in registry_subkeys(r"SOFTWARE\Python") {
        for tag in registry_subkeys(&format!(r"SOFTWARE\Python\{company}")) {
            let Some(home) = registry_text(&format!(r"SOFTWARE\Python\{company}\{tag}\InstallPath"), "") else {
                continue;
            };
            let home = home.trim_end_matches('\\').to_owned();
            if Path::new(&home).join("python.exe").is_file() {
                pythons.push((version_of(&tag), home));
            }
        }
    }
    pythons.sort_by(|a, b| b.0.cmp(&a.0));
    let ssl_root_cert = registry_subkeys(r"SOFTWARE\PostgreSQL\Installations").into_iter().find_map(|installation| {
        let data = registry_text(&format!(r"SOFTWARE\PostgreSQL\Installations\{installation}"), "Data Directory")?;
        existing_file(Path::new(&data).join("root.crt"))
    });
    let database_port = registry_subkeys(r"SOFTWARE\PostgreSQL\Services")
        .into_iter()
        .find_map(|service| registry_number(&format!(r"SOFTWARE\PostgreSQL\Services\{service}"), "Port"))
        .and_then(|port| u16::try_from(port).ok());
    let test_cases = Path::new(r"C:\alyvix_testcases");
    Found {
        python_homes: pythons.into_iter().map(|(_, home)| home).collect(),
        test_case_path: test_cases.is_dir().then(|| test_cases.display().to_string()),
        ssl_root_cert,
        database_port,
    }
}

/// Linux: `/usr/bin` when `python3` is there, and the `root.crt` of a local PostgreSQL (Debian and
/// Ubuntu: `/var/lib/postgresql/<version>/main`, the newest version first; Enterprise Linux:
/// `/var/lib/pgsql/data`).
#[cfg(unix)]
pub fn found() -> Found {
    let mut versions: Vec<(Vec<u32>, PathBuf)> = std::fs::read_dir("/var/lib/postgresql")
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| (version_of(&entry.file_name().to_string_lossy()), entry.path()))
        .collect();
    versions.sort_by(|a, b| b.0.cmp(&a.0));
    let ssl_root_cert = versions
        .into_iter()
        .map(|(_, folder)| folder.join("main").join("root.crt"))
        .chain([PathBuf::from("/var/lib/pgsql/data/root.crt")])
        .find_map(existing_file);
    Found {
        python_homes: if PathBuf::from("/usr/bin/python3").is_file() { vec!["/usr/bin".to_owned()] } else { Vec::new() },
        ssl_root_cert,
        ..Found::default()
    }
}

/// The numbers at the start of each part of a version: `3.14-32` is 3, 14.
fn version_of(tag: &str) -> Vec<u32> {
    tag.split('.')
        .map_while(|part| {
            let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::version_of;

    #[test]
    fn versions_sort_as_numbers() {
        assert_eq!(version_of("3.14-32"), [3, 14]);
        assert_eq!(version_of("16"), [16]);
        assert_eq!(version_of("main"), Vec::<u32>::new());
        assert!(version_of("3.14") > version_of("3.9"));
    }
}
