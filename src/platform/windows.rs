// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::ffi::{CStr, CString};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::Networking::WinSock::{
    ADDRESS_FAMILY, ADDRINFOA, AF_INET, AF_INET6, AF_UNSPEC, HOSTENT, SOCKADDR, SOCKADDR_IN,
    SOCKADDR_IN6, WSADATA, WSAStartup, freeaddrinfo, getaddrinfo, gethostbyaddr, gethostname,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_EXPAND_SZ,
    RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW,
};
use windows::Win32::UI::Shell::{FOLDERID_ProgramData, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::{HSTRING, PCSTR, PCWSTR, w};

use super::Paths;

/// `%ALLUSERSPROFILE%`, or the ProgramData known folder when the variable is not set.
pub fn program_data() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("ALLUSERSPROFILE").filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    // SAFETY: the returned buffer is owned by us and released with CoTaskMemFree.
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_ProgramData, KF_FLAG_DEFAULT, None)
            .context("ALLUSERSPROFILE is not set and ProgramData could not be resolved")?;
        let value = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        Ok(PathBuf::from(
            value.context("ProgramData path is not valid UTF-16")?,
        ))
    }
}

/// The hex string stored in `HKLM\Software\Alyvix\server_id` by the installer.
pub fn read_server_id(_paths: &Paths) -> Result<String> {
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
    let mut size = 0u32;
    // SAFETY: first call only queries the size of the value.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"Software\Alyvix"),
            w!("server_id"),
            flags,
            None,
            None,
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS {
        bail!(
            "cannot read HKLM\\Software\\Alyvix\\server_id (Win32 error {})",
            status.0
        );
    }

    let mut buffer = vec![0u16; (size as usize / 2).max(1)];
    // SAFETY: the buffer is large enough for `size` bytes, as returned by the first call.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"Software\Alyvix"),
            w!("server_id"),
            flags,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS {
        bail!(
            "cannot read HKLM\\Software\\Alyvix\\server_id (Win32 error {})",
            status.0
        );
    }

    let wchar_len = (size as usize / 2).saturating_sub(1);
    String::from_utf16(&buffer[..wchar_len.min(buffer.len())])
        .context("server_id is not valid UTF-16")
}

/// Write `HKLM\Software\Alyvix\server_id`, creating the key when needed.
pub fn write_server_id(id: &str) -> Result<()> {
    let path = r"Software\Alyvix";
    create_key(path)?.set_text(path, "server_id", id)
}

/// The key under which the orchestrator leaves, for the Windows installer, the values of the
/// configuration that are not secret.
const INSTALLER_KEY: &str = r"SOFTWARE\Alyvix\Server\Setup";

/// Replace the values under `HKLM\SOFTWARE\Alyvix\Server\Setup`: one text value per name.
pub fn write_installer_values(values: &[(&str, String)]) -> Result<()> {
    let key = create_key(INSTALLER_KEY)?;
    for (name, value) in values {
        key.set_text(INSTALLER_KEY, name, value)?;
    }
    Ok(())
}

/// The mark that the orchestrator has closed the data folders once (see
/// `orchestrator::permissions::refuse_foreign_items`). Only an administrator can write under
/// `HKLM\SOFTWARE`, and who wipes a machine deletes this key with the data folder. The mark
/// is the identifier of this installation of Windows: a copy of the registry that is restored
/// on another machine counts for nothing there, and the folders are read whole again.
const SERVER_KEY: &str = r"SOFTWARE\Alyvix\Server";
const CLOSED_VALUE: &str = "DataFolderClosed";

fn machine_id() -> Option<String> {
    super::detect::registry_text(r"SOFTWARE\Microsoft\Cryptography", "MachineGuid")
}

/// Whether the orchestrator has closed the data folders once and given what they hold to the
/// Administrators.
pub fn data_folder_closed() -> bool {
    machine_id().is_some_and(|machine| super::detect::registry_text(SERVER_KEY, CLOSED_VALUE).is_some_and(|value| value == machine))
}

/// Leaves the mark of [`data_folder_closed`].
pub fn mark_data_folder_closed() -> Result<()> {
    let machine = machine_id().context("the identifier of this machine (MachineGuid) cannot be read from the registry")?;
    create_key(SERVER_KEY)?.set_text(SERVER_KEY, CLOSED_VALUE, &machine)
}

/// A key of `HKLM` opened by this module, closed when dropped.
struct OpenKey(HKEY);

impl Drop for OpenKey {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by this module and is closed once.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

impl OpenKey {
    /// `path` only names the key in the error.
    fn set_text(&self, path: &str, name: &str, value: &str) -> Result<()> {
        let bytes: Vec<u8> = value.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect();
        // SAFETY: the key is open; the name and the data outlive the call.
        let status = unsafe { RegSetValueExW(self.0, &HSTRING::from(name), None, REG_SZ, Some(&bytes)) };
        if status != ERROR_SUCCESS {
            bail!("cannot write HKLM\\{path}\\{name} (Win32 error {})", status.0);
        }
        Ok(())
    }
}

/// Open `HKLM\<path>` to write values, creating it when needed.
fn create_key(path: &str) -> Result<OpenKey> {
    let mut key = HKEY::default();
    // SAFETY: plain registry call; the handle is owned by the returned value.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(path),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE | KEY_WOW64_64KEY,
            None,
            &raw mut key,
            None,
        )
    };
    if status != ERROR_SUCCESS {
        bail!("cannot create HKLM\\{path} (Win32 error {})", status.0);
    }
    Ok(OpenKey(key))
}

/// `socket.gethostname()`.
pub fn hostname() -> Result<String> {
    // SAFETY: WinSock calls with a buffer owned by this function.
    unsafe {
        let mut wsa = WSADATA::default();
        let startup = WSAStartup(0x0202, &mut wsa);
        if startup != 0 {
            bail!("WSAStartup failed ({startup})");
        }
        let mut name_buf = [0u8; 256];
        if gethostname(&mut name_buf) != 0 {
            bail!("gethostname failed");
        }
        Ok(CStr::from_ptr(name_buf.as_ptr().cast())
            .to_string_lossy()
            .into_owned())
    }
}

/// Same name `socket.getfqdn()` returns: hostname, then the first reverse-lookup
/// name (official name, then aliases) that contains a dot.
pub fn fqdn() -> Result<String> {
    let hostname = hostname()?;
    // SAFETY: WinSock calls with buffers owned by this function (WinSock is initialised by
    // `hostname`); the address list returned by getaddrinfo is released before returning and the
    // HOSTENT is only read.
    unsafe {
        let Ok(node) = CString::new(hostname.clone()) else {
            return Ok(hostname);
        };
        let hints = ADDRINFOA {
            ai_family: AF_UNSPEC.0 as i32,
            ..Default::default()
        };
        let mut resolved = std::ptr::null_mut();
        if getaddrinfo(
            PCSTR(node.as_ptr().cast()),
            PCSTR::null(),
            Some(&hints),
            &mut resolved,
        ) != 0
            || resolved.is_null()
        {
            return Ok(hostname);
        }

        let address = &*resolved;
        let family = (*address.ai_addr).sa_family;
        let addr_bytes = sockaddr_bytes(address.ai_addr, family);
        freeaddrinfo(Some(resolved.cast()));
        let Some(addr_bytes) = addr_bytes else {
            return Ok(hostname);
        };
        let hostent = gethostbyaddr(&addr_bytes, family.0 as i32);
        if hostent.is_null() {
            return Ok(hostname);
        }
        Ok(fqdn_from_hostent(&*hostent))
    }
}

/// # Safety
/// `addr` must point to a valid socket address of the given family.
unsafe fn sockaddr_bytes(addr: *const SOCKADDR, family: ADDRESS_FAMILY) -> Option<Vec<u8>> {
    // SAFETY: guaranteed by the caller.
    unsafe {
        if family == AF_INET {
            let sin = &*addr.cast::<SOCKADDR_IN>();
            let bytes =
                std::slice::from_raw_parts(std::ptr::addr_of!(sin.sin_addr).cast::<u8>(), 4);
            Some(bytes.to_vec())
        } else if family == AF_INET6 {
            let sin6 = &*addr.cast::<SOCKADDR_IN6>();
            let bytes =
                std::slice::from_raw_parts(std::ptr::addr_of!(sin6.sin6_addr).cast::<u8>(), 16);
            Some(bytes.to_vec())
        } else {
            None
        }
    }
}

/// # Safety
/// `hostent` must be a valid structure returned by `gethostbyaddr`.
unsafe fn fqdn_from_hostent(hostent: &HOSTENT) -> String {
    // SAFETY: guaranteed by the caller; the alias list is NULL terminated.
    unsafe {
        let official = hostent.h_name.to_string().unwrap_or_default();
        let mut names = vec![official.clone()];
        let mut alias = hostent.h_aliases;
        if !alias.is_null() {
            while !(*alias).is_null() {
                names.push(CStr::from_ptr(*alias).to_string_lossy().into_owned());
                alias = alias.add(1);
            }
        }
        names
            .into_iter()
            .find(|name| name.contains('.'))
            .unwrap_or(official)
    }
}
