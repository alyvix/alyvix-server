// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Turns physical key events into RDP fast-path keyboard events, following the
//! behaviour of the Microsoft client.

use std::collections::{HashMap, HashSet, VecDeque};

use ironrdp::client::rdp::{RdpInputEvent, RdpInputSender};
use ironrdp::pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags, SynchronizeFlags};
use smallvec::SmallVec;
use tracing::{debug, warn};

use super::scancode::{
    self, MappedKey, RdpKey, DELETE, END, ESCAPE, INSERT, LEFT_ALT, LEFT_CTRL, LEFT_SHIFT, PAGE_DOWN, PAGE_UP,
    PAUSE_CODE, PAUSE_PREFIX_CODE, RIGHT_ALT, RIGHT_CTRL, RIGHT_SHIFT, TAB,
};

type Events = SmallVec<[FastPathInputEvent; 2]>;

/// More entries than this mean the window never saw the keys, so the oldest are dropped.
const PASSED_THROUGH_LIMIT: usize = 32;

pub(crate) struct KeyboardForwarder {
    input: RdpInputSender,
    state: KeyState,
    focused: bool,
    /// Keys the hook already sent and also let through to the window, in order.
    passed_through: VecDeque<(u32, bool)>,
}

impl KeyboardForwarder {
    pub(crate) fn new(input: RdpInputSender) -> Self {
        Self {
            input,
            state: KeyState::default(),
            focused: false,
            passed_through: VecDeque::new(),
        }
    }

    pub(crate) fn is_focused(&self) -> bool {
        self.focused
    }

    pub(crate) fn note_passed_through(&mut self, native: u32, pressed: bool) {
        if self.passed_through.len() >= PASSED_THROUGH_LIMIT {
            self.passed_through.pop_front();
        }
        self.passed_through.push_back((native, pressed));
    }

    /// Returns `true` when the hook already sent this key, which the window must then skip.
    pub(crate) fn take_passed_through(&mut self, native: u32, pressed: bool) -> bool {
        let position = self.passed_through.iter().position(|entry| *entry == (native, pressed));
        match position {
            Some(index) => {
                self.passed_through.drain(..=index);
                true
            }
            None => false,
        }
    }

    /// `native` is a Windows scancode, see [`scancode::from_native`].
    pub(crate) fn key(&mut self, native: u32, pressed: bool) {
        let Some(mapped) = scancode::from_native(native) else {
            debug!(native, "key without an RDP scancode: ignored");
            return;
        };
        self.send(|state, events| state.apply(mapped, pressed, events));
    }

    /// Text injected with `KEYEVENTF_UNICODE` has no scancode, so it travels as a Unicode event.
    pub(crate) fn unicode(&mut self, code_unit: u16, pressed: bool) {
        let flags = if pressed {
            KeyboardFlags::empty()
        } else {
            KeyboardFlags::RELEASE
        };
        self.send(|_, events| events.push(FastPathInputEvent::UnicodeKeyboardEvent(flags, code_unit)));
    }

    /// The key went down through this forwarder and is not released yet.
    pub(crate) fn is_held(&self, native: u32) -> bool {
        matches!(
            scancode::from_native(native),
            Some(MappedKey::Key(key)) if self.state.pressed.contains(&key) || self.state.remapped.contains_key(&key)
        )
    }

    pub(crate) fn focus_gained(&mut self, locks: SynchronizeFlags) {
        self.focused = true;
        // Keys whose release found the queue full when the focus was lost.
        self.send(|state, events| state.release_all(events));
        self.synchronize(locks);
    }

    /// Keys still down would stay down on the server while the window is in the background.
    pub(crate) fn focus_lost(&mut self) {
        self.focused = false;
        self.send(|state, events| state.release_all(events));
    }

    /// Sends the local lock state, then a Tab release so the server drops any Alt
    /// that was released while the window was in the background.
    pub(crate) fn synchronize(&mut self, locks: SynchronizeFlags) {
        self.send(|_, events| {
            events.push(FastPathInputEvent::SyncEvent(locks));
            push_key(events, TAB, false);
        });
    }

    fn send(&mut self, build: impl FnOnce(&mut KeyState, &mut Events)) {
        // Reserve first, so the key state changes only when the events are really queued.
        let Ok(permit) = self.input.try_reserve() else {
            warn!("input queue full: keyboard event dropped");
            return;
        };
        let mut events = Events::new();
        build(&mut self.state, &mut events);
        if !events.is_empty() {
            permit.send(RdpInputEvent::FastPath(events));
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

#[derive(Default)]
struct KeyState {
    pressed: HashSet<RdpKey>,
    remapped: HashMap<RdpKey, Remap>,
}

impl KeyState {
    fn apply(&mut self, mapped: MappedKey, pressed: bool, events: &mut Events) {
        match mapped {
            // Pause has no break code: the whole sequence goes out on press.
            MappedKey::Pause => {
                if pressed {
                    push_pause(events);
                }
            }
            MappedKey::Key(key) if pressed => self.press(key, events),
            MappedKey::Key(key) => self.release(key, events),
        }
    }

    /// Auto-repeat sends the make code again without a break, as the Microsoft client does.
    fn press(&mut self, key: RdpKey, events: &mut Events) {
        if let Some(remap) = self.remapped.get(&key) {
            push_key(events, remap.key, true);
            return;
        }
        if !self.pressed.contains(&key)
            && let Some(remap) = self.shortcut(key)
        {
            if remap.with_shift {
                push_key(events, LEFT_SHIFT, true);
            }
            push_key(events, remap.key, true);
            self.remapped.insert(key, remap);
            return;
        }
        self.pressed.insert(key);
        push_key(events, key, true);
    }

    fn release(&mut self, key: RdpKey, events: &mut Events) {
        if let Some(remap) = self.remapped.remove(&key) {
            push_remap_release(events, remap);
            return;
        }
        if self.pressed.remove(&key) {
            push_key(events, key, false);
        }
    }

    fn release_all(&mut self, events: &mut Events) {
        for (_, remap) in self.remapped.drain() {
            push_remap_release(events, remap);
        }
        for key in self.pressed.drain() {
            push_key(events, key, false);
        }
    }

    /// Shortcuts of the Microsoft client for combinations that the local Windows keeps for itself.
    fn shortcut(&self, key: RdpKey) -> Option<Remap> {
        let ctrl = self.is_down(LEFT_CTRL) || self.is_down(RIGHT_CTRL);
        let alt = self.is_down(LEFT_ALT) || self.is_down(RIGHT_ALT);
        let shift = self.is_down(LEFT_SHIFT) || self.is_down(RIGHT_SHIFT);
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

    fn is_down(&self, key: RdpKey) -> bool {
        self.pressed.contains(&key)
    }
}

fn push_key(events: &mut Events, key: RdpKey, pressed: bool) {
    let mut flags = KeyboardFlags::empty();
    if key.extended {
        flags |= KeyboardFlags::EXTENDED;
    }
    if !pressed {
        flags |= KeyboardFlags::RELEASE;
    }
    events.push(FastPathInputEvent::KeyboardEvent(flags, key.code));
}

fn push_remap_release(events: &mut Events, remap: Remap) {
    push_key(events, remap.key, false);
    if remap.with_shift {
        push_key(events, LEFT_SHIFT, false);
    }
}

/// [MS-RDPBCGR] 2.2.8.1.2.2.1: Pause is sent as `E1 1D 45 E1 9D C5`.
fn push_pause(events: &mut Events) {
    let release = KeyboardFlags::RELEASE;
    events.push(FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED1, PAUSE_PREFIX_CODE));
    events.push(FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), PAUSE_CODE));
    events.push(FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED1 | release, PAUSE_PREFIX_CODE));
    events.push(FastPathInputEvent::KeyboardEvent(release, PAUSE_CODE));
}

#[cfg(test)]
mod tests {
    use ironrdp::pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags, SynchronizeFlags};

    use ironrdp::client::rdp::RdpInputSender;

    use super::{Events, KeyState, KeyboardForwarder};
    use super::super::scancode::{from_native, MappedKey};

    #[test]
    fn lock_keys_sent_by_the_hook_are_skipped_once() {
        let (input, _receiver) = RdpInputSender::channel(4);
        let mut forwarder = KeyboardForwarder::new(input);
        forwarder.note_passed_through(0x3A, true);
        forwarder.note_passed_through(0x3A, false);
        assert!(forwarder.take_passed_through(0x3A, true));
        assert!(forwarder.take_passed_through(0x3A, false));
        assert!(!forwarder.take_passed_through(0x3A, true));
    }

    #[test]
    fn a_key_is_held_from_its_press_to_its_release() {
        const LEFT_CTRL: u32 = 0x1D;
        let (input, _receiver) = RdpInputSender::channel(4);
        let mut forwarder = KeyboardForwarder::new(input);
        assert!(!forwarder.is_held(LEFT_CTRL));
        forwarder.key(LEFT_CTRL, true);
        assert!(forwarder.is_held(LEFT_CTRL));
        forwarder.key(LEFT_CTRL, false);
        assert!(!forwarder.is_held(LEFT_CTRL));
    }

    #[test]
    fn a_release_that_found_the_queue_full_is_sent_when_the_focus_comes_back() {
        const LEFT_CTRL: u32 = 0x1D;
        let (input, mut receiver) = RdpInputSender::channel(1);
        let mut forwarder = KeyboardForwarder::new(input);
        forwarder.key(LEFT_CTRL, true);
        // The queue of one place is full: the release at the loss of focus is refused.
        forwarder.focus_lost();
        assert!(forwarder.is_held(LEFT_CTRL));
        assert!(receiver.try_recv().is_ok());
        forwarder.focus_gained(SynchronizeFlags::empty());
        assert!(!forwarder.is_held(LEFT_CTRL));
    }

    fn feed(state: &mut KeyState, native: u32, pressed: bool) -> Vec<(KeyboardFlags, u8)> {
        let mapped = from_native(native).unwrap();
        let mut events = Events::new();
        state.apply(mapped, pressed, &mut events);
        events
            .into_iter()
            .map(|event| match event {
                FastPathInputEvent::KeyboardEvent(flags, code) => (flags, code),
                other => panic!("unexpected event {other:?}"),
            })
            .collect()
    }

    const DOWN: KeyboardFlags = KeyboardFlags::empty();
    const UP: KeyboardFlags = KeyboardFlags::RELEASE;
    const EXT: KeyboardFlags = KeyboardFlags::EXTENDED;

    #[test]
    fn right_alt_keeps_its_own_scancode() {
        let mut state = KeyState::default();
        assert_eq!(feed(&mut state, 0xE038, true), [(EXT, 0x38)]);
        assert_eq!(feed(&mut state, 0x0D, true), [(DOWN, 0x0D)]);
        assert_eq!(feed(&mut state, 0x0D, false), [(UP, 0x0D)]);
        assert_eq!(feed(&mut state, 0xE038, false), [(EXT | UP, 0x38)]);
    }

    #[test]
    fn auto_repeat_sends_make_codes_only() {
        let mut state = KeyState::default();
        assert_eq!(feed(&mut state, 0x1E, true), [(DOWN, 0x1E)]);
        assert_eq!(feed(&mut state, 0x1E, true), [(DOWN, 0x1E)]);
        assert_eq!(feed(&mut state, 0x1E, false), [(UP, 0x1E)]);
        assert!(feed(&mut state, 0x1E, false).is_empty());
    }

    #[test]
    fn ctrl_alt_end_becomes_ctrl_alt_delete() {
        let mut state = KeyState::default();
        feed(&mut state, 0x1D, true);
        feed(&mut state, 0x38, true);
        assert_eq!(feed(&mut state, 0xE04F, true), [(EXT, 0x53)]);
        assert_eq!(feed(&mut state, 0xE04F, false), [(EXT | UP, 0x53)]);
    }

    #[test]
    fn alt_page_down_adds_shift_around_tab() {
        let mut state = KeyState::default();
        feed(&mut state, 0x38, true);
        assert_eq!(feed(&mut state, 0xE051, true), [(DOWN, 0x2A), (DOWN, 0x0F)]);
        assert_eq!(feed(&mut state, 0xE051, false), [(UP, 0x0F), (UP, 0x2A)]);
    }

    #[test]
    fn release_all_lets_go_of_every_key() {
        let mut state = KeyState::default();
        feed(&mut state, 0x2A, true);
        feed(&mut state, 0x38, true);
        feed(&mut state, 0xE049, true);
        let mut events = Events::new();
        state.release_all(&mut events);
        assert_eq!(events.len(), 3);
        assert!(state.pressed.is_empty() && state.remapped.is_empty());
    }

    #[test]
    fn pause_sends_the_full_sequence_on_press() {
        let mut state = KeyState::default();
        let mut events = Events::new();
        state.apply(MappedKey::Pause, true, &mut events);
        assert_eq!(events.len(), 4);
        events.clear();
        state.apply(MappedKey::Pause, false, &mut events);
        assert!(events.is_empty());
    }
}
