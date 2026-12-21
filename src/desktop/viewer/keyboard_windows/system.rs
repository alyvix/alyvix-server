// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Local keyboard information read from Windows.

use ironrdp::pdu::input::fast_path::SynchronizeFlags;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, GetKeyboardLayoutNameW, GetKeyboardType, VIRTUAL_KEY, VK_CAPITAL, VK_KANA, VK_NUMLOCK, VK_SCROLL,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

/// Keyboard fields of the GCC Client Core Data, filled like the Microsoft client does.
#[derive(Clone, Copy, Debug)]
pub(crate) struct KeyboardInfo {
    /// Keyboard layout identifier (KLID), for example `0x040C` for French.
    pub(crate) layout: u32,
    pub(crate) kind: u32,
    pub(crate) subtype: u32,
    pub(crate) function_keys: u32,
}

pub(crate) fn keyboard_info() -> Option<KeyboardInfo> {
    // SAFETY: the buffer has the nine units (`KL_NAMELENGTH`) that the call writes at most.
    let mut name = [0u16; 9];
    unsafe { GetKeyboardLayoutNameW(&mut name) }.ok()?;
    let length = name.iter().position(|unit| *unit == 0).unwrap_or(name.len());
    let layout = u32::from_str_radix(&String::from_utf16(&name[..length]).ok()?, 16).ok()?;

    // SAFETY: the call takes a number and gives back one.
    let read = |flag: i32| u32::try_from(unsafe { GetKeyboardType(flag) }).ok();
    Some(KeyboardInfo {
        layout,
        kind: read(0).filter(|kind| *kind != 0)?,
        subtype: read(1)?,
        function_keys: read(2)?,
    })
}

pub(crate) fn lock_state() -> SynchronizeFlags {
    // SAFETY: the call takes a number and gives back one.
    let toggled = |key: VIRTUAL_KEY| unsafe { GetKeyState(i32::from(key.0)) } & 1 != 0;
    let mut flags = SynchronizeFlags::empty();
    flags.set(SynchronizeFlags::CAPS_LOCK, toggled(VK_CAPITAL));
    flags.set(SynchronizeFlags::NUM_LOCK, toggled(VK_NUMLOCK));
    flags.set(SynchronizeFlags::SCROLL_LOCK, toggled(VK_SCROLL));
    flags.set(SynchronizeFlags::KANA_LOCK, toggled(VK_KANA));
    flags
}

/// The low-level hook sees keys for every window, so it acts only when one of ours is in front.
pub(crate) fn foreground_window_is_ours() -> bool {
    // SAFETY: the call takes nothing; a window that is gone a moment later only makes the next
    // call write no process id.
    let window = unsafe { GetForegroundWindow() };
    if window.is_invalid() {
        return false;
    }
    let mut process_id = 0u32;
    // SAFETY: `process_id` is a valid place for the one number that the call writes.
    unsafe { GetWindowThreadProcessId(window, Some(&mut process_id)) };
    // SAFETY: the call takes nothing and cannot fail.
    process_id == unsafe { GetCurrentProcessId() }
}
