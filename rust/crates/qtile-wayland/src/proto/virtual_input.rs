//! Virtual keyboard (`zwp_virtual_keyboard_manager_v1` v1) and virtual pointer
//! (`zwlr_virtual_pointer_manager_v1` v2) handlers routed through `input`.

use crate::{display::State, input, outputs::ManagedOutput};
use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisRelativeDirection, AxisSource, ButtonState, Device,
        DeviceCapability, InputBackend, InputEvent, KeyState, KeyboardKeyEvent, Keycode,
        PointerAxisEvent, PointerButtonEvent, PointerMotionAbsoluteEvent, PointerMotionEvent,
        UnusedEvent,
    },
    input::{
        Seat,
        keyboard::{KeyboardTarget, Layout as XkbLayout, ModifiersState, xkb},
    },
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols_misc::zwp_virtual_keyboard_v1::server::{
            zwp_virtual_keyboard_manager_v1::{self, ZwpVirtualKeyboardManagerV1},
            zwp_virtual_keyboard_v1::{self, ZwpVirtualKeyboardV1},
        },
        wayland_protocols_wlr::virtual_pointer::v1::server::{
            zwlr_virtual_pointer_manager_v1::{self, ZwlrVirtualPointerManagerV1},
            zwlr_virtual_pointer_v1::{self, ZwlrVirtualPointerV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
            backend::{ClientId, GlobalId, ObjectId},
            delegate_global_dispatch,
            protocol::wl_pointer,
        },
    },
    utils::SERIAL_COUNTER,
    wayland::virtual_keyboard::{
        VirtualKeyboardManagerGlobalData, VirtualKeyboardManagerState, VirtualKeyboardUserData,
    },
};
use std::{
    collections::{BTreeSet, HashMap},
    fs::File,
    os::{fd::OwnedFd, unix::fs::FileExt},
    path::PathBuf,
    sync::Arc,
};

const VP_MANAGER_VERSION: u32 = 2;
const MAX_KEYMAP_BYTES: usize = 1024 * 1024;
const XKB_KEYMAP_FORMAT_V1: u32 = 1;

pub(crate) type ClientFilter = Arc<dyn for<'c> Fn(&'c Client) -> bool + Send + Sync>;

/// Default `can_view` filter matching baseline `B` (all clients may bind).
pub(crate) fn allow_all_clients(_client: &Client) -> bool {
    true
}

// Allow virtual injection while unlocked, or while locked with active lock surfaces.
fn allow_virtual_input(state: &State) -> bool {
    !state.core.is_locked() || state.proto.session_lock.has_surfaces()
}

pub(crate) struct VirtualPointerGlobalData {
    filter: ClientFilter,
}

#[derive(Clone, Copy, Default)]
struct AxisPair<T> {
    vert: T,
    horiz: T,
}

impl<T: Copy> AxisPair<T> {
    fn get(self, axis: Axis) -> T {
        match axis {
            Axis::Vertical => self.vert,
            Axis::Horizontal => self.horiz,
        }
    }

    fn slot_mut(&mut self, axis: Axis) -> &mut T {
        match axis {
            Axis::Vertical => &mut self.vert,
            Axis::Horizontal => &mut self.horiz,
        }
    }
}

struct VirtualKeyboardEntry {
    // shortcut: validate virtual keymap without replacing seat XKB map; multi-keymap restore belongs in R10.
    xkb_state: Option<xkb::State>,
    pressed_keys: BTreeSet<u32>,
    applied_mods: bool,
}

#[derive(Default)]
struct PendingAxis {
    time: u32,
    source: Option<AxisSource>,
    amount: AxisPair<Option<f64>>,
    v120: AxisPair<Option<f64>>,
}

impl PendingAxis {
    fn has_data(&self) -> bool {
        self.amount.vert.is_some()
            || self.amount.horiz.is_some()
            || self.v120.vert.is_some()
            || self.v120.horiz.is_some()
    }
}

#[derive(Default)]
struct VirtualPointerEntry {
    suggested_output: Option<WeakOutput>,
    pressed_buttons: BTreeSet<u32>,
    pending_axis: PendingAxis,
}

pub(crate) struct VirtualInputState {
    #[allow(dead_code)] // Keeps the registered zwp_virtual_keyboard_manager_v1 global handle.
    vk_manager: VirtualKeyboardManagerState,
    #[allow(dead_code)] // Keeps the registered zwlr_virtual_pointer_manager_v1 global handle.
    vp_global: GlobalId,
    keyboards: HashMap<ObjectId, VirtualKeyboardEntry>,
    pointers: HashMap<ObjectId, VirtualPointerEntry>,
}

impl VirtualInputState {
    pub(crate) fn new<F>(display: &DisplayHandle, can_view: F) -> Self
    where
        F: for<'c> Fn(&'c Client) -> bool + Send + Sync + 'static,
    {
        let filter: ClientFilter = Arc::new(can_view);
        let vk_filter = Arc::clone(&filter);
        let vk_manager =
            VirtualKeyboardManagerState::new::<State, _>(display, move |c| vk_filter(c));
        let vp_global = display.create_global::<State, ZwlrVirtualPointerManagerV1, _>(
            VP_MANAGER_VERSION,
            VirtualPointerGlobalData { filter },
        );
        Self {
            vk_manager,
            vp_global,
            keyboards: HashMap::new(),
            pointers: HashMap::new(),
        }
    }
}

struct VirtualInput;
#[derive(PartialEq, Eq, Hash)]
struct VDev;
impl Device for VDev {
    fn id(&self) -> String {
        "virtual".into()
    }
    fn name(&self) -> String {
        "virtual".into()
    }
    fn has_capability(&self, cap: DeviceCapability) -> bool {
        matches!(cap, DeviceCapability::Keyboard | DeviceCapability::Pointer)
    }
    fn usb_id(&self) -> Option<(u32, u32)> {
        None
    }
    fn syspath(&self) -> Option<PathBuf> {
        None
    }
}

macro_rules! v_event {
    ($($ty:ty),+ $(,)?) => {
        $(impl smithay::backend::input::Event<VirtualInput> for $ty {
            fn time(&self) -> u64 { u64::from(self.time) * 1000 }
            fn device(&self) -> VDev { VDev }
        })+
    };
}

struct VKey {
    time: u32,
    keycode: Keycode,
    state: KeyState,
}
struct VRel {
    time: u32,
    dx: f64,
    dy: f64,
}
struct VAbs {
    time: u32,
    x: f64,
    y: f64,
}
struct VBtn {
    time: u32,
    button: u32,
    state: ButtonState,
}
struct VAxis {
    time: u32,
    source: AxisSource,
    amount: AxisPair<Option<f64>>,
    v120: AxisPair<Option<f64>>,
}
v_event!(VKey, VRel, VAbs, VBtn, VAxis);

impl KeyboardKeyEvent<VirtualInput> for VKey {
    fn key_code(&self) -> Keycode {
        self.keycode
    }
    fn state(&self) -> KeyState {
        self.state
    }
    fn count(&self) -> u32 {
        0
    }
}
impl PointerMotionEvent<VirtualInput> for VRel {
    fn delta_x(&self) -> f64 {
        self.dx
    }
    fn delta_y(&self) -> f64 {
        self.dy
    }
    fn delta_x_unaccel(&self) -> f64 {
        self.dx
    }
    fn delta_y_unaccel(&self) -> f64 {
        self.dy
    }
}
impl AbsolutePositionEvent<VirtualInput> for VAbs {
    fn x(&self) -> f64 {
        self.x
    }
    fn y(&self) -> f64 {
        self.y
    }
    fn x_transformed(&self, w: i32) -> f64 {
        self.x * f64::from(w)
    }
    fn y_transformed(&self, h: i32) -> f64 {
        self.y * f64::from(h)
    }
}
impl PointerMotionAbsoluteEvent<VirtualInput> for VAbs {}
impl PointerButtonEvent<VirtualInput> for VBtn {
    fn button_code(&self) -> u32 {
        self.button
    }
    fn state(&self) -> ButtonState {
        self.state
    }
}
impl PointerAxisEvent<VirtualInput> for VAxis {
    fn amount(&self, axis: Axis) -> Option<f64> {
        self.amount.get(axis)
    }
    fn amount_v120(&self, axis: Axis) -> Option<f64> {
        self.v120.get(axis)
    }
    fn source(&self) -> AxisSource {
        self.source
    }
    fn relative_direction(&self, _: Axis) -> AxisRelativeDirection {
        AxisRelativeDirection::Identical
    }
}

impl InputBackend for VirtualInput {
    type Device = VDev;
    type KeyboardKeyEvent = VKey;
    type PointerAxisEvent = VAxis;
    type PointerButtonEvent = VBtn;
    type PointerMotionEvent = VRel;
    type PointerMotionAbsoluteEvent = VAbs;
    type GestureSwipeBeginEvent = UnusedEvent;
    type GestureSwipeUpdateEvent = UnusedEvent;
    type GestureSwipeEndEvent = UnusedEvent;
    type GesturePinchBeginEvent = UnusedEvent;
    type GesturePinchUpdateEvent = UnusedEvent;
    type GesturePinchEndEvent = UnusedEvent;
    type GestureHoldBeginEvent = UnusedEvent;
    type GestureHoldEndEvent = UnusedEvent;
    type TouchDownEvent = UnusedEvent;
    type TouchUpEvent = UnusedEvent;
    type TouchMotionEvent = UnusedEvent;
    type TouchCancelEvent = UnusedEvent;
    type TouchFrameEvent = UnusedEvent;
    type TabletToolAxisEvent = UnusedEvent;
    type TabletToolProximityEvent = UnusedEvent;
    type TabletToolTipEvent = UnusedEvent;
    type TabletToolButtonEvent = UnusedEvent;
    type SwitchToggleEvent = UnusedEvent;
    type SpecialEvent = UnusedEvent;
}

fn read_xkb_state(format: u32, fd: OwnedFd, size: u32) -> Option<xkb::State> {
    if format != XKB_KEYMAP_FORMAT_V1 || size == 0 || size as usize > MAX_KEYMAP_BYTES {
        return None;
    }
    // Use bounded file reads rather than mmap so truncated fds cannot trigger SIGBUS.
    let file = File::from(fd);
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || u64::from(size) > meta.len() {
        return None;
    }
    let mut bytes = vec![0u8; size as usize];
    file.read_exact_at(&mut bytes, 0).ok()?;
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    if bytes.is_empty() || bytes.contains(&0) {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let map = xkb::Keymap::new_from_string(
        &ctx,
        text,
        xkb::KEYMAP_FORMAT_TEXT_V1,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )?;
    Some(xkb::State::new(&map))
}

fn inject_key(state: &mut State, time: u32, evdev: u32, key_state: KeyState) {
    if let Some(xkb_code) = evdev.checked_add(8).filter(|&c| c > 8) {
        input::handle_event(
            state,
            InputEvent::<VirtualInput>::Keyboard {
                event: VKey {
                    time,
                    keycode: Keycode::new(xkb_code),
                    state: key_state,
                },
            },
        );
    }
}

fn clear_seat_modifiers(state: &mut State) {
    let Some(keyboard) = state.seat.seat.get_keyboard() else {
        return;
    };
    let prev = keyboard.modifier_state().serialized;
    let changed = (prev.depressed != 0 || prev.latched != 0 || prev.locked != 0)
        && keyboard.set_modifier_state(ModifiersState::default()) != 0;
    if !changed {
        return;
    }
    if prev.layout_effective != 0 {
        keyboard.with_xkb_state(state, |mut ctx| {
            ctx.set_layout(XkbLayout(prev.layout_effective))
        });
    }
    if let Some(focus) = keyboard
        .current_focus()
        .filter(smithay::utils::IsAlive::alive)
    {
        let seat = state.seat.seat.clone();
        focus.modifiers(
            &seat,
            state,
            keyboard.modifier_state(),
            SERIAL_COUNTER.next_serial(),
        );
    }
}

fn vk_entry_with_keymap<'a>(
    keyboards: &'a mut HashMap<ObjectId, VirtualKeyboardEntry>,
    vk: &ZwpVirtualKeyboardV1,
    msg: &'static str,
) -> Option<&'a mut VirtualKeyboardEntry> {
    let Some(entry) = keyboards
        .get_mut(&vk.id())
        .filter(|e| e.xkb_state.is_some())
    else {
        vk.post_error(zwp_virtual_keyboard_v1::Error::NoKeymap, msg);
        return None;
    };
    Some(entry)
}

impl Dispatch<ZwpVirtualKeyboardManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &ZwpVirtualKeyboardManagerV1,
        request: zwp_virtual_keyboard_manager_v1::Request,
        data: &(),
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let zwp_virtual_keyboard_manager_v1::Request::CreateVirtualKeyboard { ref seat, .. } =
            request
            && Seat::<Self>::from_resource(seat).is_none()
        {
            resource.post_error(
                zwp_virtual_keyboard_manager_v1::Error::Unauthorized,
                "unknown seat",
            );
            return;
        }
        <VirtualKeyboardManagerState as Dispatch<ZwpVirtualKeyboardManagerV1, (), Self>>::request(
            state, client, resource, request, data, dh, init,
        );
    }
}

impl Dispatch<ZwpVirtualKeyboardV1, VirtualKeyboardUserData<Self>> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        vk: &ZwpVirtualKeyboardV1,
        request: zwp_virtual_keyboard_v1::Request,
        _: &VirtualKeyboardUserData<Self>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            zwp_virtual_keyboard_v1::Request::Keymap { format, fd, size } => {
                if let Some(xkb_state) = read_xkb_state(format, fd, size) {
                    state
                        .proto
                        .virtual_input
                        .keyboards
                        .entry(vk.id())
                        .and_modify(|e| e.xkb_state = Some(xkb_state.clone()))
                        .or_insert(VirtualKeyboardEntry {
                            xkb_state: Some(xkb_state),
                            pressed_keys: BTreeSet::new(),
                            applied_mods: false,
                        });
                }
            }
            zwp_virtual_keyboard_v1::Request::Key {
                time,
                key,
                state: raw_state,
            } => {
                let allowed = allow_virtual_input(state);
                let Some(entry) = vk_entry_with_keymap(
                    &mut state.proto.virtual_input.keyboards,
                    vk,
                    "key sent before keymap",
                ) else {
                    return;
                };
                let key_state = match raw_state {
                    0 => KeyState::Released,
                    1 => KeyState::Pressed,
                    _ => return,
                };
                match key_state {
                    KeyState::Pressed => {
                        if !allowed {
                            return;
                        }
                        if key.checked_add(8).is_some_and(|c| c > 8) {
                            entry.pressed_keys.insert(key);
                        }
                    }
                    KeyState::Released => {
                        let was_held = entry.pressed_keys.remove(&key);
                        if !allowed && !was_held {
                            return;
                        }
                    }
                }
                inject_key(state, time, key, key_state);
            }
            zwp_virtual_keyboard_v1::Request::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
            } => {
                let allowed = allow_virtual_input(state);
                if vk_entry_with_keymap(
                    &mut state.proto.virtual_input.keyboards,
                    vk,
                    "modifiers sent before keymap",
                )
                .is_none()
                {
                    return;
                }
                if !allowed
                    || (state.core.is_locked()
                        && !crate::proto::session_lock::guard_keyboard_focus(state))
                {
                    return;
                }
                let Some(entry) = state.proto.virtual_input.keyboards.get_mut(&vk.id()) else {
                    return;
                };
                let Some(xkb_state) = entry.xkb_state.as_mut() else {
                    return;
                };
                xkb_state.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
                let mut mods = ModifiersState::default();
                mods.update_with(xkb_state);
                entry.applied_mods = mods.serialized.depressed != 0
                    || mods.serialized.latched != 0
                    || mods.serialized.locked != 0;
                input::on_activity(state);
                let Some(keyboard) = state.seat.seat.get_keyboard() else {
                    return;
                };
                let layout = mods.serialized.layout_effective;
                let changed = keyboard.set_modifier_state(mods) != 0;
                let mut layout_changed = false;
                if keyboard.modifier_state().serialized.layout_effective != layout {
                    keyboard.with_xkb_state(state, |mut ctx| {
                        let valid = ctx
                            .xkb()
                            .lock()
                            .is_ok_and(|x| x.layouts().any(|l| l.0 == layout));
                        if valid {
                            ctx.set_layout(XkbLayout(layout));
                            layout_changed = true;
                        }
                    });
                }
                if changed
                    && !layout_changed
                    && let Some(focus) = keyboard
                        .current_focus()
                        .filter(smithay::utils::IsAlive::alive)
                {
                    let seat = state.seat.seat.clone();
                    focus.modifiers(
                        &seat,
                        state,
                        keyboard.modifier_state(),
                        SERIAL_COUNTER.next_serial(),
                    );
                }
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _: ClientId,
        vk: &ZwpVirtualKeyboardV1,
        _: &VirtualKeyboardUserData<Self>,
    ) {
        let Some(entry) = state.proto.virtual_input.keyboards.remove(&vk.id()) else {
            return;
        };
        let time = state.seat.last_time;
        for key in entry.pressed_keys {
            if !state
                .proto
                .virtual_input
                .keyboards
                .values()
                .any(|k| k.pressed_keys.contains(&key))
            {
                inject_key(state, time, key, KeyState::Released);
            }
        }
        let other_mods = state
            .proto
            .virtual_input
            .keyboards
            .values()
            .any(|k| k.applied_mods);
        if entry.applied_mods && !other_mods {
            clear_seat_modifiers(state);
        }
    }
}

delegate_global_dispatch!(
    State: [ZwpVirtualKeyboardManagerV1: VirtualKeyboardManagerGlobalData] => VirtualKeyboardManagerState
);

impl GlobalDispatch<ZwlrVirtualPointerManagerV1, VirtualPointerGlobalData> for State {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrVirtualPointerManagerV1>,
        _: &VirtualPointerGlobalData,
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }

    fn can_view(client: Client, data: &VirtualPointerGlobalData) -> bool {
        (data.filter)(&client)
    }
}

impl Dispatch<ZwlrVirtualPointerManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &ZwlrVirtualPointerManagerV1,
        request: zwlr_virtual_pointer_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let (output, id) = match request {
            zwlr_virtual_pointer_manager_v1::Request::CreateVirtualPointer { id, .. } => (None, id),
            zwlr_virtual_pointer_manager_v1::Request::CreateVirtualPointerWithOutput {
                output,
                id,
                ..
            } => (
                output
                    .and_then(|o| Output::from_resource(&o))
                    .map(|o| o.downgrade()),
                id,
            ),
            _ => return,
        };
        let vp = init.init(id, ());
        state.proto.virtual_input.pointers.insert(
            vp.id(),
            VirtualPointerEntry {
                suggested_output: output,
                ..VirtualPointerEntry::default()
            },
        );
    }
}

fn parse_axis(vp: &ZwlrVirtualPointerV1, raw: WEnum<wl_pointer::Axis>) -> Option<Axis> {
    match raw {
        WEnum::Value(wl_pointer::Axis::VerticalScroll) => Some(Axis::Vertical),
        WEnum::Value(wl_pointer::Axis::HorizontalScroll) => Some(Axis::Horizontal),
        _ => {
            vp.post_error(zwlr_virtual_pointer_v1::Error::InvalidAxis, "invalid axis");
            None
        }
    }
}

fn parse_axis_source(
    vp: &ZwlrVirtualPointerV1,
    raw: WEnum<wl_pointer::AxisSource>,
) -> Option<AxisSource> {
    match raw {
        WEnum::Value(wl_pointer::AxisSource::Wheel) => Some(AxisSource::Wheel),
        WEnum::Value(wl_pointer::AxisSource::Finger) => Some(AxisSource::Finger),
        WEnum::Value(wl_pointer::AxisSource::Continuous) => Some(AxisSource::Continuous),
        WEnum::Value(wl_pointer::AxisSource::WheelTilt) => Some(AxisSource::WheelTilt),
        _ => {
            vp.post_error(
                zwlr_virtual_pointer_v1::Error::InvalidAxisSource,
                "invalid axis source",
            );
            None
        }
    }
}

impl Dispatch<ZwlrVirtualPointerV1, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        vp: &ZwlrVirtualPointerV1,
        request: zwlr_virtual_pointer_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            zwlr_virtual_pointer_v1::Request::Motion { time, dx, dy } => {
                if allow_virtual_input(state) && dx.is_finite() && dy.is_finite() {
                    input::handle_event(
                        state,
                        InputEvent::<VirtualInput>::PointerMotion {
                            event: VRel { time, dx, dy },
                        },
                    );
                }
            }
            zwlr_virtual_pointer_v1::Request::MotionAbsolute {
                time,
                x,
                y,
                x_extent,
                y_extent,
            } => {
                if x_extent == 0 || y_extent == 0 || !allow_virtual_input(state) {
                    return;
                }
                let rects = input::output_rects(state);
                let Some((origin, bbox)) = input::pointer::output_bbox(&rects) else {
                    return;
                };
                if bbox.w <= 0 || bbox.h <= 0 {
                    return;
                }
                let target = state
                    .proto
                    .virtual_input
                    .pointers
                    .get(&vp.id())
                    .and_then(|e| e.suggested_output.as_ref())
                    .and_then(WeakOutput::upgrade)
                    .and_then(|out| {
                        state
                            .outputs
                            .entries()
                            .iter()
                            .find(|e| e.output == out)
                            .and_then(ManagedOutput::logical_rect)
                    });
                let rx = (f64::from(x) / f64::from(x_extent)).clamp(0.0, 1.0);
                let ry = (f64::from(y) / f64::from(y_extent)).clamp(0.0, 1.0);
                let (nx, ny) = match target {
                    Some(r) => {
                        let (rw, rh) = r.size.dimensions();
                        let gx = (f64::from(r.x) + rx * f64::from(rw))
                            .clamp(f64::from(r.x), f64::from(r.x) + f64::from((rw - 1).max(0)));
                        let gy = (f64::from(r.y) + ry * f64::from(rh))
                            .clamp(f64::from(r.y), f64::from(r.y) + f64::from((rh - 1).max(0)));
                        (
                            (gx - f64::from(origin.x)) / f64::from(bbox.w),
                            (gy - f64::from(origin.y)) / f64::from(bbox.h),
                        )
                    }
                    None => (rx, ry),
                };
                input::handle_event(
                    state,
                    InputEvent::<VirtualInput>::PointerMotionAbsolute {
                        event: VAbs { time, x: nx, y: ny },
                    },
                );
            }
            zwlr_virtual_pointer_v1::Request::Button {
                time,
                button,
                state: raw_state,
            } => {
                let btn_state = match raw_state {
                    WEnum::Value(wl_pointer::ButtonState::Pressed) => ButtonState::Pressed,
                    WEnum::Value(wl_pointer::ButtonState::Released) => ButtonState::Released,
                    _ => return,
                };
                let allowed = allow_virtual_input(state);
                let Some(entry) = state.proto.virtual_input.pointers.get_mut(&vp.id()) else {
                    return;
                };
                match btn_state {
                    ButtonState::Pressed => {
                        if !allowed {
                            return;
                        }
                        entry.pressed_buttons.insert(button);
                    }
                    ButtonState::Released => {
                        let was_held = entry.pressed_buttons.remove(&button);
                        if !allowed && !was_held {
                            return;
                        }
                    }
                }
                input::handle_event(
                    state,
                    InputEvent::<VirtualInput>::PointerButton {
                        event: VBtn {
                            time,
                            button,
                            state: btn_state,
                        },
                    },
                );
            }
            zwlr_virtual_pointer_v1::Request::Axis { time, axis, value } => {
                let Some(axis) = parse_axis(vp, axis) else {
                    return;
                };
                if allow_virtual_input(state)
                    && value.is_finite()
                    && let Some(e) = state.proto.virtual_input.pointers.get_mut(&vp.id())
                {
                    e.pending_axis.time = time;
                    *e.pending_axis.amount.slot_mut(axis) = Some(value);
                }
            }
            zwlr_virtual_pointer_v1::Request::AxisSource { axis_source } => {
                let Some(src) = parse_axis_source(vp, axis_source) else {
                    return;
                };
                if allow_virtual_input(state)
                    && let Some(e) = state.proto.virtual_input.pointers.get_mut(&vp.id())
                {
                    e.pending_axis.source = Some(src);
                }
            }
            zwlr_virtual_pointer_v1::Request::AxisStop { time, axis } => {
                let Some(axis) = parse_axis(vp, axis) else {
                    return;
                };
                if allow_virtual_input(state)
                    && let Some(e) = state.proto.virtual_input.pointers.get_mut(&vp.id())
                {
                    e.pending_axis.time = time;
                    *e.pending_axis.amount.slot_mut(axis) = Some(0.0);
                }
            }
            zwlr_virtual_pointer_v1::Request::AxisDiscrete {
                time,
                axis,
                value,
                discrete,
            } => {
                let Some(axis) = parse_axis(vp, axis) else {
                    return;
                };
                if allow_virtual_input(state)
                    && let Some(e) = state.proto.virtual_input.pointers.get_mut(&vp.id())
                {
                    e.pending_axis.time = time;
                    *e.pending_axis.amount.slot_mut(axis) = value.is_finite().then_some(value);
                    *e.pending_axis.v120.slot_mut(axis) = Some(f64::from(discrete) * 120.0);
                }
            }
            zwlr_virtual_pointer_v1::Request::Frame => {
                let Some(e) = state.proto.virtual_input.pointers.get_mut(&vp.id()) else {
                    return;
                };
                let p = std::mem::take(&mut e.pending_axis);
                if !allow_virtual_input(state) || !p.has_data() {
                    return;
                }
                let source = p.source.unwrap_or_else(|| {
                    if p.v120.vert.is_some() || p.v120.horiz.is_some() {
                        AxisSource::Wheel
                    } else {
                        AxisSource::Finger
                    }
                });
                input::handle_event(
                    state,
                    InputEvent::<VirtualInput>::PointerAxis {
                        event: VAxis {
                            time: p.time,
                            source,
                            amount: p.amount,
                            v120: p.v120,
                        },
                    },
                );
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, vp: &ZwlrVirtualPointerV1, _: &()) {
        let Some(entry) = state.proto.virtual_input.pointers.remove(&vp.id()) else {
            return;
        };
        let time = state.seat.last_time;
        for button in entry.pressed_buttons {
            if !state
                .proto
                .virtual_input
                .pointers
                .values()
                .any(|p| p.pressed_buttons.contains(&button))
            {
                input::handle_event(
                    state,
                    InputEvent::<VirtualInput>::PointerButton {
                        event: VBtn {
                            time,
                            button,
                            state: ButtonState::Released,
                        },
                    },
                );
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::{display::tests::Harness, outputs::OutputSpec};
    use qtile_core::{Core, Event, LockState, OutputSize, layout::Layout};
    use rustix::{
        fs::{MemfdFlags, memfd_create},
        net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg},
    };
    use smithay::reexports::{
        wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel},
        wayland_protocols_wlr::virtual_pointer::v1::client::{
            zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 as CliVpMgr,
            zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1 as CliVp,
        },
        wayland_server::Display,
    };
    use std::{
        error::Error,
        io::{IoSlice, Read, Write},
        mem::MaybeUninit,
        num::NonZeroU32,
        os::fd::AsFd,
        os::unix::net::UnixStream,
    };
    use wayland_client::{
        Connection, Dispatch as CliDispatch, EventQueue, QueueHandle, delegate_noop,
        protocol::{
            wl_buffer, wl_output, wl_pointer as cli_ptr, wl_registry, wl_seat, wl_shm, wl_shm_pool,
            wl_surface,
        },
    };

    type TestResult = Result<(), Box<dyn Error>>;
    const KEYMAP: &[u8] = b"xkb_keymap {\n  xkb_keycodes { include \"evdev\" };\n  xkb_types { include \"complete\" };\n  xkb_compatibility { include \"complete\" };\n  xkb_symbols { include \"pc+us\" };\n};\n\0";

    #[derive(Default)]
    struct VCli {
        seat: Option<wl_seat::WlSeat>,
        vpm: Option<CliVpMgr>,
        outputs: Vec<wl_output::WlOutput>,
    }
    impl CliDispatch<wl_registry::WlRegistry, ()> for VCli {
        fn event(
            s: &mut Self,
            reg: &wl_registry::WlRegistry,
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
                    "wl_seat" => s.seat = Some(reg.bind(name, version.min(1), qh, ())),
                    "zwlr_virtual_pointer_manager_v1" => {
                        s.vpm = Some(reg.bind(name, version.min(2), qh, ()))
                    }
                    "wl_output" => s.outputs.push(reg.bind(name, version.min(4), qh, ())),
                    _ => {}
                }
            }
        }
    }
    delegate_noop!(VCli: ignore wl_seat::WlSeat);
    delegate_noop!(VCli: ignore wl_output::WlOutput);
    delegate_noop!(VCli: ignore CliVpMgr);
    delegate_noop!(VCli: ignore CliVp);

    struct Remote {
        _conn: Connection,
        queue: EventQueue<VCli>,
        qh: QueueHandle<VCli>,
        state: VCli,
    }
    impl Remote {
        fn connect(d: &mut Display<State>, st: &mut State) -> Result<Self, Box<dyn Error>> {
            let (srv, cli) = UnixStream::pair()?;
            st.insert_peer(&mut d.handle(), srv)?;
            let conn = Connection::from_socket(cli)?;
            let queue = conn.new_event_queue();
            let qh = queue.handle();
            conn.display().get_registry(&qh, ());
            let mut r = Self {
                _conn: conn,
                queue,
                qh,
                state: VCli::default(),
            };
            r.flush(d, st)?;
            Ok(r)
        }
        fn flush(&mut self, d: &mut Display<State>, st: &mut State) -> Result<(), Box<dyn Error>> {
            self.queue.flush()?;
            crate::display::step(d, st)?;
            self.queue.dispatch_pending(&mut self.state)?;
            if let Some(guard) = self.queue.prepare_read() {
                guard.read()?;
            }
            self.queue.dispatch_pending(&mut self.state)?;
            Ok(())
        }
    }

    // Minimal wire client for zwp_virtual_keyboard_v1 (Smithay enables only the server side).
    struct RawVk {
        sock: UnixStream,
        buf: Vec<u8>,
        next_id: u32,
        vk: u32,
    }
    impl RawVk {
        fn send(
            &mut self,
            oid: u32,
            op: u16,
            body: &[u8],
            fd: Option<&File>,
        ) -> std::io::Result<()> {
            let mut msg = Vec::with_capacity(8 + body.len());
            msg.extend_from_slice(&oid.to_ne_bytes());
            msg.extend_from_slice(
                &((((8 + body.len()) as u32) << 16) | u32::from(op)).to_ne_bytes(),
            );
            msg.extend_from_slice(body);
            if let Some(f) = fd {
                let fds = [f.as_fd()];
                let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
                let mut cmsg = SendAncillaryBuffer::new(&mut space);
                assert!(cmsg.push(SendAncillaryMessage::ScmRights(&fds)));
                sendmsg(
                    &self.sock,
                    &[IoSlice::new(&msg)],
                    &mut cmsg,
                    SendFlags::empty(),
                )?;
            } else {
                self.sock.write_all(&msg)?;
            }
            Ok(())
        }
        fn wl_bind(&mut self, reg: u32, name: u32, iface: &str, ver: u32) -> std::io::Result<u32> {
            let oid = self.next_id;
            self.next_id += 1;
            let raw = iface.as_bytes();
            let mut p = Vec::new();
            p.extend_from_slice(&name.to_ne_bytes());
            p.extend_from_slice(&((raw.len() as u32) + 1).to_ne_bytes());
            p.extend_from_slice(raw);
            p.push(0);
            while p.len() % 4 != 0 {
                p.push(0);
            }
            p.extend_from_slice(&ver.to_ne_bytes());
            p.extend_from_slice(&oid.to_ne_bytes());
            self.send(reg, 0, &p, None)?;
            Ok(oid)
        }
        fn connect(d: &mut Display<State>, st: &mut State) -> Result<Self, Box<dyn Error>> {
            let (srv, cli) = UnixStream::pair()?;
            st.insert_peer(&mut d.handle(), srv)?;
            let mut r = Self {
                sock: cli,
                buf: Vec::new(),
                next_id: 3,
                vk: 0,
            };
            r.send(1, 1, &2u32.to_ne_bytes(), None)?;
            let globals = r.sync_globals(d, st)?;
            let seat = r.wl_bind(
                2,
                *globals.get("wl_seat").ok_or("no wl_seat")?,
                "wl_seat",
                1,
            )?;
            let vkm_name = *globals
                .get("zwp_virtual_keyboard_manager_v1")
                .ok_or("no zwp_virtual_keyboard_manager_v1")?;
            let vkm = r.wl_bind(2, vkm_name, "zwp_virtual_keyboard_manager_v1", 1)?;
            let vk = r.next_id;
            r.next_id += 1;
            let p: Vec<u8> = [seat, vk].into_iter().flat_map(u32::to_ne_bytes).collect();
            r.send(vkm, 0, &p, None)?;
            r.vk = vk;
            r.sync_globals(d, st)?;
            Ok(r)
        }
        fn keymap(&mut self, bytes: &[u8]) -> std::io::Result<()> {
            let mut f = File::from(memfd_create(c"qtile-vk-test", MemfdFlags::CLOEXEC)?);
            f.write_all(bytes)?;
            let p: Vec<u8> = [XKB_KEYMAP_FORMAT_V1, bytes.len() as u32]
                .into_iter()
                .flat_map(u32::to_ne_bytes)
                .collect();
            self.send(self.vk, 0, &p, Some(&f))
        }
        fn key(&mut self, time: u32, code: u32, state: u32) -> std::io::Result<()> {
            let p: Vec<u8> = [time, code, state]
                .into_iter()
                .flat_map(u32::to_ne_bytes)
                .collect();
            self.send(self.vk, 1, &p, None)
        }
        fn modifiers(&mut self, dep: u32) -> std::io::Result<()> {
            let p: Vec<u8> = [dep, 0, 0, 0]
                .into_iter()
                .flat_map(u32::to_ne_bytes)
                .collect();
            self.send(self.vk, 2, &p, None)
        }
        fn sync_globals(
            &mut self,
            d: &mut Display<State>,
            st: &mut State,
        ) -> Result<HashMap<String, u32>, Box<dyn Error>> {
            let cb = self.next_id;
            self.next_id += 1;
            self.send(1, 0, &cb.to_ne_bytes(), None)?;
            crate::display::step(d, st)?;
            let read_u32 = |s: &[u8], off: usize| -> Result<u32, Box<dyn Error>> {
                Ok(u32::from_ne_bytes(
                    s.get(off..off + 4).ok_or("short msg")?.try_into()?,
                ))
            };
            let mut globals = HashMap::new();
            let mut chunk = [0u8; 4096];
            loop {
                while self.buf.len() >= 8 {
                    let oid = read_u32(&self.buf, 0)?;
                    let hdr = read_u32(&self.buf, 4)?;
                    let (sz, op) = ((hdr >> 16) as usize, hdr & 0xffff);
                    if self.buf.len() < sz {
                        break;
                    }
                    let body: Vec<u8> = self.buf.drain(..sz).skip(8).collect();
                    if oid == 1 && op == 0 {
                        return Err(format!("wl_display error {}", read_u32(&body, 4)?).into());
                    }
                    if oid == 2 && op == 0 {
                        let name = read_u32(&body, 0)?;
                        let len = read_u32(&body, 4)? as usize;
                        let end = 8 + len.saturating_sub(1);
                        let iface = body.get(8..end).ok_or("short global")?;
                        globals.insert(String::from_utf8(iface.to_vec())?, name);
                    }
                    if oid == cb && op == 0 {
                        return Ok(globals);
                    }
                }
                let n = self.sock.read(&mut chunk)?;
                if n == 0 {
                    return Err("EOF".into());
                }
                self.buf
                    .extend_from_slice(chunk.get(..n).ok_or("short read")?);
            }
        }
    }

    struct Win {
        h: Harness,
        _k: wayland_client::protocol::wl_keyboard::WlKeyboard,
        _p: cli_ptr::WlPointer,
        _pool: wl_shm_pool::WlShmPool,
        _buf: wl_buffer::WlBuffer,
        _surf: wl_surface::WlSurface,
        _xdg: xdg_surface::XdgSurface,
        _top: xdg_toplevel::XdgToplevel,
    }
    impl Win {
        fn map(
            d: &mut Display<State>,
            st: &mut State,
            title: &str,
        ) -> Result<Self, Box<dyn Error>> {
            let mut h = Harness::connect(d, st)?;
            let seat = h.probe.seat.as_ref().unwrap();
            let (_k, _p) = (seat.get_keyboard(&h.qh, ()), seat.get_pointer(&h.qh, ()));
            let pool = h.pool(400 * 600 * 4);
            let buf = pool.create_buffer(0, 400, 600, 1600, wl_shm::Format::Argb8888, &h.qh, 1);
            let surf = h
                .probe
                .compositor
                .as_ref()
                .unwrap()
                .create_surface(&h.qh, ());
            let xdg = h
                .probe
                .wm_base
                .as_ref()
                .unwrap()
                .get_xdg_surface(&surf, &h.qh, ());
            let top = xdg.get_toplevel(&h.qh, ());
            top.set_title(title.into());
            surf.commit();
            h.sync(d, st)?;
            xdg.ack_configure(*h.probe.serials.last().unwrap());
            surf.attach(Some(&buf), 0, 0);
            surf.commit();
            h.sync(d, st)?;
            Ok(Self {
                h,
                _k,
                _p,
                _pool: pool,
                _buf: buf,
                _surf: surf,
                _xdg: xdg,
                _top: top,
            })
        }
    }

    fn cols_state() -> Result<(Display<State>, State), Box<dyn Error>> {
        let size = OutputSize::new(800, 600).ok_or("bad size")?;
        let layout = Layout::columns(NonZeroU32::new(2).ok_or("bad cols")?, 0, 0, [0; 4], [0; 4]);
        let core = Core::with_groups(size, [("a".into(), vec![layout], 0)]).ok_or("bad core")?;
        Ok(crate::display::tests::setup_with(core, None))
    }

    #[test]
    fn rejects_zero_extent_and_handles_destroyed_output() -> TestResult {
        let (mut d, mut st) = cols_state()?;
        let mut spec = OutputSpec::new(
            "out-2".into(),
            "Headless",
            OutputSize::new(800, 600).ok_or("bad")?,
        );
        spec.location = (800, 0);
        let id2 = st.add_output(spec);
        let mut r = Remote::connect(&mut d, &mut st)?;
        let out2 = r.state.outputs.get(1).unwrap();
        let vp = r
            .state
            .vpm
            .as_ref()
            .unwrap()
            .create_virtual_pointer_with_output(r.state.seat.as_ref(), Some(out2), &r.qh, ());
        let ptr = st.seat.seat.get_pointer().unwrap();
        vp.motion_absolute(1, 10, 10, 0, 600);
        vp.motion_absolute(2, 10, 10, 800, 0);
        vp.frame();
        r.flush(&mut d, &mut st)?;
        assert_eq!(ptr.current_location(), (0.0, 0.0).into());
        vp.motion_absolute(3, 400, 300, 800, 600);
        vp.frame();
        r.flush(&mut d, &mut st)?;
        assert_eq!(ptr.current_location(), (1200.0, 300.0).into());
        assert!(st.remove_output(id2));
        vp.motion_absolute(4, 400, 300, 800, 600);
        vp.frame();
        r.flush(&mut d, &mut st)?;
        assert_eq!(ptr.current_location(), (400.0, 300.0).into());
        Ok(())
    }

    #[test]
    fn key_and_modifiers_before_keymap_post_protocol_error() -> TestResult {
        for send_mods in [false, true] {
            let (mut d, mut st) = cols_state()?;
            let mut vk = RawVk::connect(&mut d, &mut st)?;
            if send_mods {
                vk.modifiers(1)?;
            } else {
                vk.key(1, 30, 1)?;
            }
            let err = vk.sync_globals(&mut d, &mut st).unwrap_err();
            assert_eq!(err.to_string(), "wl_display error 0");
        }
        Ok(())
    }

    #[test]
    fn rejects_nul_keymaps_and_invalid_axis_protocol_errors() -> TestResult {
        for bad in [b"\0\0".as_slice(), b"xkb\0bad".as_slice()] {
            let (mut d, mut st) = cols_state()?;
            let mut vk = RawVk::connect(&mut d, &mut st)?;
            vk.keymap(bad)?;
            vk.sync_globals(&mut d, &mut st)?;
            vk.key(1, 30, 1)?;
            let err = vk.sync_globals(&mut d, &mut st).unwrap_err();
            assert_eq!(err.to_string(), "wl_display error 0");
        }
        let cases: &[(u16, &[u32], u32)] = &[
            (3, &[1, 99, 256], 0),
            (5, &[99], 1),
            (6, &[1, 99], 0),
            (7, &[1, 99, 256, 1], 0),
        ];
        for &(op, words, code) in cases {
            let (mut d, mut st) = cols_state()?;
            let (srv, cli) = UnixStream::pair()?;
            st.insert_peer(&mut d.handle(), srv)?;
            let mut w = RawVk {
                sock: cli,
                buf: Vec::new(),
                next_id: 3,
                vk: 0,
            };
            w.send(1, 1, &2u32.to_ne_bytes(), None)?;
            let globals = w.sync_globals(&mut d, &mut st)?;
            let vpm_id = *globals
                .get("zwlr_virtual_pointer_manager_v1")
                .ok_or("no zwlr_virtual_pointer_manager_v1")?;
            let vpm = w.wl_bind(2, vpm_id, "zwlr_virtual_pointer_manager_v1", 2)?;
            let vp = w.next_id;
            w.next_id += 1;
            let create: Vec<u8> = [0u32, vp].into_iter().flat_map(u32::to_ne_bytes).collect();
            w.send(vpm, 0, &create, None)?;
            let payload: Vec<u8> = words.iter().copied().flat_map(u32::to_ne_bytes).collect();
            w.send(vp, op, &payload, None)?;
            let err = w.sync_globals(&mut d, &mut st).unwrap_err();
            assert_eq!(err.to_string(), format!("wl_display error {code}"));
        }
        Ok(())
    }

    #[test]
    fn disconnect_releases_held_buttons_and_keys() -> TestResult {
        let (mut d, mut st) = cols_state()?;
        let (mut c1, mut c2) = (
            Win::map(&mut d, &mut st, "l")?,
            Win::map(&mut d, &mut st, "r")?,
        );
        let mut r = Remote::connect(&mut d, &mut st)?;
        let vp =
            r.state
                .vpm
                .as_ref()
                .unwrap()
                .create_virtual_pointer(r.state.seat.as_ref(), &r.qh, ());
        let mut vk = RawVk::connect(&mut d, &mut st)?;
        let mut vk2 = RawVk::connect(&mut d, &mut st)?;
        vk.keymap(KEYMAP)?;
        vk.modifiers(1)?;
        vk.key(1, 30, 1)?;
        vk.sync_globals(&mut d, &mut st)?;
        vk2.keymap(KEYMAP)?;
        vk2.key(2, 30, 1)?;
        vk2.sync_globals(&mut d, &mut st)?;
        vp.motion_absolute(1, 600, 300, 800, 600);
        vp.button(2, 272, cli_ptr::ButtonState::Pressed);
        vp.motion_absolute(3, 100, 300, 800, 600);
        vp.frame();
        r.flush(&mut d, &mut st)?;
        let (ptr, kbd) = (
            st.seat.seat.get_pointer().unwrap(),
            st.seat.seat.get_keyboard().unwrap(),
        );
        assert!(ptr.is_grabbed());
        assert!(kbd.pressed_keys().contains(&Keycode::new(38)));
        assert!(kbd.modifier_state().shift);
        // Dropping the first keyboard keeps key 30 pressed while vk2 still holds it.
        drop(vk);
        crate::display::step(&mut d, &mut st)?;
        c2.h.sync(&mut d, &mut st)?;
        assert!(kbd.pressed_keys().contains(&Keycode::new(38)));
        assert!(!kbd.modifier_state().shift);
        drop(vk2);
        crate::display::step(&mut d, &mut st)?;
        c2.h.sync(&mut d, &mut st)?;
        assert!(kbd.pressed_keys().is_empty());
        assert!(c2.h.probe.keys.contains(&(30, false)));
        drop(r);
        crate::display::step(&mut d, &mut st)?;
        c1.h.sync(&mut d, &mut st)?;
        c2.h.sync(&mut d, &mut st)?;
        assert!(!ptr.is_grabbed());
        assert_eq!(st.core.focus(), Some(qtile_core::WindowId(1)));
        Ok(())
    }

    #[test]
    fn locked_session_blocks_injection_and_allows_held_release() -> TestResult {
        let (mut d, mut st) = cols_state()?;
        let mut c = Win::map(&mut d, &mut st, "w")?;
        let mut r = Remote::connect(&mut d, &mut st)?;
        let vp =
            r.state
                .vpm
                .as_ref()
                .unwrap()
                .create_virtual_pointer(r.state.seat.as_ref(), &r.qh, ());
        let mut vk = RawVk::connect(&mut d, &mut st)?;
        vk.keymap(KEYMAP)?;
        vk.key(1, 30, 1)?;
        vk.sync_globals(&mut d, &mut st)?;
        vp.motion_absolute(1, 200, 200, 800, 600);
        vp.button(2, 272, cli_ptr::ButtonState::Pressed);
        vp.frame();
        r.flush(&mut d, &mut st)?;
        c.h.sync(&mut d, &mut st)?;
        let (ptr, kbd) = (
            st.seat.seat.get_pointer().unwrap(),
            st.seat.seat.get_keyboard().unwrap(),
        );
        st.core.handle(Event::SessionLock(LockState::Locked));
        let (kb_n, pt_n) = (c.h.probe.keys.len(), c.h.probe.pointer_events.len());
        vk.modifiers(1)?;
        vk.key(2, 31, 1)?;
        vk.sync_globals(&mut d, &mut st)?;
        vp.motion(3, 50.0, 50.0);
        vp.axis_discrete(4, cli_ptr::Axis::VerticalScroll, 15.0, 1);
        vp.frame();
        r.flush(&mut d, &mut st)?;
        c.h.sync(&mut d, &mut st)?;
        assert_eq!(
            (c.h.probe.keys.len(), c.h.probe.pointer_events.len()),
            (kb_n, pt_n)
        );
        assert!(!kbd.modifier_state().shift);
        assert_eq!(ptr.current_location(), (200.0, 200.0).into());
        vk.key(5, 30, 0)?;
        vk.sync_globals(&mut d, &mut st)?;
        vp.button(6, 272, cli_ptr::ButtonState::Released);
        vp.frame();
        r.flush(&mut d, &mut st)?;
        assert!(kbd.pressed_keys().is_empty());
        assert!(!ptr.is_grabbed());
        Ok(())
    }

    #[test]
    fn can_view_filter_gates_virtual_globals() -> TestResult {
        let (d, mut st) = cols_state()?;
        let (srv, cli) = UnixStream::pair()?;
        let client = st.insert_peer(&mut d.handle(), srv)?;
        let deny = VirtualPointerGlobalData {
            filter: Arc::new(|_| false),
        };
        let allow = VirtualPointerGlobalData {
            filter: Arc::new(allow_all_clients),
        };
        assert!(!<State as GlobalDispatch<
            ZwlrVirtualPointerManagerV1,
            VirtualPointerGlobalData,
        >>::can_view(client.clone(), &deny));
        assert!(<State as GlobalDispatch<
            ZwlrVirtualPointerManagerV1,
            VirtualPointerGlobalData,
        >>::can_view(client, &allow));
        let mut hidden_d = Display::<State>::new()?;
        let _hidden = VirtualInputState::new(&hidden_d.handle(), |_| false);
        let (hs, hc) = UnixStream::pair()?;
        st.insert_peer(&mut hidden_d.handle(), hs)?;
        let mut probe = RawVk {
            sock: hc,
            buf: Vec::new(),
            next_id: 3,
            vk: 0,
        };
        probe.send(1, 1, &2u32.to_ne_bytes(), None)?;
        let globals = probe.sync_globals(&mut hidden_d, &mut st)?;
        assert!(!globals.contains_key("zwp_virtual_keyboard_manager_v1"));
        assert!(!globals.contains_key("zwlr_virtual_pointer_manager_v1"));
        drop(cli);
        Ok(())
    }
}
