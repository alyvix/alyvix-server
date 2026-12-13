// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The installation that a custom action is called for: its properties, its log, its messages.

use windows::Win32::Foundation::ERROR_MORE_DATA;
use windows::Win32::System::ApplicationInstallationAndServicing::{
    INSTALLMESSAGE, INSTALLMESSAGE_ERROR, INSTALLMESSAGE_INFO, INSTALLMESSAGE_WARNING, MSIHANDLE, MSIRUNMODE_ROLLBACK,
    MsiCloseHandle, MsiCreateRecord, MsiGetMode, MsiGetPropertyW, MsiProcessMessage, MsiRecordSetStringW, MsiSetPropertyW,
};
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_ICONWARNING, MB_OK};
use windows::core::{HSTRING, PWSTR};

/// The property that holds what an action of the second, elevated part of an installation was
/// given by the first part: such an action can read no other property.
pub const ACTION_DATA: &str = "CustomActionData";

pub struct Session(pub MSIHANDLE);

impl Session {
    /// The value of a property; empty when it is not set.
    pub fn property(&self, name: &str) -> String {
        let name = HSTRING::from(name);
        let mut none = [0u16; 1];
        let mut length = 0u32;
        // SAFETY: a buffer said to be empty: the call only says how long the value is.
        let status = unsafe { MsiGetPropertyW(self.0, &name, Some(PWSTR(none.as_mut_ptr())), Some(&raw mut length)) };
        if status != ERROR_MORE_DATA.0 {
            return String::new();
        }
        // The length comes without the NUL at the end.
        length += 1;
        let mut value = vec![0u16; length as usize];
        // SAFETY: the buffer is `length` characters long and lives for the call.
        let status = unsafe { MsiGetPropertyW(self.0, &name, Some(PWSTR(value.as_mut_ptr())), Some(&raw mut length)) };
        if status != 0 {
            return String::new();
        }
        String::from_utf16_lossy(&value[..length as usize])
    }

    /// An empty value removes the property.
    pub fn set_property(&self, name: &str, value: &str) {
        // SAFETY: both strings live for the call.
        unsafe { MsiSetPropertyW(self.0, &HSTRING::from(name), &HSTRING::from(value)) };
    }

    /// True while an installation that failed or was cancelled is being undone.
    pub fn undoing(&self) -> bool {
        // SAFETY: plain call on the handle of the installation.
        unsafe { MsiGetMode(self.0, MSIRUNMODE_ROLLBACK) }.as_bool()
    }

    /// A line in the log of the installation.
    pub fn log(&self, text: &str) {
        self.message(INSTALLMESSAGE_INFO, text);
    }

    /// A message that the administrator must see and that does not stop the installation.
    /// Without windows it goes to the log only.
    pub fn warn(&self, text: &str) {
        self.message(INSTALLMESSAGE(INSTALLMESSAGE_WARNING.0 | (MB_OK | MB_ICONWARNING).0 as i32), text);
    }

    /// The message of an installation that cannot go on.
    pub fn fail(&self, text: &str) {
        self.message(INSTALLMESSAGE(INSTALLMESSAGE_ERROR.0 | (MB_OK | MB_ICONERROR).0 as i32), text);
    }

    fn message(&self, kind: INSTALLMESSAGE, text: &str) {
        // SAFETY: a record made here and closed here; the string lives for the calls.
        unsafe {
            let record = MsiCreateRecord(0);
            MsiRecordSetStringW(record, 0, &HSTRING::from(literal(text)));
            MsiProcessMessage(self.0, kind, record);
            MsiCloseHandle(record);
        }
    }
}

/// `text` as a template that shows it as it is: in a template square brackets name a field.
fn literal(text: &str) -> String {
    let mut template = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '[' => template.push_str(r"[\[]"),
            ']' => template.push_str(r"[\]]"),
            other => template.push(other),
        }
    }
    template
}

#[cfg(test)]
mod tests {
    use super::literal;

    #[test]
    fn square_brackets_are_shown_as_they_are() {
        assert_eq!(literal("the folder [x] of C:\\a"), r"the folder [\[]x[\]] of C:\a");
    }
}
