// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Conversion from Windows scancodes to the PC/AT set-1 scancodes used by RDP.

/// One key as RDP sees it: a set-1 code plus the `E0` prefix flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RdpKey {
    pub(crate) code: u8,
    pub(crate) extended: bool,
}

impl RdpKey {
    const fn base(code: u8) -> Self {
        Self { code, extended: false }
    }

    const fn extended(code: u8) -> Self {
        Self { code, extended: true }
    }
}

pub(crate) const ESCAPE: RdpKey = RdpKey::base(0x01);
pub(crate) const TAB: RdpKey = RdpKey::base(0x0F);
pub(crate) const LEFT_CTRL: RdpKey = RdpKey::base(0x1D);
pub(crate) const RIGHT_CTRL: RdpKey = RdpKey::extended(0x1D);
pub(crate) const LEFT_SHIFT: RdpKey = RdpKey::base(0x2A);
pub(crate) const RIGHT_SHIFT: RdpKey = RdpKey::base(0x36);
pub(crate) const LEFT_ALT: RdpKey = RdpKey::base(0x38);
pub(crate) const RIGHT_ALT: RdpKey = RdpKey::extended(0x38);
pub(crate) const PAGE_UP: RdpKey = RdpKey::extended(0x49);
pub(crate) const END: RdpKey = RdpKey::extended(0x4F);
pub(crate) const PAGE_DOWN: RdpKey = RdpKey::extended(0x51);
pub(crate) const INSERT: RdpKey = RdpKey::extended(0x52);
pub(crate) const DELETE: RdpKey = RdpKey::extended(0x53);

/// Set-1 codes of the Pause sequence `E1 1D 45`.
pub(crate) const PAUSE_PREFIX_CODE: u8 = 0x1D;
pub(crate) const PAUSE_CODE: u8 = 0x45;

const NATIVE_PAUSE: u32 = 0x0045;
const NATIVE_PAUSE_FROM_VIRTUAL_KEY: u32 = 0xE11D;
const NATIVE_NUM_LOCK: u32 = 0xE045;
const NATIVE_CAPS_LOCK: u32 = 0x003A;
const NATIVE_SCROLL_LOCK: u32 = 0x0046;
const NATIVE_RIGHT_SHIFT: u32 = 0xE036;
const NATIVE_LEFT_WIN: u32 = 0xE05B;
const NATIVE_RIGHT_WIN: u32 = 0xE05C;

/// What a Windows key becomes on the RDP side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MappedKey {
    Key(RdpKey),
    /// Pause has its own four-event sequence in [MS-RDPBCGR] 2.2.8.1.2.2.1.
    Pause,
}

/// `native` follows the Windows convention: the low byte is the set-1 code and
/// `0xE0` in the high byte marks an extended key. Low-level keyboard hooks and
/// winit's `to_scancode` both report keys this way.
pub(crate) fn from_native(native: u32) -> Option<MappedKey> {
    match native {
        NATIVE_PAUSE | NATIVE_PAUSE_FROM_VIRTUAL_KEY => return Some(MappedKey::Pause),
        // Windows reports these two keys as extended, RDP expects the plain code.
        NATIVE_NUM_LOCK => return Some(MappedKey::Key(RdpKey::base(0x45))),
        NATIVE_RIGHT_SHIFT => return Some(MappedKey::Key(RIGHT_SHIFT)),
        _ => {}
    }

    let code = u8::try_from(native & 0xFF).ok().filter(|code| *code != 0)?;
    match native >> 8 {
        0x00 => Some(MappedKey::Key(RdpKey::base(code))),
        0xE0 => Some(MappedKey::Key(RdpKey::extended(code))),
        _ => None,
    }
}

pub(crate) fn is_windows_key(native: u32) -> bool {
    matches!(native, NATIVE_LEFT_WIN | NATIVE_RIGHT_WIN)
}

pub(crate) fn is_lock_key(native: u32) -> bool {
    matches!(native, NATIVE_CAPS_LOCK | NATIVE_NUM_LOCK | NATIVE_SCROLL_LOCK)
}

#[cfg(test)]
mod tests {
    use super::{from_native, MappedKey, RdpKey, RIGHT_ALT, RIGHT_SHIFT};

    #[test]
    fn plain_and_extended_keys() {
        assert_eq!(from_native(0x1E), Some(MappedKey::Key(RdpKey::base(0x1E))));
        assert_eq!(from_native(0xE038), Some(MappedKey::Key(RIGHT_ALT)));
    }

    #[test]
    fn keys_that_windows_reports_differently() {
        assert_eq!(from_native(0xE045), Some(MappedKey::Key(RdpKey::base(0x45))));
        assert_eq!(from_native(0xE036), Some(MappedKey::Key(RIGHT_SHIFT)));
        assert_eq!(from_native(0x0045), Some(MappedKey::Pause));
        assert_eq!(from_native(0xE11D), Some(MappedKey::Pause));
    }

    #[test]
    fn unknown_keys() {
        assert_eq!(from_native(0), None);
        assert_eq!(from_native(0xE100), None);
        assert_eq!(from_native(0xE11E), None);
    }
}
