//! Logical keyboard seat, keybinding dispatch, XKB keymap and data device manager.
use crate::{
    display::{self, Peer, State},
    input::{FocusTarget, keyboard},
    proto::{selection, shortcuts_inhibit},
};
use qtile_core::{
    Core,
    command::{Map, ObjectKind, Target},
    keys::{KeyAction, KeyDecision, KeyMatcher, Modifiers},
    layout::Layout,
};
use smithay::{
    backend::input::KeyState,
    delegate_seat,
    input::{
        Seat, SeatHandler, SeatState,
        keyboard::{
            FilterResult, KeyboardHandle, KeyboardTarget, Keycode, Layout as XkbLayout,
            ModifiersState, XkbConfig, xkb,
        },
        pointer::CursorImageStatus,
        touch::TouchHandle,
    },
    reexports::wayland_server::{DisplayHandle, Resource, protocol::wl_surface::WlSurface},
    utils::{IsAlive, SERIAL_COUNTER},
};
use std::{collections::BTreeSet, error::Error};

// Match baseline seat name (qw/server.c).
const SEAT_NAME: &str = "seat0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeatEvent {
    #[cfg(any(test, feature = "test-input"))]
    Key {
        keycode: Keycode,
        state: KeyState,
        time: u32,
    },
    FocusLost,
}

pub(crate) struct SeatGlobals {
    state: SeatState<State>,
    pub(crate) seat: Seat<State>,
    pub(crate) keys: KeyMatcher<KeyAction>,
    pub(crate) gestures: crate::input::gesture::GestureBindings,
    pub(crate) general: qtile_config::GeneralConfig,
    pub(crate) keyboard: keyboard::KeyboardState,
    pub(crate) exclusive_layer: bool,
    pub(crate) last_time: u32,
    touch_devices: BTreeSet<String>,
    #[cfg(test)]
    pub(crate) last_ok_command: Option<String>,
}

impl SeatGlobals {
    pub(crate) fn new(display: &DisplayHandle) -> Result<Self, Box<dyn Error>> {
        Self::with_xkb_config(display, XkbConfig::default())
    }

    pub(crate) fn with_xkb_config(
        display: &DisplayHandle,
        xkb: XkbConfig<'_>,
    ) -> Result<Self, Box<dyn Error>> {
        let mut state = SeatState::new();
        let mut seat = state.new_wl_seat(display, SEAT_NAME);
        seat.add_keyboard(
            xkb,
            keyboard::DEFAULT_REPEAT_DELAY_MS,
            keyboard::DEFAULT_REPEAT_RATE_HZ,
        )
        .map_err(|err| format!("failed to load XKB keymap: {err}"))?;
        seat.add_pointer();
        Ok(Self {
            state,
            seat,
            keys: KeyMatcher::default(),
            gestures: crate::input::gesture::GestureBindings::default(),
            general: qtile_config::GeneralConfig::default(),
            keyboard: keyboard::KeyboardState::default(),
            exclusive_layer: false,
            last_time: 0,
            touch_devices: BTreeSet::new(),
            #[cfg(test)]
            last_ok_command: None,
        })
    }

    /// Add `wl_touch` only when a touch-capable device attaches, matching baseline seats.
    pub(crate) fn ensure_touch(&mut self) -> TouchHandle<State> {
        self.seat
            .get_touch()
            .unwrap_or_else(|| self.seat.add_touch())
    }
    pub(crate) fn add_touch_device(&mut self, id: String) -> TouchHandle<State> {
        self.touch_devices.insert(id);
        self.ensure_touch()
    }

    /// Drop a tracked touch device ID; returns `true` when the last touch device disconnects.
    pub(crate) fn remove_touch_device(&mut self, id: &str) -> bool {
        self.touch_devices.remove(id) && self.touch_devices.is_empty()
    }
}

pub(crate) fn is_surface_alive(surface: &WlSurface) -> bool {
    surface.is_alive()
        && !surface
            .client()
            .and_then(|c| c.get_data::<Peer>().map(Peer::is_dead))
            .unwrap_or(false)
}

fn is_target_alive(target: &FocusTarget) -> bool {
    target.alive() && is_surface_alive(target.surface())
}

pub(crate) fn clear_dead_focus(state: &mut State) {
    if state.core.is_locked() {
        selection::cancel_drag(state);
        selection::clear_focus(&state.display, &state.seat.seat);
    }
    if let Some(keyboard) = state.seat.seat.get_keyboard()
        && keyboard
            .current_focus()
            .is_some_and(|t| !is_target_alive(&t))
    {
        keyboard.set_focus(state, None, SERIAL_COUNTER.next_serial());
        // Smithay 0.7.1 skips focus_changed when clearing focus.
        selection::clear_focus(&state.display, &state.seat.seat);
        state.seat.keyboard.cancel_repeat_if_idle();
    }
    if let Some(pointer) = state.seat.seat.get_pointer()
        && pointer
            .current_focus()
            .is_some_and(|s| !is_surface_alive(&s))
    {
        if pointer.is_grabbed() {
            pointer.unset_grab(state, SERIAL_COUNTER.next_serial(), state.seat.last_time);
        }
        pointer.motion(
            state,
            None,
            &smithay::input::pointer::MotionEvent {
                location: pointer.current_location(),
                serial: SERIAL_COUNTER.next_serial(),
                time: state.seat.last_time,
            },
        );
        pointer.frame(state);
    }
}

pub(crate) fn to_modifiers(mods: &ModifiersState) -> Modifiers {
    [
        (mods.shift, Modifiers::SHIFT),
        (mods.caps_lock, Modifiers::LOCK),
        (mods.ctrl, Modifiers::CONTROL),
        (mods.alt, Modifiers::MOD1),
        (mods.num_lock, Modifiers::MOD2),
        (mods.iso_level5_shift, Modifiers::MOD3),
        (mods.logo, Modifiers::MOD4),
        (mods.iso_level3_shift, Modifiers::MOD5),
    ]
    .into_iter()
    .fold(
        Modifiers::EMPTY,
        |acc, (on, bit)| {
            if on { acc | bit } else { acc }
        },
    )
}

fn active_layout(core: &Core) -> Option<&'static str> {
    match core.layout()? {
        Layout::Max(_) => Some("max"),
        Layout::Columns(_) => Some("columns"),
    }
}

fn sync_modifiers(state: &mut State, keyboard: &KeyboardHandle<State>) {
    if let Some(focus) = keyboard.current_focus().filter(is_target_alive) {
        let seat = state.seat.seat.clone();
        let mods = keyboard.modifier_state();
        focus.modifiers(&seat, state, mods, SERIAL_COUNTER.next_serial());
    }
}

pub(crate) fn handle_event(state: &mut State, event: SeatEvent) {
    match event {
        #[cfg(any(test, feature = "test-input"))]
        SeatEvent::Key {
            keycode,
            state: key_state,
            time,
        } => handle_key(state, keycode, key_state, time),
        SeatEvent::FocusLost => focus_lost(state),
    }
}

fn object_kind(target: &Target) -> ObjectKind {
    match target {
        Target::Core => ObjectKind::Core,
        Target::Root => ObjectKind::Root,
        Target::Group(_) => ObjectKind::Group,
        Target::Layout { .. } => ObjectKind::Layout,
        Target::Window(_) => ObjectKind::Window,
        Target::Screen(_) => ObjectKind::Screen,
    }
}

fn is_allowed_when_locked(action: &KeyAction) -> bool {
    matches!(
        action,
        KeyAction::Command { target, name, .. }
            if qtile_core::command::is_allowed_when_locked(object_kind(target), name)
    )
}

/// Route one XKB-offset key event through Smithay, consuming bound press/release pairs.
pub(crate) fn handle_key(state: &mut State, keycode: Keycode, key_state: KeyState, time: u32) {
    let raw = keycode.raw();
    // Smithay subtracts 8 for wl_keyboard; evdev 0 (XKB 8) is KEY_RESERVED.
    if raw <= 8 {
        return;
    }
    clear_dead_focus(state);
    let locked = state.core.is_locked();
    let has_lock_focus = !locked || crate::proto::session_lock::guard_keyboard_focus(state);
    let Some(keyboard) = state.seat.seat.get_keyboard() else {
        return;
    };
    state.seat.last_time = time;
    let held = keyboard.pressed_keys().contains(&keycode);
    match key_state {
        KeyState::Pressed if held => {
            // Skipping keyboard.input keeps xkb_state's per-key refcount at 1.
            return;
        }
        KeyState::Released if !held => {
            // Drop stray releases, such as keys already cleared by focus_lost.
            state.seat.keys.on_release(raw);
            return;
        }
        _ => {}
    }
    let before = keyboard.modifier_state();
    let keymap_gen = keyboard::keymap_gen(state);
    let mut saw_non_mod_press = false;
    let serial = SERIAL_COUNTER.next_serial();
    let intercepted = keyboard.input(
        state,
        keycode,
        key_state,
        serial,
        time,
        |state, mods, handle| match key_state {
            KeyState::Released => {
                if state.seat.keys.on_release(raw) || (locked && !has_lock_focus) {
                    FilterResult::Intercept((Modifiers::EMPTY, Vec::new()))
                } else {
                    FilterResult::Forward
                }
            }
            KeyState::Pressed => {
                // Match level-0 keysyms like baseline qw/keyboard.c so Shift+b stays "b".
                let syms = handle.raw_syms();
                saw_non_mod_press =
                    syms.is_empty() || syms.iter().any(|s| !keyboard::is_modifier_keysym(s.raw()));
                if !locked
                    && (state.seat.exclusive_layer
                        || crate::proto::layer_shell::has_exclusive_keyboard(state)
                        || shortcuts_inhibit::is_inhibited(state))
                {
                    return FilterResult::Forward;
                }
                let mods = to_modifiers(mods);
                let layout = active_layout(&state.core);
                if syms.is_empty() {
                    state.seat.keys.on_release(raw);
                }
                for sym in syms {
                    let name = xkb::keysym_get_name(sym);
                    if let KeyDecision::Consume(actions) =
                        state.seat.keys.on_press_if(raw, mods, &name, false, |a| {
                            a.matches_layout(layout) && (!locked || is_allowed_when_locked(a))
                        })
                    {
                        if locked
                            && !actions
                                .iter()
                                .filter(|a| a.matches_layout(layout))
                                .all(|a| is_allowed_when_locked(a))
                        {
                            state.seat.keys.on_release(raw);
                            continue;
                        }
                        return FilterResult::Intercept((
                            mods,
                            actions.into_iter().cloned().collect(),
                        ));
                    }
                }
                if locked && !has_lock_focus {
                    FilterResult::Intercept((Modifiers::EMPTY, Vec::new()))
                } else {
                    FilterResult::Forward
                }
            }
        },
    );
    if key_state == KeyState::Released && keyboard::is_repeating_key(state, keycode) {
        keyboard::cancel_repeat(state);
    }
    if let Some((mods, actions)) = intercepted {
        if keyboard.modifier_state() != before {
            sync_modifiers(state, &keyboard);
        }
        if key_state == KeyState::Pressed && !actions.is_empty() {
            run_actions(state, actions.clone());
            keyboard::arm_repeat(state, keycode, mods, actions, keymap_gen);
        }
    } else if key_state == KeyState::Pressed
        && !keyboard::is_repeating_key(state, keycode)
        && saw_non_mod_press
    {
        keyboard::cancel_repeat(state);
    }
}

/// Release all held keys, cancel grabs, and clear modifiers after losing host focus.
pub(crate) fn focus_lost(state: &mut State) {
    clear_dead_focus(state);
    crate::input::cancel_grabs(state);
    let Some(keyboard) = state.seat.seat.get_keyboard() else {
        state.seat.keys.on_focus_lost();
        return;
    };
    let time = state.seat.last_time;
    let mut held: Vec<Keycode> = keyboard.pressed_keys().into_iter().collect();
    held.sort_unstable_by_key(|k| k.raw());
    let mut need_sync = false;
    for keycode in held {
        let before = keyboard.modifier_state();
        let intercepted = keyboard
            .input(
                state,
                keycode,
                KeyState::Released,
                SERIAL_COUNTER.next_serial(),
                time,
                |state, _, _| {
                    if state.seat.keys.on_release(keycode.raw()) {
                        FilterResult::Intercept(())
                    } else {
                        FilterResult::Forward
                    }
                },
            )
            .is_some();
        if intercepted && keyboard.modifier_state() != before {
            need_sync = true;
        }
    }
    state.seat.keys.on_focus_lost();
    let mods = keyboard.modifier_state().serialized;
    if (mods.depressed != 0 || mods.latched != 0 || mods.locked != 0)
        && keyboard.set_modifier_state(ModifiersState::default()) != 0
    {
        if mods.layout_effective != 0 {
            // Smithay 0.7.1 masks layout_effective against XKB state flags and resets it to 0.
            keyboard.with_xkb_state(state, |mut ctx| {
                ctx.set_layout(XkbLayout(mods.layout_effective));
            });
        }
        need_sync = true;
    }
    if need_sync {
        sync_modifiers(state, &keyboard);
    }
}

pub(crate) fn run_actions(state: &mut State, actions: Vec<KeyAction>) {
    let kwargs = Map::new();
    let locked = state.core.is_locked();
    for action in actions {
        if !action.matches_layout(active_layout(&state.core)) {
            continue;
        }
        if locked && !is_allowed_when_locked(&action) {
            continue;
        }
        match action {
            KeyAction::Command {
                target, name, args, ..
            } => match state.dispatch_command(&target, &name, &args, &kwargs, false) {
                Ok((_, reload)) => {
                    #[cfg(test)]
                    {
                        state.seat.last_ok_command = Some(name.clone());
                    }
                    if reload && let Err(err) = state.request_reload() {
                        state.log_reload_error(&err);
                    }
                }
                Err(err) => eprintln!("qtile: key command {name}: {err}"),
            },
            KeyAction::Spawn { argv, .. } => {
                if state.core.is_locked() {
                    continue;
                }
                display::reap_children(state);
                if let Err(err) = state.spawner.spawn(&argv) {
                    let program = argv.first().map_or("", String::as_str);
                    eprintln!("qtile: spawn {program}: {err}");
                }
            }
        }
    }
}

#[cfg(any(test, feature = "test-input"))]
pub(crate) fn parse_test_event(line: &str, time: u32) -> Result<SeatEvent, String> {
    if line == "focus_lost" {
        return Ok(SeatEvent::FocusLost);
    }
    let (op, raw) = line
        .split_once(' ')
        .ok_or_else(|| format!("invalid test-input event: {line}"))?;
    let state = match op {
        "press" => KeyState::Pressed,
        "release" => KeyState::Released,
        _ => return Err(format!("invalid test-input event: {line}")),
    };
    let xkb_code = raw
        .parse::<u32>()
        .ok()
        .filter(|&code| code > 0)
        .and_then(|code| code.checked_add(8))
        .ok_or_else(|| format!("invalid evdev keycode: {raw}"))?;
    Ok(SeatEvent::Key {
        keycode: Keycode::new(xkb_code),
        state,
        time,
    })
}

impl SeatHandler for State {
    type KeyboardFocus = FocusTarget;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat.state
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&FocusTarget>) {
        if !self.seat.keyboard.is_repeating() {
            keyboard::cancel_repeat(self);
        }
        selection::set_focus(
            &self.display,
            seat,
            &self.core,
            focused.map(|t| t.surface()),
        );
    }

    fn cursor_image(&mut self, _: &Seat<Self>, image: CursorImageStatus) {
        if self.cursor.set_status(image) {
            self.dirty = true;
        }
    }
}

impl smithay::wayland::tablet_manager::TabletSeatHandler for State {}

delegate_seat!(State);

#[cfg(test)]
mod tests;
