//! Keyboard shortcuts inhibit protocol (`zwp_keyboard_shortcuts_inhibit_manager_v1` v1).

use crate::{display::State, input::keyboard};
use smithay::{
    delegate_keyboard_shortcuts_inhibit,
    wayland::keyboard_shortcuts_inhibit::{
        KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState, KeyboardShortcutsInhibitor,
        KeyboardShortcutsInhibitorSeat,
    },
};

/// Return whether shortcuts are inhibited on the focused surface while unlocked.
pub(crate) fn is_inhibited(state: &State) -> bool {
    if state.core.is_locked() {
        return false;
    }
    let Some(focused) = state
        .seat
        .seat
        .get_keyboard()
        .and_then(|kb| kb.current_focus())
    else {
        return false;
    };
    state
        .seat
        .seat
        .keyboard_shortcuts_inhibitor_for_surface(focused.surface())
        .is_some_and(|i| i.is_active())
}

impl KeyboardShortcutsInhibitHandler for State {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.proto.shortcuts_inhibit
    }

    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        // Leave new inhibitors inactive while locked; unlock policy lands with session lock.
        if self.core.is_locked() {
            return;
        }
        inhibitor.activate();
        let focused = self
            .seat
            .seat
            .get_keyboard()
            .and_then(|kb| kb.current_focus());
        if focused.as_ref().map(|f| f.surface()) == Some(inhibitor.wl_surface()) {
            keyboard::cancel_repeat(self);
        }
    }
}

delegate_keyboard_shortcuts_inhibit!(State);
