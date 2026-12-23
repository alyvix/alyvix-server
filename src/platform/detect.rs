// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What `--setup` and the Windows installer find on the machine and propose as answers. Nothing
//! here is written to the configuration unless the administrator takes it.
//!
//! This file stands alone (the standard library and the `windows` crate only): the custom
//! actions of the Windows installer, `packaging/windows/actions`, compile it too.

#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;

#[cfg(windows)]
use windows::Win32::Foundation::ERROR_SUCCESS;
#[cfg(windows)]
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, RRF_RT_REG_DWORD, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    RRF_SUBKEY_WOW6464KEY, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
};
#[cfg(windows)]
use windows::core::{HSTRING, PWSTR};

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
/// view), and `C:\alyvix_testcases` when it exists. A Python that has Alyvix 3 comes before one
/// that has not, then the newest version first.
#[cfg(windows)]
pub fn found() -> Found {
    let mut pythons: Vec<((bool, Vec<u32>), String)> = Vec::new();
    for company in registry_subkeys(r"SOFTWARE\Python") {
        for tag in registry_subkeys(&format!(r"SOFTWARE\Python\{company}")) {
            let Some(home) = registry_text(&format!(r"SOFTWARE\Python\{company}\{tag}\InstallPath"), "") else {
                continue;
            };
            let home = home.trim_end_matches('\\').to_owned();
            if Path::new(&home).join("python.exe").is_file() {
                let alyvix = Path::new(&home).join("Lib").join("site-packages").join("alyvix").is_dir();
                pythons.push(((alyvix, version_of(&tag)), home));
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
    // Every user can make a folder in `C:\`, and who made it can change its permissions for as
    // long as it keeps it open: only a folder of the administrators is proposed.
    let trusted = test_cases.is_dir()
        && super::ownership::owner(test_cases).is_ok_and(|owner| super::ownership::owns_the_machine(&owner));
    Found {
        python_homes: pythons.into_iter().map(|(_, home)| home).collect(),
        test_case_path: trusted.then(|| test_cases.display().to_string()),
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

/// The names of the keys under `HKLM\<path>`, in the 64-bit view of the registry. A key that is
/// missing or cannot be read has none.
#[cfg(windows)]
fn registry_subkeys(path: &str) -> Vec<String> {
    let mut key = HKEY::default();
    // SAFETY: plain registry call; the handle is closed after the loop.
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &HSTRING::from(path), None, KEY_READ | KEY_WOW64_64KEY, &raw mut key) } != ERROR_SUCCESS {
        return Vec::new();
    }
    let mut names = Vec::new();
    // The longest name of a key is 255 characters.
    let mut buffer = [0u16; 256];
    for index in 0.. {
        let mut length = buffer.len() as u32;
        // SAFETY: `buffer` holds `length` characters and lives for the call.
        let status = unsafe { RegEnumKeyExW(key, index, Some(PWSTR(buffer.as_mut_ptr())), &raw mut length, None, None, None, None) };
        if status != ERROR_SUCCESS {
            break;
        }
        names.push(String::from_utf16_lossy(&buffer[..length as usize]));
    }
    // SAFETY: the handle opened above, closed once.
    let _ = unsafe { RegCloseKey(key) };
    names
}

/// A text value of `HKLM\<path>` in the 64-bit view of the registry; `name` empty is the default
/// value of the key. `None` when it is missing or is not text.
#[cfg(windows)]
pub fn registry_text(path: &str, name: &str) -> Option<String> {
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_SUBKEY_WOW6464KEY;
    let (path, name) = (HSTRING::from(path), HSTRING::from(name));
    let mut size = 0u32;
    // SAFETY: the first call only asks for the size of the value.
    if unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, &path, &name, flags, None, None, Some(&raw mut size)) } != ERROR_SUCCESS {
        return None;
    }
    let mut buffer = vec![0u16; (size as usize / 2).max(1)];
    // SAFETY: the buffer holds `size` bytes, as the first call said.
    let status = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, &path, &name, flags, None, Some(buffer.as_mut_ptr().cast()), Some(&raw mut size)) };
    if status != ERROR_SUCCESS {
        return None;
    }
    let length = (size as usize / 2).saturating_sub(1).min(buffer.len());
    String::from_utf16(&buffer[..length]).ok()
}

/// A number (`REG_DWORD`) of `HKLM\<path>` in the 64-bit view of the registry.
#[cfg(windows)]
pub fn registry_number(path: &str, name: &str) -> Option<u32> {
    let mut value = 0u32;
    let mut size = 4u32;
    // SAFETY: `value` holds the 4 bytes of a REG_DWORD and lives for the call.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(path),
            &HSTRING::from(name),
            RRF_RT_REG_DWORD | RRF_SUBKEY_WOW6464KEY,
            None,
            Some((&raw mut value).cast()),
            Some(&raw mut size),
        )
    };
    (status == ERROR_SUCCESS).then_some(value)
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
