// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The installation that a custom action is called for: its properties, its log, its messages.

use windows::Win32::Foundation::{CloseHandle, ERROR_MORE_DATA, HANDLE};
use windows::Win32::Security::{
    CreateWellKnownSid, EqualSid, GetTokenInformation, PSID, SECURITY_MAX_SID_SIZE, TOKEN_GROUPS, TOKEN_QUERY, TokenGroups,
    WinBuiltinAdministratorsSid,
};
use windows::Win32::System::ApplicationInstallationAndServicing::{
    INSTALLMESSAGE, INSTALLMESSAGE_ERROR, INSTALLMESSAGE_INFO, INSTALLMESSAGE_WARNING, MSIHANDLE, MSIRUNMODE_ROLLBACK,
    MsiCloseHandle, MsiCreateRecord, MsiGetMode, MsiGetPropertyW, MsiProcessMessage, MsiRecordSetStringW, MsiSetPropertyW,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken};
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

/// Whether the account that started the installer is one of the Administrators. An action of
/// the first part runs as that account, also when Windows Installer does the work with full
/// rights for a standard user (the repair of a product installed for the machine). The group is
/// looked for by name in the token, because before the consent of User Account Control an
/// administrator holds it "for refusals only". A token that cannot be read counts as no.
pub fn started_by_an_administrator() -> bool {
    let mut token = HANDLE::default();
    // SAFETY: the pseudo handles of this thread and process need no closing; the token that is
    // opened is closed below.
    let opened = unsafe {
        OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &raw mut token)
            .or_else(|_| OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token))
    };
    if opened.is_err() {
        return false;
    }
    let named = token_names_administrators(token);
    // SAFETY: opened above, closed once.
    let _ = unsafe { CloseHandle(token) };
    named
}

fn token_names_administrators(token: HANDLE) -> bool {
    let mut administrators = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut sid_length = SECURITY_MAX_SID_SIZE;
    let administrators_sid = PSID(administrators.as_mut_ptr().cast());
    // SAFETY: the buffer has the largest size a SID can have, and its length is passed.
    if unsafe { CreateWellKnownSid(WinBuiltinAdministratorsSid, None, Some(administrators_sid), &raw mut sid_length) }.is_err() {
        return false;
    }
    let mut needed = 0u32;
    // SAFETY: no buffer: the call only says how many bytes the groups take.
    let _ = unsafe { GetTokenInformation(token, TokenGroups, None, 0, &raw mut needed) };
    // Eight-byte items, so that the structure in the buffer is aligned.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    let length = (buffer.len() * 8) as u32;
    // SAFETY: the buffer is `length` bytes long and lives until the end of this function.
    if buffer.is_empty() || unsafe { GetTokenInformation(token, TokenGroups, Some(buffer.as_mut_ptr().cast()), length, &raw mut needed) }.is_err() {
        return false;
    }
    // SAFETY: the call filled the buffer with a TOKEN_GROUPS that holds `GroupCount` entries,
    // and their SIDs point into the same buffer.
    unsafe {
        let groups = &*buffer.as_ptr().cast::<TOKEN_GROUPS>();
        std::slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize)
            .iter()
            .any(|group| EqualSid(group.Sid, administrators_sid).is_ok())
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
    use windows::Win32::Security::{ImpersonateAnonymousToken, RevertToSelf};
    use windows::Win32::System::Threading::GetCurrentThread;

    use super::{literal, started_by_an_administrator};

    /// Needs an account of the Administrators, with or without the consent of User Account
    /// Control: the machines that build the installer and the ones of its developers have one.
    #[test]
    fn an_administrator_is_known_also_before_the_consent_and_nobody_is_not_one() {
        assert!(started_by_an_administrator(), "run the tests from an account of the Administrators");
        // SAFETY: this thread acts as the anonymous account until RevertToSelf, on every path.
        unsafe { ImpersonateAnonymousToken(GetCurrentThread()) }.unwrap();
        let anonymous = started_by_an_administrator();
        // SAFETY: undoes the call above.
        unsafe { RevertToSelf() }.unwrap();
        assert!(!anonymous);
    }

    #[test]
    fn square_brackets_are_shown_as_they_are() {
        assert_eq!(literal("the folder [x] of C:\\a"), r"the folder [\[]x[\]] of C:\a");
    }
}
