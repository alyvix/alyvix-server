// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Windows desktop sessions through the WTS API.

use std::ffi::c_void;

use anyhow::{Context, Result, bail};
use windows::Win32::System::RemoteDesktop::{
    WTS_CONNECTSTATE_CLASS, WTS_INFO_CLASS, WTS_SESSION_INFOW, WTSActive,
    WTSDisconnected, WTSDomainName, WTSEnumerateSessionsW, WTSFreeMemory, WTSLogoffSession,
    WTSQuerySessionInformationW, WTSUserName,
};
use windows::core::PWSTR;

use super::{OsSession, SessionState};

/// Memory returned by a WTS function, released with `WTSFreeMemory` on drop.
struct WtsMemory(*mut c_void);

impl Drop for WtsMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer was returned by a WTS function and is released only here.
            unsafe { WTSFreeMemory(self.0) };
        }
    }
}

fn query_string(session_id: u32, info_class: WTS_INFO_CLASS) -> Option<String> {
    let mut buffer = PWSTR::null();
    let mut bytes: u32 = 0;
    // SAFETY: on success WTS allocates `buffer`, owned by the guard below.
    let result = unsafe {
        WTSQuerySessionInformationW(
            None,
            session_id,
            info_class,
            &raw mut buffer,
            &raw mut bytes,
        )
    };
    let memory = WtsMemory(buffer.0.cast());
    if result.is_err() || memory.0.is_null() {
        return None;
    }
    // The byte count includes the UTF-16 terminator.
    let len = (bytes as usize / 2).saturating_sub(1);
    // SAFETY: WTS returned `bytes` bytes of UTF-16 at `buffer`, alive until `memory` drops.
    let units = unsafe { std::slice::from_raw_parts(buffer.0, len) };
    let value = String::from_utf16_lossy(units);
    drop(memory);
    (!value.is_empty()).then_some(value)
}

fn state(state: WTS_CONNECTSTATE_CLASS) -> SessionState {
    if state == WTSActive {
        SessionState::Active
    } else if state == WTSDisconnected {
        SessionState::Disconnected
    } else {
        SessionState::Other
    }
}

/// The sessions of the local machine that have a user.
pub fn list_sessions() -> Result<Vec<OsSession>> {
    let mut info: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
    let mut count: u32 = 0;
    // SAFETY: on success WTS allocates `info`, owned by the guard below.
    unsafe { WTSEnumerateSessionsW(None, 0, 1, &raw mut info, &raw mut count) }
        .context("WTSEnumerateSessionsW failed")?;
    let memory = WtsMemory(info.cast());
    if memory.0.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: WTS returned `count` entries at `info`, alive until `memory` drops.
    let entries = unsafe { std::slice::from_raw_parts(info, count as usize) };
    let sessions = entries
        .iter()
        .filter_map(|entry| {
            let username = query_string(entry.SessionId, WTSUserName)?;
            Some(OsSession {
                id: entry.SessionId,
                domain: query_string(entry.SessionId, WTSDomainName).unwrap_or_default(),
                username,
                state: state(entry.State),
            })
        })
        .collect();
    drop(memory);
    Ok(sessions)
}

/// Log off a session and wait until Windows has finished.
pub fn logoff(session_id: u32) -> Result<()> {
    // Session 0 hosts the services, this one included.
    if session_id == 0 {
        bail!("session 0 is never logged off");
    }
    // SAFETY: plain call with a session id; `bWait` makes it return after the logoff.
    unsafe { WTSLogoffSession(None, session_id, true) }
        .with_context(|| format!("logoff of session {session_id} failed"))
}
