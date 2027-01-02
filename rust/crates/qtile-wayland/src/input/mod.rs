//! Shared input dispatcher, hit-testing, focus, and grab hooks across backends.

pub(crate) mod gesture;
pub(crate) mod keyboard;
pub(crate) mod pointer;
pub(crate) mod touch;

use crate::{display::State, seat, xdg};
use qtile_core::{Effect, Event, Rect, WindowId};
use smithay::{
    backend::input::{
        ButtonState, Device, DeviceCapability, InputBackend, InputEvent, KeyState,
        KeyboardKeyEvent, PointerButtonEvent, PointerMotionEvent,
    },
    desktop::{
        PopupManager, WindowSurfaceType,
        utils::{bbox_from_surface_tree, under_from_surface_tree},
    },
    input::{
        Seat,
        keyboard::{KeyboardTarget, KeysymHandle, ModifiersState},
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{IsAlive, Logical, Point, SERIAL_COUNTER, Serial},
};

/// Focus target abstraction shared across input routing and future shell/lock/X11 tracks.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FocusTarget {
    Wayland(WlSurface),
    #[cfg(feature = "xwayland")]
    X11 {
        x11: Box<smithay::xwayland::X11Surface>,
        wl: WlSurface,
    },
}

impl FocusTarget {
    pub(crate) fn surface(&self) -> &WlSurface {
        match self {
            Self::Wayland(surface) => surface,
            #[cfg(feature = "xwayland")]
            Self::X11 { wl, .. } => wl,
        }
    }
}

impl smithay::wayland::seat::WaylandFocus for FocusTarget {
    fn wl_surface(&self) -> Option<std::borrow::Cow<'_, WlSurface>> {
        Some(std::borrow::Cow::Borrowed(self.surface()))
    }
}

impl From<FocusTarget> for WlSurface {
    fn from(target: FocusTarget) -> Self {
        match target {
            FocusTarget::Wayland(surface) => surface,
            #[cfg(feature = "xwayland")]
            FocusTarget::X11 { wl, .. } => wl,
        }
    }
}

impl From<smithay::desktop::PopupKind> for FocusTarget {
    fn from(popup: smithay::desktop::PopupKind) -> Self {
        Self::Wayland(popup.wl_surface().clone())
    }
}

impl IsAlive for FocusTarget {
    fn alive(&self) -> bool {
        match self {
            Self::Wayland(surface) => surface.alive(),
            #[cfg(feature = "xwayland")]
            Self::X11 { x11, wl } => x11.alive() && wl.alive(),
        }
    }
}

impl KeyboardTarget<State> for FocusTarget {
    fn enter(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        match self {
            Self::Wayland(s) => KeyboardTarget::enter(s, seat, data, keys, serial),
            #[cfg(feature = "xwayland")]
            Self::X11 { x11, .. } => KeyboardTarget::enter(x11.as_ref(), seat, data, keys, serial),
        }
    }

    fn leave(&self, seat: &Seat<State>, data: &mut State, serial: Serial) {
        match self {
            Self::Wayland(s) => KeyboardTarget::leave(s, seat, data, serial),
            #[cfg(feature = "xwayland")]
            Self::X11 { x11, .. } => KeyboardTarget::leave(x11.as_ref(), seat, data, serial),
        }
    }

    fn key(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        key: KeysymHandle<'_>,
        state: KeyState,
        serial: Serial,
        time: u32,
    ) {
        match self {
            Self::Wayland(s) => KeyboardTarget::key(s, seat, data, key, state, serial, time),
            #[cfg(feature = "xwayland")]
            Self::X11 { x11, .. } => {
                KeyboardTarget::key(x11.as_ref(), seat, data, key, state, serial, time)
            }
        }
    }

    fn modifiers(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        match self {
            Self::Wayland(s) => KeyboardTarget::modifiers(s, seat, data, modifiers, serial),
            #[cfg(feature = "xwayland")]
            Self::X11 { x11, .. } => {
                KeyboardTarget::modifiers(x11.as_ref(), seat, data, modifiers, serial)
            }
        }
    }
}

pub(crate) struct Hit {
    pub(crate) target: FocusTarget,
    pub(crate) origin: Point<f64, Logical>,
}

pub(crate) fn output_rects(state: &State) -> Vec<Rect> {
    state
        .outputs
        .entries()
        .iter()
        .filter_map(|e| e.logical_rect())
        .collect()
}

fn contains_point(r: Rect, p: Point<f64, Logical>) -> bool {
    let (w, h) = r.size.dimensions();
    p.x >= f64::from(r.x)
        && p.x < f64::from(r.x) + f64::from(w)
        && p.y >= f64::from(r.y)
        && p.y < f64::from(r.y) + f64::from(h)
}

type SurfaceHit = (WlSurface, Point<f64, Logical>);

fn hit_placement(
    surface: &WlSurface,
    placement: qtile_core::layout::Placement,
    cached_origin: Option<(i32, i32)>,
    location: Point<f64, Logical>,
) -> Option<Option<SurfaceHit>> {
    let (pw, ph) = placement.size.dimensions();
    let b = i64::from(placement.border);
    let (x0, y0) = (i64::from(placement.x) + b, i64::from(placement.y) + b);
    let (x1, y1) = (x0 + i64::from(pw), y0 + i64::from(ph));
    let in_content = location.x >= x0 as f64
        && location.x < x1 as f64
        && location.y >= y0 as f64
        && location.y < y1 as f64;
    if in_content {
        let (gx, gy) =
            cached_origin.unwrap_or_else(|| bbox_from_surface_tree(surface, (0, 0)).loc.into());
        let (Ok(sx), Ok(sy)) = (
            i32::try_from(x0 - i64::from(gx)),
            i32::try_from(y0 - i64::from(gy)),
        ) else {
            return None;
        };
        return under_from_surface_tree(surface, location, (sx, sy), WindowSurfaceType::ALL)
            .map(|(s, o)| Some((s, o.to_f64())));
    }
    let in_border = b > 0
        && location.x >= (x0 - b) as f64
        && location.x < (x1 + b) as f64
        && location.y >= (y0 - b) as f64
        && location.y < (y1 + b) as f64;
    in_border.then_some(None)
}

fn hit_layer_popups(
    state: &State,
    layer: crate::render::Layer,
    location: Point<f64, Logical>,
) -> Option<Hit> {
    for (root, (lx, ly)) in crate::proto::layer_shell::hit_targets(state, layer) {
        for (popup, rel) in PopupManager::popups_for_surface(&root) {
            let loc = popup.geometry().loc;
            let px = i64::from(lx) + i64::from(rel.x) - i64::from(loc.x);
            let py = i64::from(ly) + i64::from(rel.y) - i64::from(loc.y);
            let (Ok(px), Ok(py)) = (i32::try_from(px), i32::try_from(py)) else {
                continue;
            };
            if let Some((surface, origin)) = under_from_surface_tree(
                popup.wl_surface(),
                location,
                (px, py),
                WindowSurfaceType::ALL,
            ) {
                return Some(Hit {
                    target: FocusTarget::Wayland(surface),
                    origin: origin.to_f64(),
                });
            }
        }
    }
    None
}

fn hit_layer_surfaces(
    state: &State,
    layer: crate::render::Layer,
    location: Point<f64, Logical>,
) -> Option<Hit> {
    for (root, (lx, ly)) in crate::proto::layer_shell::hit_targets(state, layer) {
        if let Some((surface, origin)) =
            under_from_surface_tree(&root, location, (lx, ly), WindowSurfaceType::ALL)
        {
            return Some(Hit {
                target: FocusTarget::Wayland(surface),
                origin: origin.to_f64(),
            });
        }
    }
    None
}

/// Hit-test mapped layer surfaces and windows in descending Z-order across all outputs.
///
/// Returns `(surface_hit, window_for_click_focus)`, allowing border clicks to focus
/// without sending surface-local pointer events outside client content.
pub(crate) fn hit_test(
    state: &State,
    location: Point<f64, Logical>,
) -> (Option<Hit>, Option<WindowId>) {
    if state.core.is_locked() {
        return (crate::proto::session_lock::hit_test(state, location), None);
    }
    let outputs = output_rects(state);
    if !outputs.is_empty() && !outputs.iter().any(|&r| contains_point(r, location)) {
        return (None, None);
    }
    // Match render.rs 12-layer Z-order: Overlay -> Top (+ lower-layer popups) -> Windows -> Bottom -> Background.
    if let Some(hit) = hit_layer_popups(state, crate::render::Layer::Overlay, location)
        .or_else(|| hit_layer_surfaces(state, crate::render::Layer::Overlay, location))
        .or_else(|| hit_layer_popups(state, crate::render::Layer::Top, location))
        .or_else(|| hit_layer_popups(state, crate::render::Layer::Bottom, location))
        .or_else(|| hit_layer_popups(state, crate::render::Layer::Background, location))
        .or_else(|| hit_layer_surfaces(state, crate::render::Layer::Top, location))
    {
        return (Some(hit), None);
    }
    for win in state.windows.visible_top_down() {
        for (popup, rel) in PopupManager::popups_for_surface(win.surface) {
            let Some((px, py)) =
                crate::proto::popup::popup_origin(win.placement, rel, popup.geometry().loc)
            else {
                continue;
            };
            if let Some((surface, origin)) = under_from_surface_tree(
                popup.wl_surface(),
                location,
                (px, py),
                WindowSurfaceType::ALL,
            ) {
                return (
                    Some(Hit {
                        target: FocusTarget::Wayland(surface),
                        origin: origin.to_f64(),
                    }),
                    Some(win.id),
                );
            }
        }
    }
    // shortcut: hit-tests X11 before Wayland in Layer::Layout, unify with Core Z-order when Phase 3 floating windows land.
    #[cfg(feature = "xwayland")]
    for layer in [
        crate::render::Layer::BringToFront,
        crate::render::Layer::Layout,
    ] {
        let is_override = layer == crate::render::Layer::BringToFront;
        for win in state.xwayland.windows.scene_windows() {
            if win.layer != layer {
                continue;
            }
            let Some(hit) = hit_placement(win.surface, win.placement, None, location) else {
                continue;
            };
            let target = hit.and_then(|(s, origin)| {
                let target = state.xwayland.windows.hit_target(is_override, win.id, &s)?;
                Some(Hit { target, origin })
            });
            return (target, if is_override { None } else { win.id });
        }
    }
    for win in state.windows.visible_top_down() {
        if let Some(hit) = hit_placement(win.surface, win.placement, win.origin, location) {
            return (
                hit.map(|(s, origin)| Hit {
                    target: FocusTarget::Wayland(s),
                    origin,
                }),
                Some(win.id),
            );
        }
    }
    let lower = hit_layer_surfaces(state, crate::render::Layer::Bottom, location)
        .or_else(|| hit_layer_surfaces(state, crate::render::Layer::Background, location));
    (lower, None)
}

/// Apply click focus across `OnDemand` layer surfaces and managed windows.
pub(crate) fn on_pointer_press(state: &mut State, location: Point<f64, Logical>) {
    if state.core.is_locked() || crate::proto::layer_shell::has_exclusive_keyboard(state) {
        return;
    }
    let (hit, win_id) = hit_test(state, location);
    if let Some(ref h) = hit
        && crate::proto::layer_shell::is_on_demand_surface(state, h.target.surface())
    {
        let surf = h.target.surface().clone();
        if let Some(kb) = state.seat.seat.get_keyboard()
            && kb.current_focus().as_ref().map(|f| f.surface()) != Some(&surf)
        {
            crate::proto::popup::dismiss_for_focus_change(state, Some(&surf));
            kb.set_focus(
                state,
                Some(FocusTarget::Wayland(surf)),
                SERIAL_COUNTER.next_serial(),
            );
        }
        return;
    }
    let kb_on_layer = state
        .seat
        .seat
        .get_keyboard()
        .and_then(|kb| kb.current_focus())
        .is_some_and(|s| crate::proto::layer_shell::is_on_demand_surface(state, s.surface()));
    if let Some(id) = win_id {
        if state.core.focus() != Some(id) {
            focus_window(state, id, state.seat.general.bring_front_click);
        } else if kb_on_layer {
            let win = state
                .windows
                .visible_top_down()
                .find(|w| w.id == id)
                .map(|w| FocusTarget::Wayland(w.surface.clone()));
            if let Some(kb) = state.seat.seat.get_keyboard() {
                kb.set_focus(state, win, SERIAL_COUNTER.next_serial());
            }
        }
    } else if kb_on_layer {
        let win = state
            .windows
            .visible_top_down()
            .find(|w| w.focused)
            .map(|w| FocusTarget::Wayland(w.surface.clone()));
        let clear = win.is_none();
        if let Some(kb) = state.seat.seat.get_keyboard() {
            kb.set_focus(state, win, SERIAL_COUNTER.next_serial());
        }
        if clear {
            crate::proto::selection::clear_focus(&state.display, &state.seat.seat);
            state.seat.keyboard.cancel_repeat_if_idle();
        }
    }
}

/// Focus a window in `Core` without warping, optionally raising it on click.
pub(crate) fn focus_window(state: &mut State, id: WindowId, raise: bool) {
    if state.core.is_locked() {
        return;
    }
    if raise {
        xdg::apply(state, &[Effect::Raise(id)]);
    }
    if state.core.focus() != Some(id) {
        let effects = state.core.handle(Event::Focus {
            window: id,
            warp: false,
        });
        xdg::apply(state, &effects);
    }
}

/// Cancel active pointer, touch, and gesture grabs on host focus loss, lock, or popup teardown.
pub(crate) fn cancel_grabs(state: &mut State) {
    crate::proto::popup::dismiss_all(state);
    crate::proto::pointer_constraints::deactivate_active(state, true);
    keyboard::cancel_repeat(state);
    gesture::cancel(state);
    if let Some(pointer) = state.seat.seat.get_pointer()
        && pointer.is_grabbed()
    {
        pointer.unset_grab(state, SERIAL_COUNTER.next_serial(), state.seat.last_time);
    }
    if let Some(touch) = state.seat.seat.get_touch() {
        touch.cancel(state);
    }
}

pub(crate) use crate::proto::idle::activity as on_activity;

/// Apply pointer-related `Core` effects after window placements update.
///
/// Honor `general.cursor_warp` (matching baseline `group.py:154`,
/// `wayland/window.py:274`, and `wayland/core.py:585`; note
/// `core/manager.py:1034-1046` passes `warp=True` unconditionally to
/// focus, while explicit `Backend::apply(WarpPointer)` warps directly).
pub(crate) fn apply_effects(state: &mut State, effects: &[Effect]) {
    if !state.seat.general.cursor_warp {
        return;
    }
    for effect in effects {
        if let Effect::WarpPointer { x, y } = *effect {
            pointer::warp(state, Point::from((f64::from(x), f64::from(y))));
        }
    }
}

/// Generic `InputBackend` dispatcher shared by winit and future libinput backends.
pub(crate) fn handle_event<B: InputBackend>(state: &mut State, event: InputEvent<B>) {
    use smithay::backend::input::Event as _;
    let drop_non_release = state.core.is_locked() && !state.proto.session_lock.has_surfaces();
    if drop_non_release
        && (matches!(
            event,
            InputEvent::PointerMotion { .. }
                | InputEvent::PointerMotionAbsolute { .. }
                | InputEvent::PointerAxis { .. }
                | InputEvent::GestureSwipeBegin { .. }
                | InputEvent::GestureSwipeUpdate { .. }
                | InputEvent::GesturePinchBegin { .. }
                | InputEvent::GesturePinchUpdate { .. }
                | InputEvent::GestureHoldBegin { .. }
                | InputEvent::TouchDown { .. }
                | InputEvent::TouchMotion { .. }
        ) || matches!(&event, InputEvent::PointerButton { event } if event.state() == ButtonState::Pressed))
    {
        on_activity(state);
    }
    match event {
        InputEvent::DeviceAdded { device } => {
            keyboard::record_device(state, &device);
            if device.has_capability(DeviceCapability::Touch) {
                state.seat.add_touch_device(device.id());
            }
            if device.has_capability(DeviceCapability::Keyboard) && state.core.is_locked() {
                crate::proto::session_lock::guard_keyboard_focus(state);
            }
        }
        InputEvent::DeviceRemoved { device } => {
            keyboard::remove_device(state, &device);
            if state.seat.remove_touch_device(&device.id()) {
                if let Some(touch) = state.seat.seat.get_touch() {
                    touch.cancel(state);
                }
                state.seat.seat.remove_touch();
            }
        }
        InputEvent::Keyboard { event } => {
            on_activity(state);
            seat::handle_key(state, event.key_code(), event.state(), event.time_msec());
        }
        InputEvent::PointerMotion { event } if !drop_non_release => {
            on_activity(state);
            if !gesture::drag_motion(state, event.delta(), event.time_msec()) {
                pointer::motion::<B>(state, event);
            }
        }
        InputEvent::PointerMotionAbsolute { event } if !drop_non_release => {
            on_activity(state);
            if !gesture::drag_motion_abs::<B>(state, &event) {
                pointer::motion_absolute::<B>(state, event);
            }
        }
        InputEvent::PointerButton { event }
            if !drop_non_release || event.state() == ButtonState::Released =>
        {
            on_activity(state);
            let consumed = match event.state() {
                ButtonState::Pressed => {
                    gesture::drag_begin(state, event.button_code(), event.time_msec())
                }
                ButtonState::Released => {
                    gesture::drag_end(state, event.button_code(), event.time_msec())
                }
            };
            if !consumed {
                pointer::button::<B>(state, event);
            }
        }
        InputEvent::PointerAxis { event } if !drop_non_release => {
            on_activity(state);
            pointer::axis::<B>(state, event);
        }
        InputEvent::GestureSwipeBegin { event } if !drop_non_release => {
            on_activity(state);
            gesture::swipe_begin::<B>(state, event);
        }
        InputEvent::GestureSwipeUpdate { event } if !drop_non_release => {
            on_activity(state);
            gesture::swipe_update::<B>(state, event);
        }
        InputEvent::GestureSwipeEnd { event } => gesture::swipe_end::<B>(state, event),
        InputEvent::GesturePinchBegin { event } if !drop_non_release => {
            on_activity(state);
            gesture::pinch_begin::<B>(state, event);
        }
        InputEvent::GesturePinchUpdate { event } if !drop_non_release => {
            on_activity(state);
            gesture::pinch_update::<B>(state, event);
        }
        InputEvent::GesturePinchEnd { event } => gesture::pinch_end::<B>(state, event),
        InputEvent::GestureHoldBegin { event } if !drop_non_release => {
            on_activity(state);
            gesture::hold_begin::<B>(state, event);
        }
        InputEvent::GestureHoldEnd { event } => gesture::hold_end::<B>(state, event),
        InputEvent::TouchDown { event } if !drop_non_release => {
            on_activity(state);
            touch::down::<B>(state, event);
        }
        InputEvent::TouchUp { event } => {
            on_activity(state);
            touch::up::<B>(state, event);
        }
        InputEvent::TouchMotion { event } if !drop_non_release => {
            on_activity(state);
            touch::motion::<B>(state, event);
        }
        InputEvent::TouchFrame { event } => touch::frame::<B>(state, event),
        InputEvent::TouchCancel { event } => touch::cancel::<B>(state, event),
        _ => {}
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::display::tests::Harness;
    use qtile_core::{Core, OutputSize, layout::Layout};
    use smithay::{
        backend::input::{
            AbsolutePositionEvent, Axis, AxisRelativeDirection, AxisSource, ButtonState,
            PointerAxisEvent, PointerButtonEvent, PointerMotionEvent, TouchCancelEvent,
            TouchDownEvent, TouchEvent, TouchFrameEvent, TouchMotionEvent, TouchSlot, TouchUpEvent,
            UnusedEvent,
        },
        reexports::{
            wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel},
            wayland_server::Display,
        },
    };
    use std::{error::Error, num::NonZeroU32, path::PathBuf};
    use wayland_client::protocol::{
        wl_buffer, wl_pointer, wl_seat, wl_shm, wl_shm_pool, wl_surface,
    };

    type TestResult = Result<(), Box<dyn Error>>;

    struct FakeInput;
    #[derive(PartialEq, Eq, Hash)]
    struct FakeDev(&'static str, bool);
    impl Device for FakeDev {
        fn id(&self) -> String {
            self.0.into()
        }
        fn name(&self) -> String {
            self.0.into()
        }
        fn has_capability(&self, cap: DeviceCapability) -> bool {
            (self.1 && cap == DeviceCapability::Touch)
                || (!self.1 && cap == DeviceCapability::Pointer)
        }
        fn usb_id(&self) -> Option<(u32, u32)> {
            None
        }
        fn syspath(&self) -> Option<PathBuf> {
            None
        }
    }
    macro_rules! fake_ev {
        ($($t:ty),+) => {
            $(impl smithay::backend::input::Event<FakeInput> for $t {
                fn time(&self) -> u64 { 1000 }
                fn device(&self) -> FakeDev { FakeDev("mouse", false) }
            })+
        };
    }
    struct Rel(f64, f64);
    struct Btn(u32, ButtonState);
    struct Ax(AxisSource, Option<f64>, Option<f64>);
    struct TPos(u32, f64, f64);
    struct TId(u32);
    struct TEmpty;
    fake_ev!(Rel, Btn, Ax, TPos, TId, TEmpty);
    impl PointerMotionEvent<FakeInput> for Rel {
        fn delta_x(&self) -> f64 {
            self.0
        }
        fn delta_y(&self) -> f64 {
            self.1
        }
        fn delta_x_unaccel(&self) -> f64 {
            self.0
        }
        fn delta_y_unaccel(&self) -> f64 {
            self.1
        }
    }
    impl PointerButtonEvent<FakeInput> for Btn {
        fn button_code(&self) -> u32 {
            self.0
        }
        fn state(&self) -> ButtonState {
            self.1
        }
    }
    impl PointerAxisEvent<FakeInput> for Ax {
        fn amount(&self, a: Axis) -> Option<f64> {
            (a == Axis::Vertical).then_some(self.1).flatten()
        }
        fn amount_v120(&self, a: Axis) -> Option<f64> {
            (a == Axis::Vertical).then_some(self.2).flatten()
        }
        fn source(&self) -> AxisSource {
            self.0
        }
        fn relative_direction(&self, _: Axis) -> AxisRelativeDirection {
            AxisRelativeDirection::Identical
        }
    }
    impl TouchEvent<FakeInput> for TPos {
        fn slot(&self) -> TouchSlot {
            Some(self.0).into()
        }
    }
    impl AbsolutePositionEvent<FakeInput> for TPos {
        fn x(&self) -> f64 {
            self.1
        }
        fn y(&self) -> f64 {
            self.2
        }
        fn x_transformed(&self, w: i32) -> f64 {
            self.1 * f64::from(w)
        }
        fn y_transformed(&self, h: i32) -> f64 {
            self.2 * f64::from(h)
        }
    }
    impl TouchDownEvent<FakeInput> for TPos {}
    impl TouchMotionEvent<FakeInput> for TPos {}
    impl TouchEvent<FakeInput> for TId {
        fn slot(&self) -> TouchSlot {
            Some(self.0).into()
        }
    }
    impl TouchUpEvent<FakeInput> for TId {}
    impl TouchCancelEvent<FakeInput> for TId {}
    impl TouchFrameEvent<FakeInput> for TEmpty {}
    impl InputBackend for FakeInput {
        type Device = FakeDev;
        type KeyboardKeyEvent = UnusedEvent;
        type PointerAxisEvent = Ax;
        type PointerButtonEvent = Btn;
        type PointerMotionEvent = Rel;
        type PointerMotionAbsoluteEvent = UnusedEvent;
        type GestureSwipeBeginEvent = UnusedEvent;
        type GestureSwipeUpdateEvent = UnusedEvent;
        type GestureSwipeEndEvent = UnusedEvent;
        type GesturePinchBeginEvent = UnusedEvent;
        type GesturePinchUpdateEvent = UnusedEvent;
        type GesturePinchEndEvent = UnusedEvent;
        type GestureHoldBeginEvent = UnusedEvent;
        type GestureHoldEndEvent = UnusedEvent;
        type TouchDownEvent = TPos;
        type TouchUpEvent = TId;
        type TouchMotionEvent = TPos;
        type TouchCancelEvent = TId;
        type TouchFrameEvent = TEmpty;
        type TabletToolAxisEvent = UnusedEvent;
        type TabletToolProximityEvent = UnusedEvent;
        type TabletToolTipEvent = UnusedEvent;
        type TabletToolButtonEvent = UnusedEvent;
        type SwitchToggleEvent = UnusedEvent;
        type SpecialEvent = UnusedEvent;
    }

    struct Client {
        h: Harness,
        _ptr: wl_pointer::WlPointer,
        _pool: wl_shm_pool::WlShmPool,
        _buf: wl_buffer::WlBuffer,
        _surf: wl_surface::WlSurface,
        _xdg: xdg_surface::XdgSurface,
        _top: xdg_toplevel::XdgToplevel,
    }

    impl Client {
        fn map(
            d: &mut Display<State>,
            st: &mut State,
            title: &str,
        ) -> Result<Self, Box<dyn Error>> {
            let mut h = Harness::connect(d, st)?;
            let ptr = h.probe.seat.as_ref().unwrap().get_pointer(&h.qh, ());
            let (w, ht) = (400i32, 600i32);
            let pool = h.pool(w * ht * 4);
            let buf = pool.create_buffer(0, w, ht, w * 4, wl_shm::Format::Argb8888, &h.qh, 1);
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
                _ptr: ptr,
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
        let cols = NonZeroU32::new(2).ok_or("bad cols")?;
        let layout = Layout::columns(cols, 0, 0, [0; 4], [0; 4]);
        let core = Core::with_groups(size, [("a".into(), vec![layout], 0)]).ok_or("bad core")?;
        Ok(crate::display::tests::setup_with(core, None))
    }

    #[test]
    fn multi_output_clamp_jumps_gap_without_trapping() -> TestResult {
        let s = OutputSize::new(800, 600).ok_or("bad size")?;
        let rects = [
            Rect {
                x: 0,
                y: 0,
                size: s,
            },
            Rect {
                x: 1000,
                y: 0,
                size: s,
            },
        ];
        assert_eq!(
            pointer::clamp_absolute(&rects, (850.0, 300.0).into()),
            (799.0, 300.0).into()
        );
        assert_eq!(
            pointer::clamp_absolute(&rects, (950.0, 300.0).into()),
            (1000.0, 300.0).into()
        );
        assert_eq!(
            pointer::clamp_relative(&rects, (795.0, 300.0).into(), (10.0, 0.0).into()),
            (1000.0, 300.0).into()
        );
        assert_eq!(
            pointer::clamp_relative(&rects, (1000.0, 300.0).into(), (-10.0, 0.0).into()),
            (799.0, 300.0).into()
        );
        assert_eq!(
            pointer::clamp_relative(&rects, (1795.0, 300.0).into(), (10.0, 0.0).into()),
            (1799.0, 300.0).into()
        );
        Ok(())
    }

    #[test]
    fn focus_policy_implicit_grab_axis_and_warp() -> TestResult {
        let (mut d, mut st) = cols_state()?;
        let (mut c1, mut c2) = (
            Client::map(&mut d, &mut st, "l")?,
            Client::map(&mut d, &mut st, "r")?,
        );
        let ptr = st.seat.seat.get_pointer().unwrap();
        // cursor_warp defaults to false: Core WarpPointer effects are suppressed until enabled.
        apply_effects(&mut st, &[Effect::WarpPointer { x: 50, y: 50 }]);
        assert_eq!(ptr.current_location(), (0.0, 0.0).into());
        st.seat.general.cursor_warp = true;
        // Window 2 is focused on map; warp onto window 1 and hover (follow_mouse_focus = true).
        apply_effects(&mut st, &[Effect::WarpPointer { x: 50, y: 50 }]);
        assert_eq!(ptr.current_location(), (50.0, 50.0).into());
        // Non-finite deltas and warps are ignored without poisoning pointer coordinates.
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::PointerMotion {
                event: Rel(f64::NAN, f64::INFINITY),
            },
        );
        pointer::warp(&mut st, (f64::NEG_INFINITY, f64::NAN).into());
        assert_eq!(ptr.current_location(), (50.0, 50.0).into());
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::PointerAxis {
                event: Ax(AxisSource::Finger, Some(f64::NAN), Some(f64::INFINITY)),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::TouchDown {
                event: TPos(9, f64::NAN, 0.25),
            },
        );
        assert!(st.seat.seat.get_touch().is_none());
        let s1 = ptr.current_focus().unwrap();
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::PointerMotion {
                event: Rel(10.0, 0.0),
            },
        );
        assert_eq!(st.core.focus(), Some(WindowId(1)));
        // Disable follow_mouse_focus: hover updates pointer focus only; click focuses.
        st.seat.general.follow_mouse_focus = false;
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::PointerMotion {
                event: Rel(500.0, 0.0),
            },
        );
        assert_eq!(st.core.focus(), Some(WindowId(1)));
        let s2 = ptr.current_focus().unwrap();
        assert_ne!(s1, s2);
        st.seat.general.bring_front_click = true;
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::PointerButton {
                event: Btn(272, ButtonState::Pressed),
            },
        );
        assert_eq!(st.core.focus(), Some(WindowId(2)));
        assert_eq!(st.windows.order().last(), Some(&WindowId(2)));
        // Implicit grab holds pointer focus on window 2 while dragging back over window 1.
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::PointerMotion {
                event: Rel(-500.0, 0.0),
            },
        );
        assert_eq!(ptr.current_focus().as_ref(), Some(&s2));
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::PointerButton {
                event: Btn(272, ButtonState::Released),
            },
        );
        assert_eq!(ptr.current_focus().as_ref(), Some(&s1));
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::PointerAxis {
                event: Ax(AxisSource::Wheel, None, Some(-120.0)),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::PointerAxis {
                event: Ax(AxisSource::Finger, Some(12.5), None),
            },
        );
        c1.h.sync(&mut d, &mut st)?;
        c2.h.sync(&mut d, &mut st)?;
        assert!(c1.h.probe.pointer_events.contains(&"axis"));
        assert!(c1.h.probe.pointer_events.contains(&"enter"));
        assert!(c2.h.probe.pointer_events.contains(&"button"));
        Ok(())
    }

    #[test]
    fn seat_omits_touch_until_touch_device_attaches() -> TestResult {
        let (mut d, mut st) = cols_state()?;
        let mut c = Client::map(&mut d, &mut st, "t")?;
        let pk = wl_seat::Capability::Pointer | wl_seat::Capability::Keyboard;
        assert_eq!(c.h.probe.caps, Some(pk));
        assert!(st.seat.seat.get_touch().is_none());
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::DeviceAdded {
                device: FakeDev("mouse", false),
            },
        );
        c.h.sync(&mut d, &mut st)?;
        assert_eq!(c.h.probe.caps, Some(pk));
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::DeviceAdded {
                device: FakeDev("touch-1", true),
            },
        );
        c.h.sync(&mut d, &mut st)?;
        assert_eq!(c.h.probe.caps, Some(pk | wl_seat::Capability::Touch));
        let _wt = c.h.probe.seat.as_ref().unwrap().get_touch(&c.h.qh, ());
        c.h.sync(&mut d, &mut st)?;
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::TouchDown {
                event: TPos(0, 0.25, 0.25),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::TouchMotion {
                event: TPos(0, 0.3, 0.3),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::TouchFrame { event: TEmpty },
        );
        handle_event(&mut st, InputEvent::<FakeInput>::TouchUp { event: TId(0) });
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::TouchDown {
                event: TPos(1, 0.25, 0.25),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::TouchCancel { event: TId(1) },
        );
        c.h.sync(&mut d, &mut st)?;
        assert_eq!(
            c.h.probe.touch_events,
            ["down", "motion", "frame", "up", "down", "cancel"]
        );
        // Removing one of two touch devices keeps wl_touch; removing the last cancels and drops it.
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::DeviceAdded {
                device: FakeDev("touch-2", true),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::DeviceRemoved {
                device: FakeDev("mouse", false),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::DeviceRemoved {
                device: FakeDev("touch-1", true),
            },
        );
        c.h.sync(&mut d, &mut st)?;
        assert_eq!(c.h.probe.caps, Some(pk | wl_seat::Capability::Touch));
        assert!(st.seat.seat.get_touch().is_some());
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::TouchDown {
                event: TPos(2, 0.25, 0.25),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeInput>::DeviceRemoved {
                device: FakeDev("touch-2", true),
            },
        );
        c.h.sync(&mut d, &mut st)?;
        assert_eq!(c.h.probe.caps, Some(pk));
        assert!(st.seat.seat.get_touch().is_none());
        assert_eq!(c.h.probe.touch_events.last().copied(), Some("cancel"));
        Ok(())
    }

    #[test]
    fn upper_window_border_blocks_lower_window_hit_test() -> TestResult {
        let (mut d, mut st) = cols_state()?;
        let (_c1, _c2) = (
            Client::map(&mut d, &mut st, "low")?,
            Client::map(&mut d, &mut st, "high")?,
        );
        let size = OutputSize::new(200, 200).ok_or("bad size")?;
        let low = qtile_core::layout::Placement {
            x: 0,
            y: 0,
            border: 0,
            size,
        };
        let high = qtile_core::layout::Placement {
            x: 50,
            y: 50,
            border: 10,
            size,
        };
        xdg::apply(
            &mut st,
            &[
                Effect::Place(WindowId(1), low),
                Effect::Place(WindowId(2), high),
                Effect::Raise(WindowId(2)),
            ],
        );
        let (surf, win) = hit_test(&st, (55.0, 55.0).into());
        assert!(surf.is_none());
        assert_eq!(win, Some(WindowId(2)));
        Ok(())
    }
}
