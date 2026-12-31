//! Logical keyboard seat, keybinding dispatch, XKB keymap and data device manager.
use crate::{
    display::{self, Peer, State},
    input::{FocusTarget, keyboard},
    proto::shortcuts_inhibit,
};
use qtile_core::{
    Core,
    command::Map,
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
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
        backend::ClientId,
        protocol::{
            wl_data_device::{self, WlDataDevice},
            wl_data_device_manager::{self, WlDataDeviceManager},
            wl_data_offer::{self, WlDataOffer},
            wl_data_source::{self, WlDataSource},
            wl_surface::WlSurface,
        },
    },
    utils::{IsAlive, SERIAL_COUNTER},
};
use std::{collections::BTreeSet, error::Error, os::fd::AsFd, sync::Mutex};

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
    pub(crate) general: qtile_config::GeneralConfig,
    pub(crate) keyboard: keyboard::KeyboardState,
    pub(crate) exclusive_layer: bool,
    pub(crate) last_time: u32,
    // Track devices directly: Smithay 0.7.1 keeps SeatData private and removes
    // wl_data_device only on release, leaking a device and seat ref on disconnect.
    data_devices: Vec<WlDataDevice>,
    touch_devices: BTreeSet<String>,
    clipboard_focus: Option<ClientId>,
    selection: Option<WlDataSource>,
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
        display.create_global::<State, WlDataDeviceManager, _>(3, ());
        Ok(Self {
            state,
            seat,
            keys: KeyMatcher::default(),
            general: qtile_config::GeneralConfig::default(),
            keyboard: keyboard::KeyboardState::default(),
            exclusive_layer: false,
            last_time: 0,
            data_devices: Vec::new(),
            touch_devices: BTreeSet::new(),
            clipboard_focus: None,
            selection: None,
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

    pub(crate) fn set_clipboard_focus(&mut self, dh: &DisplayHandle, focus: Option<ClientId>) {
        if focus.is_none() {
            self.keyboard.cancel_repeat_if_idle();
        }
        if self.clipboard_focus != focus {
            self.clipboard_focus = focus;
            self.send_selection(dh);
        }
    }

    fn set_selection(&mut self, dh: &DisplayHandle, source: Option<WlDataSource>) {
        let source = source.filter(Resource::is_alive);
        if let Some(old) = self.selection.as_ref()
            && source.as_ref().is_none_or(|new| new.id() != old.id())
        {
            old.cancelled();
        }
        self.selection = source;
        self.send_selection(dh);
    }

    fn send_selection(&mut self, dh: &DisplayHandle) {
        if self.selection.as_ref().is_some_and(|s| !s.is_alive()) {
            self.selection = None;
        }
        let Some(focus) = self.clipboard_focus.as_ref() else {
            return;
        };
        let mimes = self.selection.as_ref().and_then(|src| {
            src.data::<Mutex<Vec<String>>>()
                .and_then(|m| m.lock().ok())
                .map(|m| m.clone())
        });
        for device in &self.data_devices {
            let Ok(client) = dh.get_client(device.id()) else {
                continue;
            };
            if &client.id() != focus {
                continue;
            }
            match (&self.selection, &mimes) {
                (Some(src), Some(mimes)) => {
                    let Ok(offer) = client.create_resource::<WlDataOffer, _, State>(
                        dh,
                        device.version(),
                        src.downgrade(),
                    ) else {
                        continue;
                    };
                    device.data_offer(&offer);
                    for mime in mimes {
                        offer.offer(mime.clone());
                    }
                    device.selection(Some(&offer));
                }
                _ => device.selection(None),
            }
        }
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
    if let Some(keyboard) = state.seat.seat.get_keyboard()
        && keyboard
            .current_focus()
            .is_some_and(|t| !is_target_alive(&t))
    {
        keyboard.set_focus(state, None, SERIAL_COUNTER.next_serial());
        // Smithay 0.7.1 skips focus_changed when clearing focus.
        state.seat.set_clipboard_focus(&state.display, None);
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

/// Route one XKB-offset key event through Smithay, consuming bound press/release pairs.
pub(crate) fn handle_key(state: &mut State, keycode: Keycode, key_state: KeyState, time: u32) {
    let raw = keycode.raw();
    // Smithay subtracts 8 for wl_keyboard; evdev 0 (XKB 8) is KEY_RESERVED.
    if raw <= 8 {
        return;
    }
    clear_dead_focus(state);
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
                if state.seat.keys.on_release(raw) {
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
                if state.seat.exclusive_layer
                    || crate::proto::layer_shell::has_exclusive_keyboard(state)
                    || shortcuts_inhibit::is_inhibited(state)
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
                        state
                            .seat
                            .keys
                            .on_press_if(raw, mods, &name, false, |a| a.matches_layout(layout))
                    {
                        return FilterResult::Intercept((
                            mods,
                            actions.into_iter().cloned().collect(),
                        ));
                    }
                }
                FilterResult::Forward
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
    for action in actions {
        if !action.matches_layout(active_layout(&state.core)) {
            continue;
        }
        match action {
            KeyAction::Command {
                target, name, args, ..
            } => match state.dispatch_command(&target, &name, &args, &kwargs, false) {
                Ok((_, reload)) => {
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

    fn focus_changed(&mut self, _: &Seat<Self>, focused: Option<&FocusTarget>) {
        if !self.seat.keyboard.is_repeating() {
            keyboard::cancel_repeat(self);
        }
        let focus = focused.and_then(|t| {
            self.display
                .get_client(t.surface().id())
                .ok()
                .map(|c| c.id())
        });
        self.seat.set_clipboard_focus(&self.display, focus);
    }

    fn cursor_image(&mut self, _: &Seat<Self>, image: CursorImageStatus) {
        if self.cursor.set_status(image) {
            self.dirty = true;
        }
    }
}

impl smithay::wayland::tablet_manager::TabletSeatHandler for State {}

// shortcut: default selection and disabled drag, implement clipboard and DnD policy in Phase 2 protocol parity.
impl GlobalDispatch<WlDataDeviceManager, ()> for State {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WlDataDeviceManager>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }
}

impl Dispatch<WlDataDeviceManager, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &WlDataDeviceManager,
        request: wl_data_device_manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_data_device_manager::Request::CreateDataSource { id } => {
                init.init(id, Mutex::new(Vec::<String>::new()));
            }
            wl_data_device_manager::Request::GetDataDevice { id, seat } => {
                let device = init.init(id, ());
                if Seat::<Self>::from_resource(&seat).is_some() {
                    state.seat.data_devices.push(device);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &WlDataDevice,
        request: wl_data_device::Request,
        _: &(),
        dh: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let wl_data_device::Request::SetSelection { source, .. } = request {
            let focused = state.seat.seat.get_keyboard().is_some_and(|kb| {
                kb.current_focus().is_some_and(|t| {
                    t.surface().is_alive() && t.surface().id().same_client_as(&resource.id())
                })
            });
            if focused {
                state.seat.set_selection(dh, source);
            }
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, resource: &WlDataDevice, _: &()) {
        state.seat.data_devices.retain(|d| d.id() != resource.id());
    }
}

impl Dispatch<WlDataSource, Mutex<Vec<String>>> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlDataSource,
        request: wl_data_source::Request,
        data: &Mutex<Vec<String>>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let wl_data_source::Request::Offer { mime_type } = request
            && let Ok(mut mimes) = data.lock()
            && !mimes.contains(&mime_type)
        {
            mimes.push(mime_type);
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, resource: &WlDataSource, _: &Mutex<Vec<String>>) {
        if state
            .seat
            .selection
            .as_ref()
            .is_some_and(|s| s.id() == resource.id())
        {
            state.seat.selection = None;
            state.seat.send_selection(&state.display);
        }
    }
}

impl Dispatch<WlDataOffer, Weak<WlDataSource>> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlDataOffer,
        request: wl_data_offer::Request,
        source: &Weak<WlDataSource>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let wl_data_offer::Request::Receive { mime_type, fd } = request
            && let Ok(src) = source.upgrade()
            && src
                .data::<Mutex<Vec<String>>>()
                .and_then(|m| m.lock().ok())
                .is_some_and(|m| m.contains(&mime_type))
        {
            src.send(mime_type, fd.as_fd());
        }
    }
}

delegate_seat!(State);

#[cfg(test)]
mod tests;
