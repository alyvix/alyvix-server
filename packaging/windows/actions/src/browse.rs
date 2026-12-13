// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The window of Windows that chooses a folder or a file, for the Browse buttons of the pages:
//! Windows Installer has a window of its own only for the folders it installs to.

use std::path::Path;

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName,
    SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows::core::HSTRING;

/// What the administrator chose, or `None` when the window was closed without a choice.
/// `current` is where the window opens: the folder itself, or the folder of the file.
pub fn choose(folder: bool, current: &str) -> Option<String> {
    // The page whose button was pressed: the window stays in front of it.
    // SAFETY: plain call.
    let owner = unsafe { GetForegroundWindow() }.0 as isize;
    let current = current.to_owned();
    // A thread of its own: the window needs a kind of thread that the caller may not be.
    std::thread::spawn(move || {
        // SAFETY: paired with CoUninitialize below, on this thread.
        if unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_err() {
            return None;
        }
        let chosen = show(folder, &current, owner);
        // SAFETY: the pair of the call above; `show` has released what it made.
        unsafe { CoUninitialize() };
        chosen
    })
    .join()
    .ok()
    .flatten()
}

fn show(folder: bool, current: &str, owner: isize) -> Option<String> {
    let start = if folder { Some(Path::new(current)) } else { Path::new(current).parent() };
    // SAFETY: COM calls on objects made here, on a thread that has started COM; the string that
    // GetDisplayName gives is copied and freed once.
    unsafe {
        let window: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let mut options = window.GetOptions().ok()? | FOS_FORCEFILESYSTEM;
        if folder {
            options |= FOS_PICKFOLDERS;
        }
        window.SetOptions(options).ok()?;
        if let Some(start) = start
            && start.is_dir()
            && let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(start), None)
        {
            let _ = window.SetFolder(&item);
        }
        let owner = windows::Win32::Foundation::HWND(owner as *mut core::ffi::c_void);
        // An error is also the administrator who closes the window.
        window.Show(Some(owner)).ok()?;
        let name = window.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let chosen = name.to_string().ok();
        CoTaskMemFree(Some(name.0.cast()));
        chosen
    }
}
