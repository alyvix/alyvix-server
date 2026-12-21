// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Keyboard input for the RDP session, modelled on the Microsoft client (mstsc).
//!
//! `ironrdp-viewer` rebuilds Ctrl, Shift, Alt and Win from the winit modifier
//! state and always sends the left keys. On Windows that state also hides AltGr.
//! This module takes over every keyboard event and sends the real scancodes.

mod forwarder;
mod hook;
mod scancode;
mod system;

use std::sync::{Arc, Mutex, PoisonError};

use ironrdp::client::rdp::RdpInputSender;
use tracing::warn;
use winit::event::{KeyEvent, WindowEvent};
use winit::platform::scancode::PhysicalKeyExtScancode as _;

use forwarder::KeyboardForwarder;
use hook::KeyboardHook;
pub(crate) use system::keyboard_info;

/// Where Windows key combinations (Alt+Tab, Win, Ctrl+Esc...) go.
/// Same values as `keyboardhook` in a `.rdp` file, without the full-screen mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyboardHookMode {
    /// `0`: they stay with the local desktop.
    Local,
    /// `1`: they go to the server while the window has the focus.
    Remote,
}

impl KeyboardHookMode {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "0" => Some(Self::Local),
            "1" => Some(Self::Remote),
            _ => None,
        }
    }
}

pub(crate) struct Keyboard {
    forwarder: Arc<Mutex<KeyboardForwarder>>,
    hook: Option<KeyboardHook>,
}

impl Keyboard {
    pub(crate) fn new(input: RdpInputSender, mode: KeyboardHookMode) -> Self {
        let forwarder = Arc::new(Mutex::new(KeyboardForwarder::new(input)));
        let hook = match mode {
            KeyboardHookMode::Local => None,
            KeyboardHookMode::Remote => match KeyboardHook::install(Arc::clone(&forwarder)) {
                Ok(hook) => Some(hook),
                Err(error) => {
                    warn!(error = format!("{error:#}"), "Windows key combinations stay local");
                    None
                }
            },
        };
        Self { forwarder, hook }
    }

    /// Returns `false` for the events that must not reach the viewer.
    pub(crate) fn window_event(&self, event: &WindowEvent) -> bool {
        match event {
            // The hook swallows the keys it sends, so a key reaching the window was not
            // sent yet. Synthetic events replay the key state at focus changes, which the
            // forwarder already handles.
            WindowEvent::KeyboardInput {
                event, is_synthetic, ..
            } => {
                if !is_synthetic {
                    self.window_key(event);
                }
                false
            }
            WindowEvent::ModifiersChanged(_) => false,
            WindowEvent::Focused(true) => {
                self.with_forwarder(|forwarder| forwarder.focus_gained(system::lock_state()));
                true
            }
            WindowEvent::Focused(false) => {
                self.focus_lost();
                true
            }
            _ => true,
        }
    }

    /// The window lost the focus, or is gone: the hook lets every key through again.
    pub(crate) fn focus_lost(&self) {
        self.with_forwarder(KeyboardForwarder::focus_lost);
    }

    pub(crate) fn session_connected(&self) {
        self.with_forwarder(|forwarder| forwarder.synchronize(system::lock_state()));
    }

    fn window_key(&self, event: &KeyEvent) {
        let pressed = event.state.is_pressed();
        let Some(native) = event.physical_key.to_scancode() else {
            // Text injected as Unicode has no physical key.
            if pressed && let Some(text) = event.text.as_deref() {
                self.with_forwarder(|forwarder| {
                    for code_unit in text.encode_utf16() {
                        forwarder.unicode(code_unit, true);
                        forwarder.unicode(code_unit, false);
                    }
                });
            }
            return;
        };
        // Windows keys that reach the window belong to the local desktop, as in the Microsoft client.
        if scancode::is_windows_key(native) {
            return;
        }
        self.with_forwarder(|forwarder| {
            if self.hook.is_some() && forwarder.take_passed_through(native, pressed) {
                return;
            }
            forwarder.key(native, pressed);
        });
    }

    fn with_forwarder(&self, action: impl FnOnce(&mut KeyboardForwarder)) {
        let mut forwarder = self.forwarder.lock().unwrap_or_else(PoisonError::into_inner);
        action(&mut forwarder);
    }
}
