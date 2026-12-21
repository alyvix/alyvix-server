// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Keyboard input for the RDP session, modelled on the Microsoft client (mstsc).
//!
//! `ironrdp-viewer` never sends the physical Ctrl, Shift, Alt and Super keys: it rebuilds
//! them from winit's modifier state and always sends the left key. On X11 and Wayland
//! AltGr (ISO_Level3_Shift) is not part of that state, so the server got the character key
//! alone and a French or Swiss layout could not type `{`, `}`, `[`, `]`, `@`, `#`.
//! Here the modifier keys go out as their real set-1 scancodes, so the right Alt stays
//! `E0 38` and the server applies AltGr with its own layout. The mstsc shortcuts are
//! handled here too. All the other keys are still translated by the viewer, except in an
//! X session with `xfree86` keycodes (xrdp, for example): there winit names the keys as if
//! they were `evdev` codes and gets AltGr, the arrows and the other extended keys wrong
//! (AltGr comes out as Left), so every key is translated here from its X keycode.
//!
//! While the window has the focus, the keyboard is grabbed on X11, the counterpart of the
//! low-level hook of the Windows client: Alt+Tab, Super and the other desktop shortcuts
//! reach the window, and so the server, instead of the local window manager.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, c_ulong};
use std::ptr;

use ironrdp::client::rdp::{RdpInputEvent, RdpInputSender};
use ironrdp::pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags, SynchronizeFlags};
use tracing::{debug, info, warn};
use winit::event::WindowEvent;
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::platform::scancode::PhysicalKeyExtScancode as _;
use winit::raw_window_handle::RawDisplayHandle;
use x11_dl::xlib;

/// Set-1 scancode plus the `E0` flag.
type RdpKey = (u8, bool);

const ESCAPE: RdpKey = (0x01, false);
const TAB: RdpKey = (0x0F, false);
const LEFT_CTRL: RdpKey = (0x1D, false);
const RIGHT_CTRL: RdpKey = (0x1D, true);
const LEFT_SHIFT: RdpKey = (0x2A, false);
const RIGHT_SHIFT: RdpKey = (0x36, false);
const LEFT_ALT: RdpKey = (0x38, false);
const RIGHT_ALT: RdpKey = (0x38, true);
const DELETE: RdpKey = (0x53, true);
const END: RdpKey = (0x4F, true);
const PAGE_UP: RdpKey = (0x49, true);
const PAGE_DOWN: RdpKey = (0x51, true);
const INSERT: RdpKey = (0x52, true);
const LEFT_SUPER: RdpKey = (0x5B, true);
const RIGHT_SUPER: RdpKey = (0x5C, true);

/// What a physical key becomes on the RDP side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mapped {
    Key(RdpKey),
    /// Pause has its own four-event sequence in [MS-RDPBCGR] 2.2.8.1.2.2.1.
    Pause,
}

/// Where the desktop shortcuts (Alt+Tab, Super, Ctrl+Esc...) go.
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

/// A physical key that a built-in shortcut sends as another key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Remap {
    key: RdpKey,
    /// Shift is added for the duration of the key and was not held by the user.
    with_shift: bool,
}

pub(crate) struct Keyboard {
    input: RdpInputSender,
    mode: KeyboardHookMode,
    x11: Option<X11>,
    /// X window that has the focus, and whether the keyboard is grabbed on it.
    focused: Option<(u64, bool)>,
    /// The pointer is over the client area, not over the title bar or the borders.
    pointer_inside: bool,
    /// The X server uses `xfree86` keycodes: every key is translated here, not by the viewer.
    xfree86: bool,
    /// Keys sent as pressed, released again when the window loses the focus.
    held: HashSet<RdpKey>,
    /// Keys sent as another key by a shortcut, until they are released.
    remapped: HashMap<RdpKey, Remap>,
}

impl Keyboard {
    pub(crate) fn new(
        input: RdpInputSender,
        mode: KeyboardHookMode,
        display: Option<RawDisplayHandle>,
    ) -> Self {
        let x11 = display.and_then(X11::open);
        if mode == KeyboardHookMode::Remote && x11.is_none() {
            warn!("no X11 display: desktop key combinations stay local");
        }
        let keycodes = x11.as_ref().and_then(X11::keycodes_name);
        let xfree86 = keycodes
            .as_deref()
            .is_some_and(|name| name.starts_with("xfree86"));
        info!(
            keycodes = keycodes.as_deref().unwrap_or(""),
            xfree86, "X server keycode"
        );
        Self {
            input,
            mode,
            x11,
            xfree86,
            focused: None,
            pointer_inside: false,
            held: HashSet::new(),
            remapped: HashMap::new(),
        }
    }

    /// Returns `false` for the events that must not reach the viewer.
    pub(crate) fn window_event(&mut self, window: u64, event: &WindowEvent) -> bool {
        match event {
            WindowEvent::KeyboardInput { event, .. } => {
                // A grab refused at focus time (the window manager still had its own,
                // during Alt+Tab for example) is tried again on the next key.
                self.grab();
                self.key(event.physical_key, event.state.is_pressed())
            }
            // The physical keys replace the state the viewer would rebuild from this.
            WindowEvent::ModifiersChanged(_) => false,
            WindowEvent::Focused(true) => {
                self.focused = Some((window, false));
                self.grab();
                // Keys whose release found the queue full when the focus was lost.
                self.release_all();
                self.synchronize();
                true
            }
            // The window manager grabs the keyboard to move or resize a window and gives up
            // when it cannot, so the grab is held only while the pointer is over the client
            // area: the title bar and the borders belong to the window manager.
            WindowEvent::CursorEntered { .. } => {
                self.pointer_inside = true;
                self.grab();
                true
            }
            WindowEvent::CursorLeft { .. } => {
                self.pointer_inside = false;
                self.ungrab();
                true
            }
            WindowEvent::Focused(false) => {
                self.focus_lost();
                true
            }
            _ => true,
        }
    }

    /// The window lost the focus, or is gone: the keyboard goes back to the local desktop.
    pub(crate) fn focus_lost(&mut self) {
        self.ungrab();
        self.focused = None;
        self.release_all();
    }

    /// Sends the local lock state, then a Tab release so the server drops any Alt
    /// that was released while the window was in the background.
    pub(crate) fn synchronize(&self) {
        let mut events = Vec::new();
        if let Some(x11) = &self.x11 {
            events.push(FastPathInputEvent::SyncEvent(x11.lock_state()));
        }
        events.push(key_event(TAB, false));
        self.send(events);
    }

    fn grab(&mut self) {
        if self.mode != KeyboardHookMode::Remote || !self.pointer_inside {
            return;
        }
        let (Some((window, grabbed @ false)), Some(x11)) = (&mut self.focused, &self.x11) else {
            return;
        };
        *grabbed = x11.grab(*window);
        if *grabbed {
            debug!("keyboard grabbed: desktop key combinations go to the server");
        }
    }

    fn ungrab(&mut self) {
        if let (Some((_, grabbed @ true)), Some(x11)) = (&mut self.focused, &self.x11) {
            x11.ungrab();
            *grabbed = false;
            debug!("keyboard released to the desktop");
        }
    }

    /// Returns `false` when the key was handled here.
    fn key(&mut self, physical: PhysicalKey, pressed: bool) -> bool {
        let Some(mapped) = self.translate(physical) else {
            if self.xfree86 {
                debug!(?physical, "key without an RDP scancode: ignored");
            }
            return !self.xfree86;
        };
        let key = match mapped {
            Mapped::Pause => {
                if pressed {
                    self.send(pause_events());
                }
                return false;
            }
            Mapped::Key(key) => key,
        };
        // Super keys that are not captured belong to the local desktop, as in mstsc.
        if matches!(key, LEFT_SUPER | RIGHT_SUPER) && self.mode == KeyboardHookMode::Local {
            return false;
        }

        // Auto-repeat sends the remapped make code again, as the Microsoft client does.
        if let Some(remap) = self.remapped.get(&key).copied() {
            if pressed {
                self.send(vec![key_event(remap.key, true)]);
            } else if self.send(remap_release(remap)) {
                self.remapped.remove(&key);
            }
            return false;
        }
        if pressed && let Some(remap) = shortcut(&self.held, key) {
            let mut events = Vec::new();
            if remap.with_shift {
                events.push(key_event(LEFT_SHIFT, true));
            }
            events.push(key_event(remap.key, true));
            self.remapped.insert(key, remap);
            self.send(events);
            return false;
        }

        // With `evdev` keycodes the viewer translates the keys that are not modifiers.
        if !self.xfree86 && !is_modifier(key) {
            return true;
        }
        if pressed {
            self.held.insert(key);
        } else if !self.held.contains(&key) {
            return false;
        }
        // A release that the queue refused stays held: the next change of focus sends it again.
        if self.send(vec![key_event(key, pressed)]) && !pressed {
            self.held.remove(&key);
        }
        false
    }

    /// `None` with `evdev` keycodes means "leave it to the viewer".
    fn translate(&self, physical: PhysicalKey) -> Option<Mapped> {
        if self.xfree86 {
            // winit reports the X keycode minus 8.
            return xfree86_key(physical.to_scancode()? + 8);
        }
        let PhysicalKey::Code(code) = physical else {
            return None;
        };
        modifier_scancode(code)
            .or(match code {
                KeyCode::End => Some(END),
                KeyCode::PageUp => Some(PAGE_UP),
                KeyCode::PageDown => Some(PAGE_DOWN),
                KeyCode::Insert => Some(INSERT),
                _ => None,
            })
            .map(Mapped::Key)
    }

    /// Keys still down would stay down on the server while the window is in the background.
    fn release_all(&mut self) {
        let mut events: Vec<_> = self
            .remapped
            .values()
            .flat_map(|remap| remap_release(*remap))
            .collect();
        events.extend(self.held.iter().map(|key| key_event(*key, false)));
        // Kept when the queue refused them: the next change of focus sends them again.
        if self.send(events) {
            self.remapped.clear();
            self.held.clear();
        }
    }

    /// Returns `false` when the queue was full and the events were dropped.
    fn send(&self, events: Vec<FastPathInputEvent>) -> bool {
        if events.is_empty() {
            return true;
        }
        let sent = self
            .input
            .try_send(RdpInputEvent::FastPath(events.into_iter().collect()))
            .is_ok();
        if !sent {
            warn!("input queue full: keyboard event dropped");
        }
        sent
    }
}

/// Shortcuts of the Microsoft client for combinations that the local desktop keeps for itself.
fn shortcut(held: &HashSet<RdpKey>, key: RdpKey) -> Option<Remap> {
    let ctrl = held.contains(&LEFT_CTRL) || held.contains(&RIGHT_CTRL);
    let alt = held.contains(&LEFT_ALT) || held.contains(&RIGHT_ALT);
    let shift = held.contains(&LEFT_SHIFT) || held.contains(&RIGHT_SHIFT);
    let remap = |key: RdpKey, with_shift: bool| Some(Remap { key, with_shift });

    match key {
        // Ctrl+Alt+End: Ctrl+Alt+Del on the server.
        END if ctrl && alt => remap(DELETE, false),
        // Alt+Page Up / Alt+Page Down: Alt+Tab / Alt+Shift+Tab.
        PAGE_UP if alt && !ctrl => remap(TAB, false),
        PAGE_DOWN if alt && !ctrl => remap(TAB, !shift),
        // Alt+Insert: Alt+Esc.
        INSERT if alt && !ctrl => remap(ESCAPE, false),
        _ => None,
    }
}

fn key_event((code, extended): RdpKey, pressed: bool) -> FastPathInputEvent {
    let mut flags = KeyboardFlags::empty();
    if extended {
        flags |= KeyboardFlags::EXTENDED;
    }
    if !pressed {
        flags |= KeyboardFlags::RELEASE;
    }
    FastPathInputEvent::KeyboardEvent(flags, code)
}

fn remap_release(remap: Remap) -> Vec<FastPathInputEvent> {
    let mut events = vec![key_event(remap.key, false)];
    if remap.with_shift {
        events.push(key_event(LEFT_SHIFT, false));
    }
    events
}

fn is_modifier(key: RdpKey) -> bool {
    matches!(
        key,
        LEFT_SHIFT
            | RIGHT_SHIFT
            | LEFT_CTRL
            | RIGHT_CTRL
            | LEFT_ALT
            | RIGHT_ALT
            | LEFT_SUPER
            | RIGHT_SUPER
    )
}

/// [MS-RDPBCGR] 2.2.8.1.2.2.1: Pause is sent as `E1 1D 45 E1 9D C5`.
fn pause_events() -> Vec<FastPathInputEvent> {
    let release = KeyboardFlags::RELEASE;
    vec![
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED1, 0x1D),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x45),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED1 | release, 0x1D),
        FastPathInputEvent::KeyboardEvent(release, 0x45),
    ]
}

/// X keycode of the `xfree86` set (xkeyboard-config `keycodes/xfree86`) to set-1.
/// The main block is the set-1 code plus 8, the extended keys have their own codes.
fn xfree86_key(keycode: u32) -> Option<Mapped> {
    let extended = |code| Some(Mapped::Key((code, true)));
    match keycode {
        9..=96 => Some(Mapped::Key((u8::try_from(keycode - 8).ok()?, false))),
        97 => extended(0x47),  // Home
        98 => extended(0x48),  // Up
        99 => extended(0x49),  // Page Up
        100 => extended(0x4B), // Left
        102 => extended(0x4D), // Right
        103 => extended(0x4F), // End
        104 => extended(0x50), // Down
        105 => extended(0x51), // Page Down
        106 => extended(0x52), // Insert
        107 => extended(0x53), // Delete
        108 => extended(0x1C), // Keypad Enter
        109 => extended(0x1D), // Right Ctrl
        110 => Some(Mapped::Pause),
        111 => extended(0x37), // Print Screen
        112 => extended(0x35), // Keypad /
        113 => extended(0x38), // Right Alt (AltGr)
        114 => extended(0x46), // Break (Ctrl+Pause)
        115 => extended(0x5B), // Left Super
        116 => extended(0x5C), // Right Super
        117 => extended(0x5D), // Menu
        _ => None,
    }
}

/// PC/AT set-1 scancode and `E0` flag of each modifier key.
fn modifier_scancode(code: KeyCode) -> Option<RdpKey> {
    Some(match code {
        KeyCode::ShiftLeft => LEFT_SHIFT,
        KeyCode::ShiftRight => RIGHT_SHIFT,
        KeyCode::ControlLeft => LEFT_CTRL,
        KeyCode::ControlRight => RIGHT_CTRL,
        KeyCode::AltLeft => LEFT_ALT,
        KeyCode::AltRight => RIGHT_ALT,
        KeyCode::SuperLeft => LEFT_SUPER,
        KeyCode::SuperRight => RIGHT_SUPER,
        _ => return None,
    })
}

/// winit's own Xlib connection. The grab must come from it: X delivers the grabbed keys
/// to the grabbing client, and winit reads keys only on its connection.
struct X11 {
    xlib: xlib::Xlib,
    display: *mut xlib::Display,
}

impl X11 {
    fn open(handle: RawDisplayHandle) -> Option<Self> {
        let RawDisplayHandle::Xlib(handle) = handle else {
            return None;
        };
        let display = handle.display?.as_ptr().cast();
        let xlib = xlib::Xlib::open()
            .inspect_err(|error| warn!(%error, "cannot load libX11"))
            .ok()?;
        Some(Self { xlib, display })
    }

    /// Grabbing on the focused window itself makes X send no focus events for the grab,
    /// so winit keeps reporting the window as focused.
    fn grab(&self, window: u64) -> bool {
        // SAFETY: here and below, `display` is the open connection of winit, which outlives
        // this value and is used only on the thread of the window.
        let status = unsafe {
            (self.xlib.XGrabKeyboard)(
                self.display,
                window as c_ulong,
                xlib::True,
                xlib::GrabModeAsync,
                xlib::GrabModeAsync,
                xlib::CurrentTime,
            )
        };
        unsafe { (self.xlib.XFlush)(self.display) };
        if status != xlib::GrabSuccess {
            debug!(status, "keyboard grab refused");
        }
        status == xlib::GrabSuccess
    }

    /// Name of the server's keycode set, for example `xfree86+aliases(qwerty)` under xrdp
    /// or `evdev+aliases(qwerty)` on a local Xorg.
    fn keycodes_name(&self) -> Option<String> {
        const KEYCODES_NAME_MASK: u32 = 1;
        // SAFETY: every pointer that Xlib gives is checked before it is read, and the keyboard
        // description and the name are freed once, here.
        unsafe {
            let desc = (self.xlib.XkbAllocKeyboard)();
            if desc.is_null() {
                return None;
            }
            let mut name = None;
            if (self.xlib.XkbGetNames)(self.display, KEYCODES_NAME_MASK, desc) == 0
                && !(*desc).names.is_null()
                && (*(*desc).names).keycodes != 0
            {
                let atom = (self.xlib.XGetAtomName)(self.display, (*(*desc).names).keycodes);
                if !atom.is_null() {
                    name = Some(CStr::from_ptr(atom).to_string_lossy().into_owned());
                    (self.xlib.XFree)(atom.cast());
                }
            }
            (self.xlib.XkbFreeKeyboard)(desc, 0, xlib::True);
            name
        }
    }

    fn ungrab(&self) {
        // SAFETY: two calls on the open connection, see `grab`.
        unsafe {
            (self.xlib.XUngrabKeyboard)(self.display, xlib::CurrentTime);
            (self.xlib.XFlush)(self.display);
        }
    }

    fn lock_state(&self) -> SynchronizeFlags {
        let lit = |name: &CStr| {
            let mut on = 0;
            // SAFETY: the name is a C string, `on` is a valid place for the answer, and the
            // other answers are not asked for (null).
            unsafe {
                let atom = (self.xlib.XInternAtom)(self.display, name.as_ptr(), xlib::False);
                (self.xlib.XkbGetNamedIndicator)(
                    self.display,
                    atom,
                    ptr::null_mut(),
                    &mut on,
                    ptr::null_mut(),
                    ptr::null_mut(),
                ) != 0
                    && on != 0
            }
        };
        let mut flags = SynchronizeFlags::empty();
        flags.set(SynchronizeFlags::CAPS_LOCK, lit(c"Caps Lock"));
        flags.set(SynchronizeFlags::NUM_LOCK, lit(c"Num Lock"));
        flags.set(SynchronizeFlags::SCROLL_LOCK, lit(c"Scroll Lock"));
        flags
    }
}

/// Windows keyboard layout id of the local X11 layout, as `setxkbmap -query` reports it.
/// The server picks the session layout from it: xrdp falls back to `us` when it gets 0.
pub(crate) fn local_layout() -> Option<u32> {
    let output = std::process::Command::new("setxkbmap")
        .arg("-query")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name))
            .map(|value| value.trim().split(',').next().unwrap_or("").to_owned())
            .filter(|value| !value.is_empty())
    };
    let layout = field("layout:")?;
    let name = match field("variant:") {
        Some(variant) if !layout.contains('(') => format!("{layout}({variant})"),
        _ => layout,
    };
    layout_id(&name)
}

/// Inverse of xrdp's `default_layouts_map`, so the server gets back the same X11 layout.
/// shortcut: only the layouts xrdp ships a keymap for; add a row for any other one.
fn layout_id(name: &str) -> Option<u32> {
    const LAYOUTS: &[(&str, u32)] = &[
        ("us", 0x0000_0409),
        ("us(dvorak)", 0x0001_0409),
        ("us(dvp)", 0x1936_0409),
        ("cz", 0x0000_0405),
        ("dk", 0x0000_0406),
        ("de", 0x0000_0407),
        ("es", 0x0000_040A),
        ("fi", 0x0000_040B),
        ("fr", 0x0000_040C),
        ("hu", 0x0000_040E),
        ("it", 0x0000_0410),
        ("jp", 0x0000_0411),
        ("kr", 0x0000_0412),
        ("no", 0x0000_0414),
        ("pl", 0x0000_0415),
        ("br", 0x0000_0416),
        ("br(abnt2)", 0x0000_0416),
        ("ru", 0x0000_0419),
        ("se", 0x0000_041D),
        ("si", 0x0000_0424),
        ("lv", 0x0001_0426),
        ("lv(ergonomic)", 0x0000_0426),
        ("ch", 0x0000_0807),
        ("ch(fr)", 0x0000_100C),
        ("gb", 0x0000_0809),
        ("latam", 0x0000_080A),
        ("be", 0x0000_0813),
        ("pt", 0x0000_0816),
    ];
    LAYOUTS
        .iter()
        .find(|(layout, _)| *layout == name)
        .or_else(|| {
            // An unknown variant still gets its base layout.
            let base = name.split('(').next()?;
            LAYOUTS.iter().find(|(layout, _)| *layout == base)
        })
        .map(|(_, id)| *id)
}

#[cfg(test)]
mod tests {
    use super::{Keyboard, KeyboardHookMode, layout_id, modifier_scancode};
    use ironrdp::client::rdp::{RdpInputEvent, RdpInputSender};
    use ironrdp::pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
    use tokio::sync::mpsc::Receiver;
    use winit::keyboard::{KeyCode, PhysicalKey};
    use winit::platform::scancode::PhysicalKeyExtScancode as _;

    /// What winit reports for an X keycode.
    fn x_key(keycode: u32) -> PhysicalKey {
        PhysicalKey::from_scancode(keycode - 8)
    }

    #[test]
    fn xfree86_keycodes_survive_winit() {
        for keycode in 9..=117 {
            assert_eq!(
                x_key(keycode).to_scancode(),
                Some(keycode - 8),
                "keycode {keycode}"
            );
        }
    }

    #[test]
    fn xfree86_altgr_is_right_alt() {
        let (mut keyboard, mut receiver) = new_keyboard(KeyboardHookMode::Remote);
        keyboard.xfree86 = true;
        // winit calls keycode 113 ArrowLeft; under xrdp it is AltGr.
        assert_eq!(x_key(113), PhysicalKey::Code(KeyCode::ArrowLeft));
        assert!(!keyboard.key(x_key(113), true));
        assert!(!keyboard.key(x_key(48), true)); // the key right of É on a Swiss keyboard
        assert!(!keyboard.key(x_key(48), false));
        assert!(!keyboard.key(x_key(113), false));
        assert_eq!(
            sent(&mut receiver),
            [(EXT, 0x38), (DOWN, 0x28), (UP, 0x28), (EXT | UP, 0x38)]
        );
    }

    #[test]
    fn xfree86_arrows_and_shortcuts() {
        let (mut keyboard, mut receiver) = new_keyboard(KeyboardHookMode::Remote);
        keyboard.xfree86 = true;
        keyboard.key(x_key(98), true);
        keyboard.key(x_key(98), false);
        keyboard.key(x_key(37), true);
        keyboard.key(x_key(64), true);
        keyboard.key(x_key(103), true);
        assert_eq!(
            sent(&mut receiver),
            [
                (EXT, 0x48),
                (EXT | UP, 0x48),
                (DOWN, 0x1D),
                (DOWN, 0x38),
                (EXT, 0x53)
            ]
        );
    }

    const DOWN: KeyboardFlags = KeyboardFlags::empty();
    const UP: KeyboardFlags = KeyboardFlags::RELEASE;
    const EXT: KeyboardFlags = KeyboardFlags::EXTENDED;

    fn new_keyboard(mode: KeyboardHookMode) -> (Keyboard, Receiver<RdpInputEvent>) {
        let (input, receiver) = RdpInputSender::channel(16);
        (Keyboard::new(input, mode, None), receiver)
    }

    fn sent(receiver: &mut Receiver<RdpInputEvent>) -> Vec<(KeyboardFlags, u8)> {
        let mut keys = Vec::new();
        while let Ok(RdpInputEvent::FastPath(events)) = receiver.try_recv() {
            keys.extend(events.into_iter().map(|event| match event {
                FastPathInputEvent::KeyboardEvent(flags, code) => (flags, code),
                other => panic!("unexpected event {other:?}"),
            }));
        }
        keys
    }

    #[test]
    fn ctrl_alt_end_becomes_ctrl_alt_delete() {
        let (mut keyboard, mut receiver) = new_keyboard(KeyboardHookMode::Remote);
        keyboard.key(PhysicalKey::Code(KeyCode::ControlLeft), true);
        keyboard.key(PhysicalKey::Code(KeyCode::AltLeft), true);
        assert!(!keyboard.key(PhysicalKey::Code(KeyCode::End), true));
        assert!(!keyboard.key(PhysicalKey::Code(KeyCode::End), false));
        assert_eq!(
            sent(&mut receiver),
            [(DOWN, 0x1D), (DOWN, 0x38), (EXT, 0x53), (EXT | UP, 0x53)]
        );
    }

    #[test]
    fn alt_page_down_adds_shift_around_tab() {
        let (mut keyboard, mut receiver) = new_keyboard(KeyboardHookMode::Remote);
        keyboard.key(PhysicalKey::Code(KeyCode::AltLeft), true);
        keyboard.key(PhysicalKey::Code(KeyCode::PageDown), true);
        keyboard.key(PhysicalKey::Code(KeyCode::PageDown), false);
        assert_eq!(
            sent(&mut receiver),
            [
                (DOWN, 0x38),
                (DOWN, 0x2A),
                (DOWN, 0x0F),
                (UP, 0x0F),
                (UP, 0x2A)
            ]
        );
    }

    #[test]
    fn other_keys_go_to_the_viewer() {
        let (mut keyboard, mut receiver) = new_keyboard(KeyboardHookMode::Remote);
        assert!(keyboard.key(PhysicalKey::Code(KeyCode::End), true));
        assert!(keyboard.key(PhysicalKey::Code(KeyCode::KeyA), true));
        assert!(sent(&mut receiver).is_empty());
    }

    #[test]
    fn super_stays_local_without_the_hook() {
        let (mut keyboard, mut receiver) = new_keyboard(KeyboardHookMode::Local);
        keyboard.key(PhysicalKey::Code(KeyCode::SuperLeft), true);
        assert!(sent(&mut receiver).is_empty());
        let (mut keyboard, mut receiver) = new_keyboard(KeyboardHookMode::Remote);
        keyboard.key(PhysicalKey::Code(KeyCode::SuperLeft), true);
        assert_eq!(sent(&mut receiver), [(EXT, 0x5B)]);
    }

    #[test]
    fn release_all_lets_go_of_every_key() {
        let (mut keyboard, mut receiver) = new_keyboard(KeyboardHookMode::Remote);
        keyboard.key(PhysicalKey::Code(KeyCode::AltRight), true);
        keyboard.key(PhysicalKey::Code(KeyCode::PageUp), true);
        sent(&mut receiver);
        keyboard.release_all();
        let mut released = sent(&mut receiver);
        released.sort();
        assert_eq!(released, [(UP, 0x0F), (EXT | UP, 0x38)]);
    }

    #[test]
    fn right_alt_is_extended() {
        assert_eq!(modifier_scancode(KeyCode::AltRight), Some((0x38, true)));
        assert_eq!(modifier_scancode(KeyCode::KeyA), None);
    }

    #[test]
    fn layouts() {
        assert_eq!(layout_id("ch(fr)"), Some(0x100C));
        assert_eq!(layout_id("fr(azerty)"), Some(0x040C));
        assert_eq!(layout_id("xx"), None);
    }
}
