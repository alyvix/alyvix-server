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
    HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_EXPAND_SZ,
    RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW,
};
use windows::Win32::UI::Shell::{FOLDERID_ProgramData, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::{PCSTR, PCWSTR, w};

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
    let mut key = HKEY::default();
    // SAFETY: plain registry call; the key handle is closed below on every path.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            w!(r"Software\Alyvix"),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &raw mut key,
            None,
        )
    };
    if status != ERROR_SUCCESS {
        bail!("cannot create HKLM\\Software\\Alyvix (Win32 error {})", status.0);
    }
    let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes: Vec<u8> = wide.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    // SAFETY: `key` is the open handle created above; the data buffer outlives the call.
    let status = unsafe { RegSetValueExW(key, w!("server_id"), None, REG_SZ, Some(&bytes)) };
    // SAFETY: `key` is open and not used after this call.
    let _ = unsafe { RegCloseKey(key) };
    if status != ERROR_SUCCESS {
        bail!("cannot write HKLM\\Software\\Alyvix\\server_id (Win32 error {})", status.0);
    }
    Ok(())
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
