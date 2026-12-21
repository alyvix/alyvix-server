// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Low-level keyboard hook, used like the Microsoft client to send Windows key
//! combinations (Alt+Tab, Win, Ctrl+Esc...) to the server instead of the local desktop.
//!
//! The hook runs on its own thread. Windows waits for the hook on every key press
//! and silently removes a hook that does not answer in time, so it must never
//! share a thread with drawing or other slow work.

use std::cell::RefCell;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::Context as _;
use tracing::{info, warn};
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{MapVirtualKeyW, MAPVK_VK_TO_VSC_EX, VK_PACKET};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, PeekMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx,
    KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_UP, MSG, PM_NOREMOVE, WH_KEYBOARD_LL, WM_QUIT,
};

use super::forwarder::KeyboardForwarder;
use super::{scancode, system};

/// AltGr makes Windows generate a fake left Ctrl, marked with this bit in the scancode.
const FAKE_CTRL_SCANCODE_BIT: u32 = 0x200;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

thread_local! {
    /// Windows calls the hook procedure on the thread that installed the hook.
    static TARGET: RefCell<Option<Arc<Mutex<KeyboardForwarder>>>> = const { RefCell::new(None) };
}

pub(crate) struct KeyboardHook {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl KeyboardHook {
    pub(crate) fn install(target: Arc<Mutex<KeyboardForwarder>>) -> anyhow::Result<Self> {
        let (ready_sender, ready_receiver) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("keyboard-hook".to_owned())
            .spawn(move || run_hook_thread(target, &ready_sender))
            .context("start the keyboard hook thread")?;

        match ready_receiver.recv_timeout(STARTUP_TIMEOUT) {
            Ok(Ok(thread_id)) => {
                info!("keyboard hook active");
                Ok(Self {
                    thread_id,
                    thread: Some(thread),
                })
            }
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error).context("install the keyboard hook")
            }
            Err(_) => anyhow::bail!("the keyboard hook thread did not answer"),
        }
    }
}

impl Drop for KeyboardHook {
    fn drop(&mut self) {
        // SAFETY: a message for a thread id; for a thread that is gone the call only fails.
        if let Err(error) = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) } {
            warn!(%error, "cannot stop the keyboard hook thread");
            return;
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_hook_thread(target: Arc<Mutex<KeyboardForwarder>>, ready: &mpsc::Sender<windows::core::Result<u32>>) {
    TARGET.with(|slot| *slot.borrow_mut() = Some(target));

    // Creates the message queue, so the stop request can be posted from now on.
    let mut message = MSG::default();
    // SAFETY: `message` is a valid `MSG` that outlives the call.
    let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };

    // SAFETY: the module is this program, which stays loaded as long as the hook, and the
    // procedure is one of its functions with the signature that Windows asks for.
    let installed = unsafe { GetModuleHandleW(None) }.and_then(|module| unsafe {
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_procedure), Some(HINSTANCE(module.0)), 0)
    });
    let handle = match installed {
        Ok(handle) => handle,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    // SAFETY: the call takes nothing and cannot fail.
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));

    // The hook procedure runs while this thread waits for messages.
    // `GetMessageW` returns 0 for `WM_QUIT` and -1 on error.
    // SAFETY: `message` is a valid `MSG` that outlives every call.
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {}

    // SAFETY: the handle came from `SetWindowsHookExW` on this thread and is removed once.
    if let Err(error) = unsafe { UnhookWindowsHookEx(handle) } {
        warn!(%error, "cannot remove the keyboard hook");
    }
    TARGET.with(|slot| *slot.borrow_mut() = None);
}

unsafe extern "system" fn hook_procedure(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // A negative code means the event must go straight to the next hook.
    if code >= 0 {
        // SAFETY: for a code that is not negative, Windows passes a pointer to a
        // `KBDLLHOOKSTRUCT` that is valid until this procedure returns.
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if handle_key(info) {
            return LRESULT(1);
        }
    }
    // SAFETY: the arguments go on as Windows gave them.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Returns `true` when the key must not reach the local desktop.
fn handle_key(info: &KBDLLHOOKSTRUCT) -> bool {
    TARGET.with(|slot| {
        let Ok(slot) = slot.try_borrow() else {
            return false;
        };
        let Some(target) = slot.as_ref() else {
            return false;
        };
        let mut forwarder = target.lock().unwrap_or_else(PoisonError::into_inner);

        // Keys the hook lets through still reach the window, which forwards them itself.
        // Nothing about a key is written to the log: the hook sees the keys of every program.
        if !forwarder.is_focused() || !system::foreground_window_is_ours() {
            return false;
        }

        let pressed = (info.flags & LLKHF_UP).0 == 0;
        if info.vkCode == u32::from(VK_PACKET.0) {
            if let Ok(code_unit) = u16::try_from(info.scanCode) {
                forwarder.unicode(code_unit, pressed);
            }
            return true;
        }
        if info.scanCode & FAKE_CTRL_SCANCODE_BIT != 0 {
            return true;
        }

        let native = native_scancode(info);
        // A key that went down before the window had the focus went down on the local desktop,
        // which must see its release too: swallowed here, the key would stay down there.
        if !pressed && !forwarder.is_held(native) {
            return false;
        }
        forwarder.key(native, pressed);
        if scancode::is_lock_key(native) {
            // Lock keys also reach the local desktop, so the local state and LEDs stay in step.
            forwarder.note_passed_through(native, pressed);
            return false;
        }
        true
    })
}

fn native_scancode(info: &KBDLLHOOKSTRUCT) -> u32 {
    if info.scanCode == 0 {
        // Keys injected by virtual-key code only carry no scancode.
        // SAFETY: the call takes two numbers and gives back one.
        return unsafe { MapVirtualKeyW(info.vkCode, MAPVK_VK_TO_VSC_EX) };
    }
    let prefix = if (info.flags & LLKHF_EXTENDED).0 != 0 { 0xE000 } else { 0 };
    info.scanCode | prefix
}
