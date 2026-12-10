// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Version of an Alyvix package installed in a configured Python, read from the
//! `<package>-<version>.dist-info/METADATA` file of its site-packages: the core of Alyvix 4
//! ([`ALYVIX_4`]) or the runtime of the new test cases ([`RUNTIME`]).
//!
//! The file is only read: the orchestrator runs as LocalSystem / root and never starts a program
//! from a path that a configuration value chooses.

use std::path::{Path, PathBuf};

/// Start of the name of the `.dist-info` folder of the core of Alyvix 4.
pub const ALYVIX_4: &str = "alyvix-";
/// The same for the runtime of the new test cases, which is another package.
pub const RUNTIME: &str = "alyvix_alpha-";
const DIST_INFO_SUFFIX: &str = ".dist-info";

/// The folders where pip installs the packages of the Python in `python_home`.
fn package_dirs(python_home: &Path) -> Vec<PathBuf> {
    if cfg!(windows) {
        let mut dirs = vec![python_home.join("Lib").join("site-packages")];
        // A virtual environment keeps the executable in `Scripts` and the packages next to it.
        if let Some(environment) = python_home.parent().filter(|parent| parent.join("pyvenv.cfg").is_file()) {
            dirs.push(environment.join("Lib").join("site-packages"));
        }
        return dirs;
    }
    // `python_home` is the folder of the executable (`<prefix>/bin`).
    let prefix = python_home.parent().unwrap_or(python_home);
    let mut dirs = Vec::new();
    for lib in [prefix.join("lib"), prefix.join("local").join("lib")] {
        let Ok(entries) = std::fs::read_dir(&lib) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("python3") {
                dirs.push(entry.path().join("site-packages"));
                dirs.push(entry.path().join("dist-packages"));
            }
        }
    }
    dirs.push(prefix.join("lib").join("python3").join("dist-packages"));
    dirs
}

/// The `Version:` field of a METADATA file.
fn parse_version(metadata: &str) -> Option<String> {
    metadata
        .lines()
        .take_while(|line| !line.is_empty())
        .find_map(|line| line.strip_prefix("Version:"))
        .map(str::trim)
        .filter(|version| !version.is_empty())
        .map(str::to_owned)
}

fn find_version(python_home: &Path, prefix: &str) -> Option<String> {
    for dir in package_dirs(python_home) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if name.starts_with(prefix) && name.ends_with(DIST_INFO_SUFFIX) {
                let metadata = std::fs::read_to_string(entry.path().join("METADATA")).ok()?;
                return parse_version(&metadata);
            }
        }
    }
    None
}

/// The installed version of the package whose `.dist-info` folder starts with `prefix`; `None`
/// when `python_home` is empty or the package is not installed.
pub async fn installed_version(python_home: &str, prefix: &'static str) -> Option<String> {
    if python_home.is_empty() {
        return None;
    }
    let home = PathBuf::from(python_home);
    tokio::task::spawn_blocking(move || find_version(&home, prefix)).await.ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_version_field() {
        let metadata = "Metadata-Version: 2.1\nName: alyvix\nVersion: 3.9.0\nSummary: Alyvix\n\nVersion: 0.0.0\n";
        assert_eq!(parse_version(metadata).as_deref(), Some("3.9.0"));
        assert_eq!(parse_version("Name: alyvix\n"), None);
        assert_eq!(parse_version("Version:   \n"), None);
    }

    #[test]
    fn finds_the_dist_info_folder() {
        let home = std::env::temp_dir().join(format!("alyvix-python-{}", uuid::Uuid::new_v4()));
        let packages = if cfg!(windows) {
            home.join("Lib").join("site-packages")
        } else {
            home.join("lib").join("python3.12").join("site-packages")
        };
        let dist_info = packages.join("alyvix-3.10.1.dist-info");
        std::fs::create_dir_all(&dist_info).unwrap();
        std::fs::write(dist_info.join("METADATA"), "Name: alyvix\nVersion: 3.10.1\n").unwrap();
        let python_home = if cfg!(windows) { home.clone() } else { home.join("bin") };
        assert_eq!(find_version(&python_home, ALYVIX_4).as_deref(), Some("3.10.1"));
        // The runtime of the new test cases is another package: one is never taken for the other.
        assert_eq!(find_version(&python_home, RUNTIME), None);
        let runtime = packages.join("alyvix_alpha-0.4.0.dist-info");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::write(runtime.join("METADATA"), "Name: alyvix-alpha\nVersion: 0.4.0\n").unwrap();
        assert_eq!(find_version(&python_home, RUNTIME).as_deref(), Some("0.4.0"));
        assert_eq!(find_version(&python_home, ALYVIX_4).as_deref(), Some("3.10.1"));
        assert_eq!(find_version(Path::new("/no/such/python"), ALYVIX_4), None);
        // The executable of a virtual environment on Windows is one folder down.
        if cfg!(windows) {
            let scripts = home.join("Scripts");
            assert_eq!(find_version(&scripts, RUNTIME), None);
            std::fs::write(home.join("pyvenv.cfg"), "home = C:\\Python\n").unwrap();
            assert_eq!(find_version(&scripts, RUNTIME).as_deref(), Some("0.4.0"));
        }
        std::fs::remove_dir_all(&home).unwrap();
    }
}
