//! XKB rules application, grabbed-key repeat timer, and input device inventory.

use crate::{display::State, proto::shortcuts_inhibit, seat};
use calloop::{
    LoopHandle, RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use qtile_config::InputConfig;
use qtile_core::keys::{KeyAction, Modifiers};
use serde_json::{Map, Value, json};
use smithay::{
    backend::input::{Device, DeviceCapability},
    input::keyboard::{Keycode, XkbConfig, xkb},
    reexports::wayland_server::{Resource, backend::ObjectId},
};
use std::{collections::BTreeMap, time::Duration};

pub(crate) const DEFAULT_REPEAT_DELAY_MS: i32 = 600;
pub(crate) const DEFAULT_REPEAT_RATE_HZ: i32 = 25;
const MAX_XKB_FIELD_BYTES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InputDeviceInfo {
    pub(crate) id: String,
    pub(crate) type_key: &'static str,
    pub(crate) name: String,
    pub(crate) identifier: String,
}

pub(crate) struct KeyboardState {
    pub(crate) rules: BTreeMap<String, InputConfig>,
    pub(crate) devices: Vec<InputDeviceInfo>,
    applied_rule: Option<InputConfig>,
    custom_xkb: bool,
    keymap_gen: u64,
    rate: u32,
    delay_ms: u32,
    handle: Option<LoopHandle<'static, State>>,
    token: Option<RegistrationToken>,
    keycode: Option<Keycode>,
    mods: Modifiers,
    actions: Vec<KeyAction>,
    focus: Option<ObjectId>,
    repeating: bool,
}

impl Default for KeyboardState {
    fn default() -> Self {
        Self {
            rules: BTreeMap::new(),
            devices: Vec::new(),
            applied_rule: None,
            custom_xkb: false,
            keymap_gen: 0,
            rate: DEFAULT_REPEAT_RATE_HZ as u32,
            delay_ms: DEFAULT_REPEAT_DELAY_MS as u32,
            handle: None,
            token: None,
            keycode: None,
            mods: Modifiers::EMPTY,
            actions: Vec::new(),
            focus: None,
            repeating: false,
        }
    }
}

impl Drop for KeyboardState {
    fn drop(&mut self) {
        if !self.repeating
            && let (Some(handle), Some(token)) = (self.handle.as_ref(), self.token.take())
        {
            handle.remove(token);
        }
    }
}

impl KeyboardState {
    pub(crate) fn is_repeating(&self) -> bool {
        self.repeating
    }

    pub(crate) fn cancel_repeat(&mut self) {
        if !self.repeating
            && let (Some(handle), Some(token)) = (self.handle.as_ref(), self.token.take())
        {
            handle.remove(token);
        }
        self.token = None;
        self.keycode = None;
        self.actions.clear();
        self.focus = None;
    }

    #[cfg(test)]
    pub(crate) fn repeat_info(&self) -> (u32, u32) {
        (self.rate, self.delay_ms)
    }

    pub(crate) fn cancel_repeat_if_idle(&mut self) {
        if !self.repeating {
            self.cancel_repeat();
        }
    }
}

pub(crate) fn keymap_gen(state: &State) -> u64 {
    state.seat.keyboard.keymap_gen
}

pub(crate) fn is_modifier_keysym(raw: u32) -> bool {
    use xkb::keysyms;
    matches!(
        raw,
        keysyms::KEY_ISO_Level3_Shift
            | keysyms::KEY_ISO_Level5_Shift
            | keysyms::KEY_Mode_switch
            | keysyms::KEY_Num_Lock
            | keysyms::KEY_Shift_L..=keysyms::KEY_Hyper_R
    )
}

fn strip_ignored_mods(mods: Modifiers) -> Modifiers {
    mods.without(Modifiers::LOCK | Modifiers::MOD2)
}

fn repeat_interval(rate: u32) -> Duration {
    Duration::from_millis((1000 / u64::from(rate.max(1))).max(1))
}

fn clamp_i32(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

pub(crate) fn set_loop_handle(state: &mut State, handle: LoopHandle<'static, State>) {
    state.seat.keyboard.handle = Some(handle);
}

pub(crate) fn is_repeating_key(state: &State, keycode: Keycode) -> bool {
    state.seat.keyboard.keycode == Some(keycode)
}

pub(crate) fn cancel_repeat(state: &mut State) {
    state.seat.keyboard.cancel_repeat();
}

fn repeat_blocked(state: &State) -> bool {
    state.seat.keyboard.rate == 0
        || state.core.is_locked()
        || state.seat.exclusive_layer
        || crate::proto::layer_shell::has_exclusive_keyboard(state)
        || shortcuts_inhibit::is_inhibited(state)
}

pub(crate) fn arm_repeat(
    state: &mut State,
    keycode: Keycode,
    mods: Modifiers,
    actions: Vec<KeyAction>,
    expected_keymap_gen: u64,
) {
    cancel_repeat(state);
    let still_held = state
        .seat
        .seat
        .get_keyboard()
        .is_some_and(|kb| kb.pressed_keys().contains(&keycode));
    if actions.is_empty()
        || !still_held
        || state.seat.keyboard.keymap_gen != expected_keymap_gen
        || repeat_blocked(state)
    {
        return;
    }
    let focus = state
        .seat
        .seat
        .get_keyboard()
        .and_then(|kb| kb.current_focus().map(|s| s.surface().id()));
    let delay = Duration::from_millis(u64::from(state.seat.keyboard.delay_ms.max(1)));
    let token = state.seat.keyboard.handle.as_ref().and_then(|handle| {
        handle
            .insert_source(Timer::from_duration(delay), |_, _, state| {
                on_repeat_tick(state)
            })
            .ok()
    });
    let k = &mut state.seat.keyboard;
    k.token = token;
    k.keycode = Some(keycode);
    k.mods = strip_ignored_mods(mods);
    k.actions = actions;
    k.focus = focus;
}

fn on_repeat_tick(state: &mut State) -> TimeoutAction {
    let Some(keycode) = state.seat.keyboard.keycode else {
        state.seat.keyboard.cancel_repeat();
        return TimeoutAction::Drop;
    };
    let Some(kb) = state.seat.seat.get_keyboard() else {
        state.seat.keyboard.token = None;
        state.seat.keyboard.cancel_repeat();
        return TimeoutAction::Drop;
    };
    let prev_focus = state.seat.keyboard.focus.clone();
    let focus = kb.current_focus().map(|s| s.surface().id());
    let cur_mods = strip_ignored_mods(seat::to_modifiers(&kb.modifier_state()));
    if repeat_blocked(state)
        || !kb.pressed_keys().contains(&keycode)
        || focus != prev_focus
        || cur_mods != state.seat.keyboard.mods
    {
        // Returning Drop removes the source; clear token without removing it inside its callback.
        state.seat.keyboard.token = None;
        state.seat.keyboard.cancel_repeat();
        return TimeoutAction::Drop;
    }
    let actions = state.seat.keyboard.actions.clone();
    state.seat.keyboard.repeating = true;
    seat::run_actions(state, actions);
    state.seat.keyboard.repeating = false;
    let next_focus = state
        .seat
        .seat
        .get_keyboard()
        .and_then(|kb| kb.current_focus().map(|s| s.surface().id()));
    if state.seat.keyboard.keycode != Some(keycode)
        || repeat_blocked(state)
        || (prev_focus.is_some() && next_focus.is_none())
    {
        state.seat.keyboard.token = None;
        state.seat.keyboard.cancel_repeat();
        return TimeoutAction::Drop;
    }
    // Keep repeat alive across layout navigation commands that move focus between windows.
    state.seat.keyboard.focus = next_focus;
    TimeoutAction::ToDuration(repeat_interval(state.seat.keyboard.rate))
}

fn check_xkb_field(name: &str, value: Option<&str>) -> Result<(), String> {
    let Some(v) = value else {
        return Ok(());
    };
    if v.contains('\0') {
        return Err(format!("invalid XKB {name}: contains NUL byte"));
    }
    if v.len() > MAX_XKB_FIELD_BYTES {
        return Err(format!(
            "invalid XKB {name}: exceeds {MAX_XKB_FIELD_BYTES} bytes"
        ));
    }
    Ok(())
}

fn xkb_error(layout: Option<&str>, options: Option<&str>, variant: Option<&str>) -> String {
    format!(
        "failed to load XKB keymap: layout='{}' variant='{}' options='{}'",
        layout.unwrap_or(""),
        variant.unwrap_or(""),
        options.unwrap_or("")
    )
}

fn validate_xkb(
    layout: Option<&str>,
    options: Option<&str>,
    variant: Option<&str>,
) -> Result<(), String> {
    check_xkb_field("layout", layout)?;
    check_xkb_field("options", options)?;
    check_xkb_field("variant", variant)?;
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    xkb::Keymap::new_from_names(
        &ctx,
        "",
        "",
        layout.unwrap_or(""),
        variant.unwrap_or(""),
        options.map(str::to_owned),
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .map(|_| ())
    .ok_or_else(|| xkb_error(layout, options, variant))
}

fn select_keyboard_rule<'a>(
    rules: &'a BTreeMap<String, InputConfig>,
    devices: &[InputDeviceInfo],
) -> Option<&'a InputConfig> {
    devices
        .iter()
        .filter(|d| d.type_key == "type:keyboard")
        .find_map(|d| rules.get(&d.identifier))
        .or_else(|| rules.get("type:keyboard"))
        .or_else(|| rules.get("*"))
}

fn has_xkb_override(rule: &InputConfig) -> bool {
    rule.kb_layout.is_some() || rule.kb_variant.is_some() || rule.kb_options.is_some()
}

/// Compile-check the effective keyboard XKB rule without mutating live seat state.
pub(crate) fn validate_rules(
    rules: &BTreeMap<String, InputConfig>,
    devices: &[InputDeviceInfo],
) -> Result<(), String> {
    if let Some(rule) = select_keyboard_rule(rules, devices)
        && has_xkb_override(rule)
    {
        validate_xkb(
            rule.kb_layout.as_deref(),
            rule.kb_options.as_deref(),
            rule.kb_variant.as_deref(),
        )?;
    }
    Ok(())
}

/// Compile and install an XKB keymap, keeping the previous keymap intact on failure.
pub(crate) fn set_keymap(
    state: &mut State,
    layout: Option<&str>,
    options: Option<&str>,
    variant: Option<&str>,
) -> Result<(), String> {
    check_xkb_field("layout", layout)?;
    check_xkb_field("options", options)?;
    check_xkb_field("variant", variant)?;
    let Some(kb) = state.seat.seat.get_keyboard() else {
        return Err("no keyboard on seat".into());
    };
    let xkb = XkbConfig {
        rules: "",
        model: "",
        layout: layout.unwrap_or(""),
        variant: variant.unwrap_or(""),
        options: options.map(str::to_owned),
    };
    kb.set_xkb_config(state, xkb)
        .map_err(|_| xkb_error(layout, options, variant))?;
    cancel_repeat(state);
    state.seat.keyboard.keymap_gen = state.seat.keyboard.keymap_gen.wrapping_add(1);
    state.seat.keyboard.custom_xkb = true;
    Ok(())
}

fn restore_default_xkb(state: &mut State) -> Result<(), String> {
    if !state.seat.keyboard.custom_xkb {
        return Ok(());
    }
    if let Some(kb) = state.seat.seat.get_keyboard() {
        kb.set_xkb_config(state, XkbConfig::default())
            .map_err(|_| "failed to restore default XKB keymap".to_owned())?;
    }
    cancel_repeat(state);
    state.seat.keyboard.keymap_gen = state.seat.keyboard.keymap_gen.wrapping_add(1);
    state.seat.keyboard.custom_xkb = false;
    Ok(())
}

fn apply_rule(state: &mut State, rule: Option<&InputConfig>) -> Result<(), String> {
    if let Some(r) = rule {
        if has_xkb_override(r) {
            set_keymap(
                state,
                r.kb_layout.as_deref(),
                r.kb_options.as_deref(),
                r.kb_variant.as_deref(),
            )?;
        } else {
            restore_default_xkb(state)?;
        }
        state.seat.keyboard.rate = r.kb_repeat_rate;
        state.seat.keyboard.delay_ms = r.kb_repeat_delay.get();
    } else {
        restore_default_xkb(state)?;
        state.seat.keyboard.rate = DEFAULT_REPEAT_RATE_HZ as u32;
        state.seat.keyboard.delay_ms = DEFAULT_REPEAT_DELAY_MS as u32;
    }
    if let Some(kb) = state.seat.seat.get_keyboard() {
        kb.change_repeat_info(
            clamp_i32(state.seat.keyboard.rate),
            clamp_i32(state.seat.keyboard.delay_ms),
        );
    }
    Ok(())
}

/// Apply `[input]` keyboard rules on startup or reload, keeping the prior keymap on error.
pub(crate) fn apply_rules(
    state: &mut State,
    rules: BTreeMap<String, InputConfig>,
) -> Result<(), String> {
    let selected = select_keyboard_rule(&rules, &state.seat.keyboard.devices).cloned();
    let res = apply_rule(state, selected.as_ref());
    if res.is_ok() {
        state.seat.keyboard.rules = rules;
        state.seat.keyboard.applied_rule = selected;
    }
    res
}

fn reconcile_keyboard_rule(state: &mut State) {
    let next =
        select_keyboard_rule(&state.seat.keyboard.rules, &state.seat.keyboard.devices).cloned();
    if next == state.seat.keyboard.applied_rule {
        return;
    }
    match apply_rule(state, next.as_ref()) {
        Ok(()) => state.seat.keyboard.applied_rule = next,
        Err(err) => eprintln!("qtile: {err}"),
    }
}

fn sanitize_name(raw: &str) -> String {
    if raw == " " || raw.chars().any(char::is_control) {
        "_".to_owned()
    } else {
        raw.to_owned()
    }
}

fn device_type_key<D: Device>(device: &D) -> Option<&'static str> {
    [
        (DeviceCapability::Keyboard, "type:keyboard"),
        (DeviceCapability::Pointer, "type:pointer"),
        (DeviceCapability::Touch, "type:touch"),
        (DeviceCapability::TabletTool, "type:tablet"),
        (DeviceCapability::TabletPad, "type:tablet_pad"),
        (DeviceCapability::Switch, "type:switch"),
    ]
    .into_iter()
    .find_map(|(cap, key)| device.has_capability(cap).then_some(key))
}

pub(crate) fn record_device<D: Device>(state: &mut State, device: &D) {
    let Some(type_key) = device_type_key(device) else {
        return;
    };
    let id = device.id();
    let name = sanitize_name(&device.name());
    let (vendor, product) = device.usb_id().unwrap_or((0, 0));
    let identifier = format!("{vendor}:{product}:{name}");
    let info = InputDeviceInfo {
        id: id.clone(),
        type_key,
        name,
        identifier,
    };
    if let Some(existing) = state.seat.keyboard.devices.iter_mut().find(|d| d.id == id) {
        *existing = info;
    } else {
        state.seat.keyboard.devices.push(info);
    }
    if type_key == "type:keyboard" {
        reconcile_keyboard_rule(state);
    }
}

pub(crate) fn remove_device<D: Device>(state: &mut State, device: &D) {
    let id = device.id();
    let was_keyboard = state
        .seat
        .keyboard
        .devices
        .iter()
        .any(|d| d.id == id && d.type_key == "type:keyboard");
    state.seat.keyboard.devices.retain(|d| d.id != id);
    if was_keyboard {
        reconcile_keyboard_rule(state);
    }
}

/// Format tracked input devices as `dict[str, list[dict[str, str]]]` matching `core.get_inputs`.
pub(crate) fn inputs_json(state: &State) -> Value {
    let mut grouped: BTreeMap<&'static str, Vec<Value>> = BTreeMap::new();
    for dev in &state.seat.keyboard.devices {
        grouped
            .entry(dev.type_key)
            .or_default()
            .push(json!({"name": dev.name, "identifier": dev.identifier}));
    }
    let mut obj = Map::new();
    for (k, v) in grouped {
        obj.insert(k.to_owned(), Value::Array(v));
    }
    Value::Object(obj)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::{
        display::{self, State, step},
        ipc,
        seat::{self, SeatEvent},
    };
    use calloop::EventLoop;
    use qtile_core::{
        Core, Event, LockState, OutputSize,
        command::Target,
        keys::{KeyAction, KeyCombo, KeyMatcher, Modifiers},
        layout::Layout,
    };
    use qtile_ipc::{Reply, Request, Status};
    use rustix::fs::{MemfdFlags, memfd_create};
    use smithay::{
        backend::input::{Device, DeviceCapability, KeyState},
        input::keyboard::Layout as XkbLayout,
        reexports::{
            wayland_protocols::{
                wp::keyboard_shortcuts_inhibit::zv1::client::{
                    zwp_keyboard_shortcuts_inhibit_manager_v1 as inhibit_mgr,
                    zwp_keyboard_shortcuts_inhibitor_v1 as inhibitor_proto,
                },
                xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
            },
            wayland_server::Display,
        },
    };
    use std::{
        error::Error,
        fs::File,
        io::Write,
        num::NonZeroU32,
        os::{fd::AsFd, unix::net::UnixStream},
        path::PathBuf,
        time::{Duration, Instant},
    };
    use wayland_client::{
        Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop,
        protocol::{
            wl_buffer, wl_compositor, wl_keyboard, wl_registry, wl_seat, wl_shm, wl_shm_pool,
            wl_surface,
        },
    };

    type TestResult = Result<(), Box<dyn Error>>;
    const KEY_Y: u32 = 21;
    const KEY_A: u32 = 30;
    const KEY_CTRL: u32 = 29;
    const KEY_B: u32 = 48;
    const KEY_ALT: u32 = 56;
    const KEY_SPACE: u32 = 57;
    const KEY_CAPS: u32 = 58;
    const KEY_NUMLOCK: u32 = 69;

    struct FakeDev {
        id: &'static str,
        name: &'static str,
        cap: DeviceCapability,
        usb: Option<(u32, u32)>,
    }

    impl PartialEq for FakeDev {
        fn eq(&self, other: &Self) -> bool {
            self.id == other.id
        }
    }
    impl Eq for FakeDev {}
    impl std::hash::Hash for FakeDev {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            self.id.hash(state);
        }
    }
    impl Device for FakeDev {
        fn id(&self) -> String {
            self.id.into()
        }
        fn name(&self) -> String {
            self.name.into()
        }
        fn has_capability(&self, cap: DeviceCapability) -> bool {
            self.cap == cap
        }
        fn usb_id(&self) -> Option<(u32, u32)> {
            self.usb
        }
        fn syspath(&self) -> Option<PathBuf> {
            None
        }
    }

    #[derive(Default)]
    struct ClientProbe {
        comp: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        seat: Option<wl_seat::WlSeat>,
        wm: Option<xdg_wm_base::XdgWmBase>,
        inhibit_mgr: Option<inhibit_mgr::ZwpKeyboardShortcutsInhibitManagerV1>,
        serials: Vec<u32>,
        keymap_count: usize,
        repeat: Option<(i32, i32)>,
        keys: Vec<(u32, bool)>,
        inhibit_events: Vec<bool>,
        sync_done: bool,
    }

    delegate_noop!(ClientProbe: ignore wl_compositor::WlCompositor);
    delegate_noop!(ClientProbe: ignore wl_shm::WlShm);
    delegate_noop!(ClientProbe: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(ClientProbe: ignore wl_buffer::WlBuffer);
    delegate_noop!(ClientProbe: ignore wl_surface::WlSurface);
    delegate_noop!(ClientProbe: ignore wl_seat::WlSeat);
    delegate_noop!(ClientProbe: ignore xdg_toplevel::XdgToplevel);
    delegate_noop!(ClientProbe: ignore inhibit_mgr::ZwpKeyboardShortcutsInhibitManagerV1);

    impl Dispatch<wayland_client::protocol::wl_callback::WlCallback, ()> for ClientProbe {
        fn event(
            s: &mut Self,
            _: &wayland_client::protocol::wl_callback::WlCallback,
            ev: wayland_client::protocol::wl_callback::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if matches!(
                ev,
                wayland_client::protocol::wl_callback::Event::Done { .. }
            ) {
                s.sync_done = true;
            }
        }
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for ClientProbe {
        fn event(
            s: &mut Self,
            r: &wl_registry::WlRegistry,
            ev: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = ev
            {
                match interface.as_str() {
                    "wl_compositor" => s.comp = Some(r.bind(name, version.min(6), qh, ())),
                    "wl_shm" => s.shm = Some(r.bind(name, 1, qh, ())),
                    "wl_seat" => s.seat = Some(r.bind(name, version.min(5), qh, ())),
                    "xdg_wm_base" => s.wm = Some(r.bind(name, version.min(6), qh, ())),
                    "zwp_keyboard_shortcuts_inhibit_manager_v1" => {
                        s.inhibit_mgr = Some(r.bind(name, 1, qh, ()));
                    }
                    _ => {}
                }
            }
        }
    }
    impl Dispatch<xdg_wm_base::XdgWmBase, ()> for ClientProbe {
        fn event(
            _: &mut Self,
            wm: &xdg_wm_base::XdgWmBase,
            ev: xdg_wm_base::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_wm_base::Event::Ping { serial } = ev {
                wm.pong(serial);
            }
        }
    }
    impl Dispatch<xdg_surface::XdgSurface, ()> for ClientProbe {
        fn event(
            s: &mut Self,
            xdg: &xdg_surface::XdgSurface,
            ev: xdg_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_surface::Event::Configure { serial } = ev {
                s.serials.push(serial);
                xdg.ack_configure(serial);
            }
        }
    }
    impl Dispatch<wl_keyboard::WlKeyboard, ()> for ClientProbe {
        fn event(
            s: &mut Self,
            _: &wl_keyboard::WlKeyboard,
            ev: wl_keyboard::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match ev {
                wl_keyboard::Event::Keymap { .. } => s.keymap_count += 1,
                wl_keyboard::Event::RepeatInfo { rate, delay } => s.repeat = Some((rate, delay)),
                wl_keyboard::Event::Key {
                    key,
                    state: WEnum::Value(st),
                    ..
                } => s.keys.push((key, st == wl_keyboard::KeyState::Pressed)),
                _ => {}
            }
        }
    }
    impl Dispatch<inhibitor_proto::ZwpKeyboardShortcutsInhibitorV1, ()> for ClientProbe {
        fn event(
            s: &mut Self,
            _: &inhibitor_proto::ZwpKeyboardShortcutsInhibitorV1,
            ev: inhibitor_proto::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match ev {
                inhibitor_proto::Event::Active => s.inhibit_events.push(true),
                inhibitor_proto::Event::Inactive => s.inhibit_events.push(false),
                _ => {}
            }
        }
    }

    struct Client {
        conn: Connection,
        queue: EventQueue<ClientProbe>,
        qh: QueueHandle<ClientProbe>,
        probe: ClientProbe,
        _kb: wl_keyboard::WlKeyboard,
        surf: wl_surface::WlSurface,
        _xdg: xdg_surface::XdgSurface,
        _top: xdg_toplevel::XdgToplevel,
        _pool: wl_shm_pool::WlShmPool,
        _buf: wl_buffer::WlBuffer,
    }

    impl Client {
        fn map(
            display: &mut Display<State>,
            state: &mut State,
            title: &str,
        ) -> Result<Self, Box<dyn Error>> {
            let (server_end, client_end) = UnixStream::pair()?;
            let mut dh = display.handle();
            state.insert_peer(&mut dh, server_end)?;
            let conn = Connection::from_socket(client_end)?;
            let mut queue = conn.new_event_queue();
            let qh = queue.handle();
            let mut probe = ClientProbe::default();
            conn.display().get_registry(&qh, ());
            roundtrip(&conn, &mut queue, &qh, &mut probe, display, state)?;
            let kb = probe.seat.as_ref().unwrap().get_keyboard(&qh, ());
            let fd = memfd_create("qtile-kb-test", MemfdFlags::CLOEXEC)?;
            let mut file = File::from(fd);
            file.write_all(&[0u8; 16])?;
            let pool = probe
                .shm
                .as_ref()
                .unwrap()
                .create_pool(file.as_fd(), 16, &qh, ());
            let buf = pool.create_buffer(0, 2, 2, 8, wl_shm::Format::Argb8888, &qh, ());
            let surf = probe.comp.as_ref().unwrap().create_surface(&qh, ());
            let xdg = probe.wm.as_ref().unwrap().get_xdg_surface(&surf, &qh, ());
            let top = xdg.get_toplevel(&qh, ());
            top.set_title(title.into());
            surf.commit();
            roundtrip(&conn, &mut queue, &qh, &mut probe, display, state)?;
            surf.attach(Some(&buf), 0, 0);
            surf.commit();
            roundtrip(&conn, &mut queue, &qh, &mut probe, display, state)?;
            Ok(Self {
                conn,
                queue,
                qh,
                probe,
                _kb: kb,
                surf,
                _xdg: xdg,
                _top: top,
                _pool: pool,
                _buf: buf,
            })
        }

        fn sync(&mut self, display: &mut Display<State>, state: &mut State) -> TestResult {
            roundtrip(
                &self.conn,
                &mut self.queue,
                &self.qh,
                &mut self.probe,
                display,
                state,
            )
        }
    }

    fn roundtrip(
        conn: &Connection,
        queue: &mut EventQueue<ClientProbe>,
        qh: &QueueHandle<ClientProbe>,
        probe: &mut ClientProbe,
        display: &mut Display<State>,
        state: &mut State,
    ) -> TestResult {
        probe.sync_done = false;
        let _cb = conn.display().sync(qh, ());
        for _ in 0..8 {
            conn.flush()?;
            step(display, state)?;
            let _ = queue.dispatch_pending(probe)?;
            if let Some(guard) = conn.prepare_read() {
                let _ = guard.read();
            }
            let _ = queue.dispatch_pending(probe)?;
            if probe.sync_done {
                return Ok(());
            }
        }
        Err("wayland test roundtrip did not complete".into())
    }

    fn cmd(target: Target, name: &str) -> KeyAction {
        KeyAction::Command {
            target,
            name: name.into(),
            args: Vec::new(),
            when_layouts: Vec::new(),
        }
    }

    fn setup(keys: KeyMatcher<KeyAction>) -> Result<(Display<State>, State), Box<dyn Error>> {
        let size = OutputSize::new(800, 600).unwrap();
        let cols = NonZeroU32::new(2).unwrap();
        let core = Core::with_groups(
            size,
            [(
                "a".into(),
                vec![
                    Layout::max(true, 0, [0; 4]),
                    Layout::columns(cols, 2, 0, [0; 4], [0; 4]),
                ],
                0,
            )],
        )
        .unwrap();
        let (display, mut state) = display::tests::setup_with(core, None);
        state.seat.keys = keys;
        Ok((display, state))
    }

    fn send(state: &mut State, evdev: u32, pressed: bool, time: u32) {
        let ks = if pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        };
        seat::handle_key(state, Keycode::new(evdev + 8), ks, time);
    }

    fn core_ipc(state: &mut State, name: &str, args: Vec<Value>) -> Result<Reply, Box<dyn Error>> {
        let req = Request(
            vec![("core".into(), None)],
            name.into(),
            args,
            Map::new(),
            true,
        );
        match ipc::dispatch(state, req) {
            qtile_ipc::server::RequestAction::Reply(reply) => Ok(reply),
            _ => Err("unexpected deferred reply".into()),
        }
    }

    fn pump_for(
        events: &mut EventLoop<'static, State>,
        state: &mut State,
        dur: Duration,
    ) -> TestResult {
        let end = Instant::now() + dur;
        while Instant::now() < end {
            let left = end.saturating_duration_since(Instant::now());
            events.dispatch(Some(left), state)?;
        }
        Ok(())
    }

    fn kb_rule(layout: Option<&str>, rate: u32, delay: u32) -> BTreeMap<String, InputConfig> {
        let mut rules = BTreeMap::new();
        rules.insert(
            "type:keyboard".into(),
            InputConfig {
                kb_layout: layout.map(str::to_owned),
                kb_repeat_rate: rate,
                kb_repeat_delay: NonZeroU32::new(delay).unwrap(),
                ..InputConfig::default()
            },
        );
        rules
    }

    #[test]
    fn invalid_keymap_keeps_prior_and_reload_rejects_atomically() -> TestResult {
        let (mut display, mut state) = setup(KeyMatcher::default())?;
        let mut c = Client::map(&mut display, &mut state, "one")?;
        let initial_keymaps = c.probe.keymap_count;

        for bad in [
            Some("nonexistent-qtile-layout"),
            Some("us\0de"),
            Some(&"a".repeat(80)),
            Some(&"a".repeat(MAX_XKB_FIELD_BYTES + 1)),
        ] {
            let Reply(status, msg) = core_ipc(&mut state, "set_keymap", vec![json!(bad)])?;
            assert_eq!(status, Status::CommandError);
            if bad.is_some_and(|s| s.len() > 64 && s.len() <= MAX_XKB_FIELD_BYTES) {
                assert_eq!(msg, json!("failed to load XKB keymap"));
            }
        }
        c.sync(&mut display, &mut state)?;
        assert_eq!(c.probe.keymap_count, initial_keymaps);
        send(&mut state, KEY_Y, true, 1);
        send(&mut state, KEY_Y, false, 2);
        c.sync(&mut display, &mut state)?;
        assert_eq!(c.probe.keys, [(KEY_Y, true), (KEY_Y, false)]);

        let bad_cfg = qtile_config::parse(
            "[[screen]]\nwidth=800\nheight=600\n[[group]]\nname='g'\n[[layout]]\ntype='max'\n\
            [input.'type:keyboard']\nkb_layout='nonexistent-qtile-layout'\nkb_repeat_rate=40\n",
        )?;
        let prepared = crate::reload::prepare(bad_cfg, None)?;
        assert!(state.apply_reload(Ok(prepared)).is_err());
        assert_eq!(
            state.core.active_group().map(|g| g.name.as_str()),
            Some("a")
        );
        assert_eq!(state.seat.keyboard.rate, DEFAULT_REPEAT_RATE_HZ as u32);
        Ok(())
    }

    #[test]
    fn multi_layout_switch_caps_num_ignored_and_ipc_locked_gate() -> TestResult {
        let base = Modifiers::CONTROL | Modifiers::MOD1;
        let keys = KeyMatcher::new([
            (
                KeyCombo::new(base, "y"),
                vec![cmd(Target::Root, "next_layout")],
            ),
            (
                KeyCombo::new(base, "z"),
                vec![cmd(Target::Root, "prev_layout")],
            ),
            (
                KeyCombo::new(base, "b"),
                vec![cmd(Target::Root, "next_layout")],
            ),
            (
                KeyCombo::new(base | Modifiers::SHIFT, "b"),
                vec![cmd(Target::Root, "prev_layout")],
            ),
        ]);
        let (mut display, mut state) = setup(keys)?;
        let mut c = Client::map(&mut display, &mut state, "one")?;
        let before_km = c.probe.keymap_count;

        let Reply(status, _) = core_ipc(
            &mut state,
            "set_keymap",
            vec![json!("us,de"), json!(""), json!("")],
        )?;
        assert_eq!(status, Status::Success);
        c.sync(&mut display, &mut state)?;
        assert!(c.probe.keymap_count > before_km);

        // Layout 0 (us): KEY_Y matches "y" (next_layout).
        send(&mut state, KEY_CTRL, true, 1);
        send(&mut state, KEY_ALT, true, 2);
        send(&mut state, KEY_Y, true, 3);
        send(&mut state, KEY_Y, false, 4);
        assert_eq!(state.core.layout_index(), 1);

        // Layout 1 (de): KEY_Y matches level-0 "z" (prev_layout).
        let kb = state.seat.seat.get_keyboard().unwrap();
        kb.with_xkb_state(&mut state, |mut ctx| ctx.set_layout(XkbLayout(1)));
        send(&mut state, KEY_Y, true, 5);
        send(&mut state, KEY_Y, false, 6);
        assert_eq!(state.core.layout_index(), 0);

        // CapsLock and NumLock are ignored on grabbed keys.
        send(&mut state, KEY_CAPS, true, 7);
        send(&mut state, KEY_CAPS, false, 8);
        send(&mut state, KEY_NUMLOCK, true, 9);
        send(&mut state, KEY_NUMLOCK, false, 10);
        c.probe.keys.clear();
        send(&mut state, KEY_B, true, 11);
        send(&mut state, KEY_B, false, 12);
        c.sync(&mut display, &mut state)?;
        assert_eq!(state.core.layout_index(), 1);
        assert!(c.probe.keys.iter().all(|&(k, _)| k != KEY_B));
        send(&mut state, KEY_ALT, false, 13);
        send(&mut state, KEY_CTRL, false, 14);

        // [input] rules apply repeat_info, track devices, and restore defaults when removed.
        apply_rules(&mut state, kb_rule(Some("us"), 30, 250))?;
        c.sync(&mut display, &mut state)?;
        assert_eq!(c.probe.repeat, Some((30, 250)));
        let dev_kb = FakeDev {
            id: "k1",
            name: "Board\n1",
            cap: DeviceCapability::Keyboard,
            usb: Some((1, 2)),
        };
        let dev_ptr = FakeDev {
            id: "p1",
            name: "Mouse",
            cap: DeviceCapability::Pointer,
            usb: Some((3, 4)),
        };
        record_device(&mut state, &dev_kb);
        record_device(&mut state, &dev_ptr);
        let Reply(status, val) = core_ipc(&mut state, "get_inputs", vec![])?;
        assert_eq!(status, Status::Success);
        assert_eq!(
            val,
            json!({
                "type:keyboard": [{"name": "_", "identifier": "1:2:_"}],
                "type:pointer": [{"name": "Mouse", "identifier": "3:4:Mouse"}],
            })
        );
        apply_rules(&mut state, BTreeMap::new())?;
        c.sync(&mut display, &mut state)?;
        assert_eq!(
            c.probe.repeat,
            Some((DEFAULT_REPEAT_RATE_HZ, DEFAULT_REPEAT_DELAY_MS))
        );

        // Lock gate rejects both core.set_keymap and core.get_inputs.
        state.core.handle(Event::SessionLock(LockState::Locked));
        for name in ["set_keymap", "get_inputs"] {
            let Reply(status, msg) = core_ipc(&mut state, name, vec![])?;
            assert_eq!(status, Status::CommandError);
            assert!(msg.to_string().contains("locked"), "{msg}");
        }
        Ok(())
    }

    #[test]
    fn repeat_timer_fires_and_cancels_on_release_focus_exclusive_inhibit_and_lock() -> TestResult {
        let base = Modifiers::CONTROL | Modifiers::MOD1;
        let keys = KeyMatcher::new([(
            KeyCombo::new(base, "space"),
            vec![cmd(Target::Root, "next_layout")],
        )]);
        let (mut display, mut state) = setup(keys)?;
        let mut events = EventLoop::<State>::try_new()?;
        set_loop_handle(&mut state, events.handle());
        apply_rules(&mut state, kb_rule(None, 50, 20))?;
        let mut c = Client::map(&mut display, &mut state, "one")?;

        let mut t = 1u32;
        send(&mut state, KEY_CTRL, true, t);
        t += 1;
        send(&mut state, KEY_ALT, true, t);
        t += 1;
        // Count transitions with an odd period so >= 2 repeats are unmistakable.
        let mut ticks = 0usize;
        let mut last = state.core.layout_index();
        send(&mut state, KEY_SPACE, true, t);
        t += 1;
        assert_ne!(state.core.layout_index(), last);
        last = state.core.layout_index();
        let end = Instant::now() + Duration::from_millis(120);
        while Instant::now() < end && ticks < 2 {
            events.dispatch(Some(Duration::from_millis(10)), &mut state)?;
            if state.core.layout_index() != last {
                last = state.core.layout_index();
                ticks += 1;
            }
        }
        assert!(ticks >= 2, "expected repeat ticks >= 2, got {ticks}");

        // 1. Release cancels repeat.
        send(&mut state, KEY_SPACE, false, t);
        t += 1;
        assert!(state.seat.keyboard.keycode.is_none());
        let after = state.core.layout_index();
        pump_for(&mut events, &mut state, Duration::from_millis(50))?;
        assert_eq!(state.core.layout_index(), after);

        // 2. Host focus loss cancels repeat.
        send(&mut state, KEY_SPACE, true, t);
        t += 1;
        assert!(state.seat.keyboard.keycode.is_some());
        seat::handle_event(&mut state, SeatEvent::FocusLost);
        assert!(state.seat.keyboard.keycode.is_none());

        // 3. Exclusive layer cancels repeat and forwards grabbed presses.
        send(&mut state, KEY_CTRL, true, t);
        t += 1;
        send(&mut state, KEY_ALT, true, t);
        t += 1;
        send(&mut state, KEY_SPACE, true, t);
        t += 1;
        assert!(state.seat.keyboard.keycode.is_some());
        state.seat.exclusive_layer = true;
        pump_for(&mut events, &mut state, Duration::from_millis(50))?;
        assert!(state.seat.keyboard.keycode.is_none());
        send(&mut state, KEY_SPACE, false, t);
        t += 1;
        c.probe.keys.clear();
        send(&mut state, KEY_SPACE, true, t);
        t += 1;
        send(&mut state, KEY_SPACE, false, t);
        t += 1;
        c.sync(&mut display, &mut state)?;
        assert!(c.probe.keys.contains(&(KEY_SPACE, true)));
        state.seat.exclusive_layer = false;

        // 4. Activating a shortcut inhibitor on the focused surface cancels repeat.
        send(&mut state, KEY_SPACE, true, t);
        t += 1;
        assert!(state.seat.keyboard.keycode.is_some());
        let inh = c.probe.inhibit_mgr.as_ref().unwrap().inhibit_shortcuts(
            &c.surf,
            c.probe.seat.as_ref().unwrap(),
            &c.qh,
            (),
        );
        c.sync(&mut display, &mut state)?;
        assert_eq!(c.probe.inhibit_events, [true]);
        assert!(state.seat.keyboard.keycode.is_none());
        inh.destroy();
        c.sync(&mut display, &mut state)?;
        send(&mut state, KEY_SPACE, false, t);
        t += 1;

        // 5. Session lock cancels repeat.
        send(&mut state, KEY_SPACE, true, t);
        assert!(state.seat.keyboard.keycode.is_some());
        state.core.handle(Event::SessionLock(LockState::Locked));
        pump_for(&mut events, &mut state, Duration::from_millis(50))?;
        assert!(state.seat.keyboard.keycode.is_none());
        Ok(())
    }

    #[test]
    fn shortcut_inhibitor_forwards_only_to_focused_unlocked_surface() -> TestResult {
        let base = Modifiers::CONTROL | Modifiers::MOD1;
        let keys = KeyMatcher::new([(
            KeyCombo::new(base, "space"),
            vec![cmd(Target::Root, "next_layout")],
        )]);
        let (mut display, mut state) = setup(keys)?;
        let mut c1 = Client::map(&mut display, &mut state, "one")?;
        let mut c2 = Client::map(&mut display, &mut state, "two")?;
        let inh = c2.probe.inhibit_mgr.as_ref().unwrap().inhibit_shortcuts(
            &c2.surf,
            c2.probe.seat.as_ref().unwrap(),
            &c2.qh,
            (),
        );
        c2.sync(&mut display, &mut state)?;
        assert_eq!(c2.probe.inhibit_events, [true]);

        // Focused c2 with active inhibitor receives grabbed key; layout stays unchanged.
        c2.probe.keys.clear();
        send(&mut state, KEY_CTRL, true, 1);
        send(&mut state, KEY_ALT, true, 2);
        send(&mut state, KEY_SPACE, true, 3);
        send(&mut state, KEY_SPACE, false, 4);
        c2.sync(&mut display, &mut state)?;
        assert_eq!(state.core.layout_index(), 0);
        assert!(c2.probe.keys.contains(&(KEY_SPACE, true)));
        assert!(c2.probe.keys.contains(&(KEY_SPACE, false)));

        // Unfocused c2 inhibitor must not bypass grabs while c1 is focused.
        let focus_effects = state.core.handle(Event::Focus {
            window: qtile_core::WindowId(1),
            warp: false,
        });
        crate::xdg::apply(&mut state, &focus_effects);
        c1.probe.keys.clear();
        send(&mut state, KEY_SPACE, true, 5);
        send(&mut state, KEY_SPACE, false, 6);
        c1.sync(&mut display, &mut state)?;
        assert_eq!(state.core.layout_index(), 1);
        assert!(c1.probe.keys.iter().all(|&(k, _)| k != KEY_SPACE));

        // Locking disables inhibition and prevents new inhibitors from activating.
        state.core.handle(Event::SessionLock(LockState::Locked));
        assert!(!shortcuts_inhibit::is_inhibited(&state));
        let c1_inh = c1.probe.inhibit_mgr.as_ref().unwrap().inhibit_shortcuts(
            &c1.surf,
            c1.probe.seat.as_ref().unwrap(),
            &c1.qh,
            (),
        );
        c1.sync(&mut display, &mut state)?;
        assert!(c1.probe.inhibit_events.is_empty());
        c1_inh.destroy();
        state.core.handle(Event::SessionLock(LockState::Unlocked));

        // Destroying c2's inhibitor restores compositor grabs on c2.
        let focus_effects = state.core.handle(Event::Focus {
            window: qtile_core::WindowId(2),
            warp: false,
        });
        crate::xdg::apply(&mut state, &focus_effects);
        inh.destroy();
        c2.sync(&mut display, &mut state)?;
        c2.probe.keys.clear();
        send(&mut state, KEY_SPACE, true, 7);
        send(&mut state, KEY_SPACE, false, 8);
        c2.sync(&mut display, &mut state)?;
        assert_eq!(state.core.layout_index(), 0);
        assert!(c2.probe.keys.iter().all(|&(k, _)| k != KEY_SPACE));
        Ok(())
    }

    #[test]
    fn device_hotplug_preserves_precedence_and_runtime_keymap() -> TestResult {
        let (mut display, mut state) = setup(KeyMatcher::default())?;
        let mut c = Client::map(&mut display, &mut state, "one")?;

        // (b) Attaching a keyboard with no [input] rules keeps runtime core.set_keymap.
        let Reply(status, _) = core_ipc(
            &mut state,
            "set_keymap",
            vec![json!("us,de"), json!(""), json!("")],
        )?;
        assert_eq!(status, Status::Success);
        c.sync(&mut display, &mut state)?;
        let km_before = c.probe.keymap_count;
        let generic = FakeDev {
            id: "k-gen",
            name: "Generic",
            cap: DeviceCapability::Keyboard,
            usb: Some((1, 1)),
        };
        record_device(&mut state, &generic);
        c.sync(&mut display, &mut state)?;
        assert_eq!(c.probe.keymap_count, km_before);
        let kb = state.seat.seat.get_keyboard().unwrap();
        let layouts = kb.with_xkb_state(&mut state, |ctx| {
            ctx.xkb().lock().unwrap().layouts().count()
        });
        assert_eq!(layouts, 2);
        remove_device(&mut state, &generic);

        // (a) Secondary generic keyboard attach keeps the device-specific rule active.
        let mut rules = kb_rule(Some("us"), 20, 400);
        rules.insert(
            "9:9:Special".into(),
            InputConfig {
                kb_layout: Some("us,ro".into()),
                kb_repeat_rate: 45,
                kb_repeat_delay: NonZeroU32::new(150).unwrap(),
                ..InputConfig::default()
            },
        );
        apply_rules(&mut state, rules)?;
        let special = FakeDev {
            id: "k-spec",
            name: "Special",
            cap: DeviceCapability::Keyboard,
            usb: Some((9, 9)),
        };
        record_device(&mut state, &special);
        c.sync(&mut display, &mut state)?;
        assert_eq!(c.probe.repeat, Some((45, 150)));
        let km_spec = c.probe.keymap_count;
        record_device(&mut state, &generic);
        c.sync(&mut display, &mut state)?;
        assert_eq!(c.probe.repeat, Some((45, 150)));
        assert_eq!(c.probe.keymap_count, km_spec);

        // (c) Unplugging the device-specific keyboard falls back to the generic rule.
        remove_device(&mut state, &special);
        c.sync(&mut display, &mut state)?;
        assert_eq!(c.probe.repeat, Some((20, 400)));
        assert!(c.probe.keymap_count > km_spec);
        Ok(())
    }

    #[test]
    fn unbound_key_cancels_repeat_and_keymap_or_focus_loss_suppresses_arm() -> TestResult {
        let base = Modifiers::CONTROL | Modifiers::MOD1;
        let keys = KeyMatcher::new([
            (
                KeyCombo::new(base, "space"),
                vec![cmd(Target::Root, "next_layout")],
            ),
            (
                KeyCombo::new(base, "y"),
                vec![KeyAction::Command {
                    target: Target::Core,
                    name: "set_keymap".into(),
                    args: vec![json!("us,de"), json!(""), json!("")],
                    when_layouts: Vec::new(),
                }],
            ),
        ]);
        let (mut display, mut state) = setup(keys)?;
        let events = EventLoop::<State>::try_new()?;
        set_loop_handle(&mut state, events.handle());
        apply_rules(&mut state, kb_rule(None, 50, 20))?;
        let _c = Client::map(&mut display, &mut state, "one")?;

        // Pressing a non-modifier unbound key cancels active repeat; CapsLock does not.
        send(&mut state, KEY_CTRL, true, 1);
        send(&mut state, KEY_ALT, true, 2);
        send(&mut state, KEY_SPACE, true, 3);
        assert!(state.seat.keyboard.keycode.is_some());
        send(&mut state, KEY_CAPS, true, 4);
        send(&mut state, KEY_CAPS, false, 5);
        assert!(state.seat.keyboard.keycode.is_some());
        send(&mut state, KEY_A, true, 6);
        assert!(state.seat.keyboard.keycode.is_none());
        send(&mut state, KEY_A, false, 7);
        send(&mut state, KEY_SPACE, false, 8);

        // run_actions changing keymap suppresses re-arming repeat.
        send(&mut state, KEY_Y, true, 9);
        assert!(state.seat.keyboard.keycode.is_none());
        send(&mut state, KEY_Y, false, 10);

        // arm_repeat skips re-arming when held keys were cleared (e.g. by focus_lost).
        let km_gen = keymap_gen(&state);
        seat::handle_event(&mut state, SeatEvent::FocusLost);
        arm_repeat(
            &mut state,
            Keycode::new(KEY_SPACE + 8),
            base,
            vec![cmd(Target::Root, "next_layout")],
            km_gen,
        );
        assert!(state.seat.keyboard.keycode.is_none());
        Ok(())
    }
}
