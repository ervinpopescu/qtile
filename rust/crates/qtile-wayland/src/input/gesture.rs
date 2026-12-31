//! Touchpad gesture and pointer drag binding dispatch and client forwarding.

use super::{
    output_rects,
    pointer::{clamp_absolute, clamp_relative, is_finite_point, output_bbox},
};
use crate::{display::State, seat};
use qtile_config::GestureKind;
use qtile_core::{
    LockState,
    keys::{KeyAction, Modifiers},
};
use serde_json::{Number, Value};
use smithay::{
    backend::input::{
        AbsolutePositionEvent, Event as _, GestureBeginEvent as _, GestureEndEvent as _,
        GesturePinchUpdateEvent as _, GestureSwipeUpdateEvent as _, InputBackend,
    },
    input::pointer::{
        GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent,
        GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
        GestureSwipeUpdateEvent,
    },
    utils::{Logical, Point, SERIAL_COUNTER},
};

/// Validated gesture or drag binding stored on the seat.
#[derive(Debug, Clone)]
pub struct RuntimeGesture {
    pub(crate) kind: GestureKind,
    /// Finger count for swipe/pinch or Linux input button code for drag.
    pub(crate) trigger: u32,
    pub(crate) modifiers: Modifiers,
    pub(crate) start: Option<KeyAction>,
    pub(crate) run: Vec<KeyAction>,
    pub(crate) warp_pointer: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveKind {
    Swipe,
    Pinch,
    Drag(u32),
}

#[derive(Debug, Clone, Copy)]
struct ActiveGesture {
    kind: ActiveKind,
    /// Index into `bindings`, or `None` after reload/suppression while swallowing end/release.
    binding: Option<usize>,
    warp_pointer: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverlapKind {
    Swipe,
    Pinch,
    Hold,
}

#[derive(Debug, Default)]
struct SuppressedOverlaps {
    swipe: usize,
    pinch: usize,
    hold: usize,
}

impl SuppressedOverlaps {
    fn slot(&mut self, kind: OverlapKind) -> &mut usize {
        match kind {
            OverlapKind::Swipe => &mut self.swipe,
            OverlapKind::Pinch => &mut self.pinch,
            OverlapKind::Hold => &mut self.hold,
        }
    }

    fn begin(&mut self, kind: OverlapKind) {
        let slot = self.slot(kind);
        *slot = slot.saturating_add(1);
    }

    fn has(&self, kind: OverlapKind) -> bool {
        match kind {
            OverlapKind::Swipe => self.swipe > 0,
            OverlapKind::Pinch => self.pinch > 0,
            OverlapKind::Hold => self.hold > 0,
        }
    }

    fn end(&mut self, kind: OverlapKind) -> bool {
        let slot = self.slot(kind);
        if *slot == 0 {
            return false;
        }
        *slot -= 1;
        true
    }
}

/// Configured gesture bindings, active swallow state, and suppression flags.
#[derive(Debug, Default)]
pub(crate) struct GestureBindings {
    bindings: Vec<RuntimeGesture>,
    active: Option<ActiveGesture>,
    overlaps: SuppressedOverlaps,
    /// Suppression hook for R12 pointer constraints.
    pub(crate) pointer_constrained: bool,
    /// Suppression hook for R30 settling animations.
    pub(crate) settling: bool,
}

impl GestureBindings {
    /// Atomically replace bindings, detaching any in-flight gesture from old actions.
    pub(crate) fn replace_bindings(&mut self, next: Vec<RuntimeGesture>) {
        self.bindings = next;
        if let Some(active) = self.active.as_mut() {
            active.binding = None;
            active.warp_pointer = false;
        }
    }

    fn find(&self, kind: GestureKind, trigger: u32, mods: Modifiers) -> Option<usize> {
        [
            mods,
            mods.without(Modifiers::MOD2),
            mods.without(Modifiers::LOCK),
            mods.without(Modifiers::LOCK | Modifiers::MOD2),
        ]
        .into_iter()
        .find_map(|candidate| {
            self.bindings
                .iter()
                .position(|b| b.kind == kind && b.trigger == trigger && b.modifiers == candidate)
        })
    }
}

/// Return `true` when compositor gesture bindings must be suppressed.
pub(crate) fn is_suppressed(state: &State) -> bool {
    state.core.lock_state() != LockState::Unlocked
        || state.seat.gestures.pointer_constrained
        || state.seat.gestures.settling
}

/// Cancel any active compositor gesture or drag binding on focus loss or grab teardown.
pub(crate) fn cancel(state: &mut State) {
    state.seat.gestures.active = None;
    state.seat.gestures.overlaps = SuppressedOverlaps::default();
}

fn current_modifiers(state: &State) -> Modifiers {
    state
        .seat
        .seat
        .get_keyboard()
        .map_or(Modifiers::EMPTY, |kb| {
            seat::to_modifiers(&kb.modifier_state())
        })
}

fn run_start(state: &mut State, idx: usize) {
    if let Some(action) = state
        .seat
        .gestures
        .bindings
        .get(idx)
        .and_then(|b| b.start.clone())
    {
        seat::run_actions(state, vec![action]);
    }
}

fn append_args(actions: &mut [KeyAction], values: &[f64]) {
    for action in actions {
        if let KeyAction::Command { args, .. } = action {
            args.extend(
                values
                    .iter()
                    .copied()
                    .filter_map(|v| Number::from_f64(v).map(Value::Number)),
            );
        }
    }
}

fn run_update(state: &mut State, idx: usize, values: &[f64]) {
    let Some(mut actions) = state.seat.gestures.bindings.get(idx).map(|b| b.run.clone()) else {
        return;
    };
    if actions.is_empty() {
        return;
    }
    append_args(&mut actions, values);
    seat::run_actions(state, actions);
}

fn start_pointer_gesture(
    state: &mut State,
    kind: GestureKind,
    active_kind: ActiveKind,
    overlap_kind: OverlapKind,
    fingers: u32,
) -> bool {
    if state.seat.gestures.active.is_some() {
        state.seat.gestures.overlaps.begin(overlap_kind);
        return true;
    }
    if is_suppressed(state) {
        return false;
    }
    let mods = current_modifiers(state);
    let Some(idx) = state.seat.gestures.find(kind, fingers, mods) else {
        return false;
    };
    state.seat.gestures.active = Some(ActiveGesture {
        kind: active_kind,
        binding: Some(idx),
        warp_pointer: false,
    });
    run_start(state, idx);
    true
}

fn update_active(
    state: &mut State,
    expected: ActiveKind,
    overlap_kind: OverlapKind,
    values: &[f64],
) -> bool {
    let Some(active) = state.seat.gestures.active else {
        return state.seat.gestures.overlaps.has(overlap_kind);
    };
    if active.kind != expected {
        return true;
    }
    if is_suppressed(state) {
        if let Some(slot) = state.seat.gestures.active.as_mut() {
            slot.binding = None;
            slot.warp_pointer = false;
        }
        return true;
    }
    if let Some(idx) = active.binding {
        run_update(state, idx, values);
    }
    true
}

fn end_active(state: &mut State, expected: ActiveKind, overlap_kind: OverlapKind) -> bool {
    if state.seat.gestures.overlaps.end(overlap_kind) {
        return true;
    }
    if matches!(state.seat.gestures.active, Some(a) if a.kind == expected) {
        state.seat.gestures.active = None;
        return true;
    }
    false
}

pub(crate) fn swipe_begin<B: InputBackend>(state: &mut State, event: B::GestureSwipeBeginEvent) {
    let time = event.time_msec();
    state.seat.last_time = time;
    let fingers = event.fingers();
    if start_pointer_gesture(
        state,
        GestureKind::Swipe,
        ActiveKind::Swipe,
        OverlapKind::Swipe,
        fingers,
    ) {
        return;
    }
    if let Some(pointer) = state.seat.seat.get_pointer() {
        pointer.gesture_swipe_begin(
            state,
            &GestureSwipeBeginEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time,
                fingers,
            },
        );
    }
}

pub(crate) fn swipe_update<B: InputBackend>(state: &mut State, event: B::GestureSwipeUpdateEvent) {
    let delta = event.delta();
    if !is_finite_point(delta) {
        return;
    }
    let time = event.time_msec();
    state.seat.last_time = time;
    if update_active(
        state,
        ActiveKind::Swipe,
        OverlapKind::Swipe,
        &[delta.x, delta.y],
    ) {
        return;
    }
    if let Some(pointer) = state.seat.seat.get_pointer() {
        pointer.gesture_swipe_update(state, &GestureSwipeUpdateEvent { time, delta });
    }
}

pub(crate) fn swipe_end<B: InputBackend>(state: &mut State, event: B::GestureSwipeEndEvent) {
    let time = event.time_msec();
    state.seat.last_time = time;
    if end_active(state, ActiveKind::Swipe, OverlapKind::Swipe) {
        return;
    }
    if let Some(pointer) = state.seat.seat.get_pointer() {
        pointer.gesture_swipe_end(
            state,
            &GestureSwipeEndEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time,
                cancelled: event.cancelled(),
            },
        );
    }
}

pub(crate) fn pinch_begin<B: InputBackend>(state: &mut State, event: B::GesturePinchBeginEvent) {
    let time = event.time_msec();
    state.seat.last_time = time;
    let fingers = event.fingers();
    if start_pointer_gesture(
        state,
        GestureKind::Pinch,
        ActiveKind::Pinch,
        OverlapKind::Pinch,
        fingers,
    ) {
        return;
    }
    if let Some(pointer) = state.seat.seat.get_pointer() {
        pointer.gesture_pinch_begin(
            state,
            &GesturePinchBeginEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time,
                fingers,
            },
        );
    }
}

pub(crate) fn pinch_update<B: InputBackend>(state: &mut State, event: B::GesturePinchUpdateEvent) {
    let delta = event.delta();
    let (scale, rotation) = (event.scale(), event.rotation());
    if !is_finite_point(delta) || !scale.is_finite() || !rotation.is_finite() {
        return;
    }
    let time = event.time_msec();
    state.seat.last_time = time;
    if update_active(
        state,
        ActiveKind::Pinch,
        OverlapKind::Pinch,
        &[delta.x, delta.y, scale, rotation],
    ) {
        return;
    }
    if let Some(pointer) = state.seat.seat.get_pointer() {
        pointer.gesture_pinch_update(
            state,
            &GesturePinchUpdateEvent {
                time,
                delta,
                scale,
                rotation,
            },
        );
    }
}

pub(crate) fn pinch_end<B: InputBackend>(state: &mut State, event: B::GesturePinchEndEvent) {
    let time = event.time_msec();
    state.seat.last_time = time;
    if end_active(state, ActiveKind::Pinch, OverlapKind::Pinch) {
        return;
    }
    if let Some(pointer) = state.seat.seat.get_pointer() {
        pointer.gesture_pinch_end(
            state,
            &GesturePinchEndEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time,
                cancelled: event.cancelled(),
            },
        );
    }
}

pub(crate) fn hold_begin<B: InputBackend>(state: &mut State, event: B::GestureHoldBeginEvent) {
    let time = event.time_msec();
    state.seat.last_time = time;
    if state.seat.gestures.active.is_some() {
        state.seat.gestures.overlaps.begin(OverlapKind::Hold);
        return;
    }
    if let Some(pointer) = state.seat.seat.get_pointer() {
        pointer.gesture_hold_begin(
            state,
            &GestureHoldBeginEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time,
                fingers: event.fingers(),
            },
        );
    }
}

pub(crate) fn hold_end<B: InputBackend>(state: &mut State, event: B::GestureHoldEndEvent) {
    let time = event.time_msec();
    state.seat.last_time = time;
    if state.seat.gestures.overlaps.end(OverlapKind::Hold) {
        return;
    }
    if let Some(pointer) = state.seat.seat.get_pointer() {
        pointer.gesture_hold_end(
            state,
            &GestureHoldEndEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time,
                cancelled: event.cancelled(),
            },
        );
    }
}

pub(crate) fn drag_begin(state: &mut State, button: u32, time: u32) -> bool {
    if is_suppressed(state)
        || state.seat.gestures.active.is_some()
        || state
            .seat
            .seat
            .get_pointer()
            .is_some_and(|p| p.is_grabbed())
    {
        return false;
    }
    let mods = current_modifiers(state);
    let Some(idx) = state.seat.gestures.find(GestureKind::Drag, button, mods) else {
        return false;
    };
    let warp_pointer = state
        .seat
        .gestures
        .bindings
        .get(idx)
        .is_some_and(|b| b.warp_pointer);
    state.seat.last_time = time;
    state.seat.gestures.active = Some(ActiveGesture {
        kind: ActiveKind::Drag(button),
        binding: Some(idx),
        warp_pointer,
    });
    run_start(state, idx);
    true
}

pub(crate) fn drag_motion(state: &mut State, delta: Point<f64, Logical>, time: u32) -> bool {
    let Some(active) = state.seat.gestures.active else {
        return false;
    };
    let ActiveKind::Drag(_) = active.kind else {
        return false;
    };
    if !is_finite_point(delta) {
        return true;
    }
    state.seat.last_time = time;
    if is_suppressed(state) {
        if let Some(slot) = state.seat.gestures.active.as_mut() {
            slot.binding = None;
            slot.warp_pointer = false;
        }
        return true;
    }
    if active.warp_pointer
        && let Some(pointer) = state.seat.seat.get_pointer()
    {
        let rects = output_rects(state);
        let next = clamp_relative(&rects, pointer.current_location(), delta);
        if is_finite_point(next) {
            pointer.set_location(next);
        }
    }
    if let Some(idx) = active.binding {
        run_update(state, idx, &[delta.x, delta.y]);
    }
    true
}

pub(crate) fn drag_motion_abs<B: InputBackend>(
    state: &mut State,
    event: &B::PointerMotionAbsoluteEvent,
) -> bool {
    if !matches!(
        state.seat.gestures.active,
        Some(ActiveGesture {
            kind: ActiveKind::Drag(_),
            ..
        })
    ) {
        return false;
    }
    let Some(pointer) = state.seat.seat.get_pointer() else {
        return true;
    };
    let rects = output_rects(state);
    let Some((origin, size)) = output_bbox(&rects) else {
        return true;
    };
    let pos = event.position_transformed(size) + origin.to_f64();
    if !is_finite_point(pos) {
        return true;
    }
    let delta = clamp_absolute(&rects, pos) - pointer.current_location();
    drag_motion(state, delta, event.time_msec())
}

pub(crate) fn drag_end(state: &mut State, button: u32, time: u32) -> bool {
    if matches!(
        state.seat.gestures.active,
        Some(ActiveGesture {
            kind: ActiveKind::Drag(btn),
            ..
        }) if btn == button
    ) {
        state.seat.last_time = time;
        state.seat.gestures.active = None;
        return true;
    }
    false
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::{
        display::{self, State},
        input::{cancel_grabs, handle_event},
        reload,
    };
    use qtile_config::parse;
    use qtile_core::{Core, Event, OutputSize, layout::Layout};
    use rustix::fs::{MemfdFlags, memfd_create};
    use smithay::{
        backend::input::{
            ButtonState, Device, DeviceCapability, GestureBeginEvent, GestureEndEvent,
            GesturePinchBeginEvent as InPinchBegin, GesturePinchEndEvent as InPinchEnd,
            GesturePinchUpdateEvent as InPinchUpdate, GestureSwipeBeginEvent as InSwipeBegin,
            GestureSwipeEndEvent as InSwipeEnd, GestureSwipeUpdateEvent as InSwipeUpdate,
            InputEvent, PointerButtonEvent, PointerMotionEvent, UnusedEvent,
        },
        reexports::{
            wayland_protocols::{
                wp::pointer_gestures::zv1::client::{
                    zwp_pointer_gesture_hold_v1, zwp_pointer_gesture_pinch_v1,
                    zwp_pointer_gesture_swipe_v1, zwp_pointer_gestures_v1,
                },
                xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
            },
            wayland_server::Display,
        },
    };
    use std::{
        error::Error,
        fs::File,
        num::NonZeroU32,
        os::{
            fd::AsFd,
            unix::{fs::FileExt, net::UnixStream},
        },
        path::PathBuf,
    };
    use wayland_client::{
        Connection, Dispatch, EventQueue, QueueHandle, delegate_noop,
        protocol::{
            wl_buffer, wl_callback, wl_compositor, wl_pointer, wl_registry, wl_seat, wl_shm,
            wl_shm_pool, wl_surface,
        },
    };

    type TestResult = Result<(), Box<dyn Error>>;

    struct FakeIn;
    #[derive(PartialEq, Eq, Hash)]
    struct FakeDev;
    impl Device for FakeDev {
        fn id(&self) -> String {
            "pad".into()
        }
        fn name(&self) -> String {
            "pad".into()
        }
        fn has_capability(&self, c: DeviceCapability) -> bool {
            c == DeviceCapability::Pointer
        }
        fn usb_id(&self) -> Option<(u32, u32)> {
            None
        }
        fn syspath(&self) -> Option<PathBuf> {
            None
        }
    }
    macro_rules! ev {
        ($($t:ty),+) => {
            $(impl smithay::backend::input::Event<FakeIn> for $t {
                fn time(&self) -> u64 { 1000 }
                fn device(&self) -> FakeDev { FakeDev }
            })+
        };
    }
    struct Begin(u32);
    struct End(bool);
    struct SwipeUp(f64, f64);
    struct PinchUp(f64, f64, f64, f64);
    struct Btn(u32, ButtonState);
    struct Rel(f64, f64);
    ev!(Begin, End, SwipeUp, PinchUp, Btn, Rel);
    impl GestureBeginEvent<FakeIn> for Begin {
        fn fingers(&self) -> u32 {
            self.0
        }
    }
    impl InSwipeBegin<FakeIn> for Begin {}
    impl InPinchBegin<FakeIn> for Begin {}
    impl smithay::backend::input::GestureHoldBeginEvent<FakeIn> for Begin {}
    impl GestureEndEvent<FakeIn> for End {
        fn cancelled(&self) -> bool {
            self.0
        }
    }
    impl InSwipeEnd<FakeIn> for End {}
    impl InPinchEnd<FakeIn> for End {}
    impl smithay::backend::input::GestureHoldEndEvent<FakeIn> for End {}
    impl InSwipeUpdate<FakeIn> for SwipeUp {
        fn delta_x(&self) -> f64 {
            self.0
        }
        fn delta_y(&self) -> f64 {
            self.1
        }
    }
    impl InPinchUpdate<FakeIn> for PinchUp {
        fn delta_x(&self) -> f64 {
            self.0
        }
        fn delta_y(&self) -> f64 {
            self.1
        }
        fn scale(&self) -> f64 {
            self.2
        }
        fn rotation(&self) -> f64 {
            self.3
        }
    }
    impl PointerButtonEvent<FakeIn> for Btn {
        fn button_code(&self) -> u32 {
            self.0
        }
        fn state(&self) -> ButtonState {
            self.1
        }
    }
    impl PointerMotionEvent<FakeIn> for Rel {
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
    impl InputBackend for FakeIn {
        type Device = FakeDev;
        type KeyboardKeyEvent = UnusedEvent;
        type PointerAxisEvent = UnusedEvent;
        type PointerButtonEvent = Btn;
        type PointerMotionEvent = Rel;
        type PointerMotionAbsoluteEvent = UnusedEvent;
        type GestureSwipeBeginEvent = Begin;
        type GestureSwipeUpdateEvent = SwipeUp;
        type GestureSwipeEndEvent = End;
        type GesturePinchBeginEvent = Begin;
        type GesturePinchUpdateEvent = PinchUp;
        type GesturePinchEndEvent = End;
        type GestureHoldBeginEvent = Begin;
        type GestureHoldEndEvent = End;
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

    #[derive(Default)]
    struct Cli {
        comp: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        seat: Option<wl_seat::WlSeat>,
        wm: Option<xdg_wm_base::XdgWmBase>,
        gestures: Option<(zwp_pointer_gestures_v1::ZwpPointerGesturesV1, u32)>,
        serial: u32,
        syncs: usize,
        events: Vec<String>,
        pointer_events: Vec<&'static str>,
    }
    impl Dispatch<wl_registry::WlRegistry, ()> for Cli {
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
                    "zwp_pointer_gestures_v1" => {
                        s.gestures = Some((r.bind(name, version.min(3), qh, ()), version));
                    }
                    _ => {}
                }
            }
        }
    }
    impl Dispatch<wl_callback::WlCallback, ()> for Cli {
        fn event(
            s: &mut Self,
            _: &wl_callback::WlCallback,
            _: wl_callback::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            s.syncs += 1;
        }
    }
    impl Dispatch<xdg_surface::XdgSurface, ()> for Cli {
        fn event(
            s: &mut Self,
            _: &xdg_surface::XdgSurface,
            ev: xdg_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_surface::Event::Configure { serial } = ev {
                s.serial = serial;
            }
        }
    }
    impl Dispatch<wl_pointer::WlPointer, ()> for Cli {
        fn event(
            s: &mut Self,
            _: &wl_pointer::WlPointer,
            ev: wl_pointer::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            s.pointer_events.push(match ev {
                wl_pointer::Event::Button { .. } => "button",
                wl_pointer::Event::Motion { .. } => "motion",
                _ => "other",
            });
        }
    }
    impl Dispatch<zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1, ()> for Cli {
        fn event(
            s: &mut Self,
            _: &zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1,
            ev: zwp_pointer_gesture_swipe_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match ev {
                zwp_pointer_gesture_swipe_v1::Event::Begin { fingers, .. } => {
                    s.events.push(format!("swipe_begin:{fingers}"));
                }
                zwp_pointer_gesture_swipe_v1::Event::Update { dx, dy, .. } => {
                    s.events.push(format!("swipe_update:{dx}:{dy}"));
                }
                zwp_pointer_gesture_swipe_v1::Event::End { cancelled, .. } => {
                    s.events.push(format!("swipe_end:{cancelled}"));
                }
                _ => {}
            }
        }
    }
    impl Dispatch<zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1, ()> for Cli {
        fn event(
            s: &mut Self,
            _: &zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1,
            ev: zwp_pointer_gesture_pinch_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match ev {
                zwp_pointer_gesture_pinch_v1::Event::Begin { fingers, .. } => {
                    s.events.push(format!("pinch_begin:{fingers}"));
                }
                zwp_pointer_gesture_pinch_v1::Event::Update {
                    dx,
                    dy,
                    scale,
                    rotation,
                    ..
                } => s
                    .events
                    .push(format!("pinch_update:{dx}:{dy}:{scale}:{rotation}")),
                zwp_pointer_gesture_pinch_v1::Event::End { cancelled, .. } => {
                    s.events.push(format!("pinch_end:{cancelled}"));
                }
                _ => {}
            }
        }
    }
    impl Dispatch<zwp_pointer_gesture_hold_v1::ZwpPointerGestureHoldV1, ()> for Cli {
        fn event(
            s: &mut Self,
            _: &zwp_pointer_gesture_hold_v1::ZwpPointerGestureHoldV1,
            ev: zwp_pointer_gesture_hold_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match ev {
                zwp_pointer_gesture_hold_v1::Event::Begin { fingers, .. } => {
                    s.events.push(format!("hold_begin:{fingers}"));
                }
                zwp_pointer_gesture_hold_v1::Event::End { cancelled, .. } => {
                    s.events.push(format!("hold_end:{cancelled}"));
                }
                _ => {}
            }
        }
    }
    delegate_noop!(Cli: ignore wl_compositor::WlCompositor);
    delegate_noop!(Cli: ignore wl_shm::WlShm);
    delegate_noop!(Cli: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(Cli: ignore wl_buffer::WlBuffer);
    delegate_noop!(Cli: ignore wl_surface::WlSurface);
    delegate_noop!(Cli: ignore wl_seat::WlSeat);
    delegate_noop!(Cli: ignore xdg_wm_base::XdgWmBase);
    delegate_noop!(Cli: ignore xdg_toplevel::XdgToplevel);
    delegate_noop!(Cli: ignore zwp_pointer_gestures_v1::ZwpPointerGesturesV1);

    struct Client {
        conn: Connection,
        q: EventQueue<Cli>,
        qh: QueueHandle<Cli>,
        cli: Cli,
        _keep: (
            wl_pointer::WlPointer,
            zwp_pointer_gesture_swipe_v1::ZwpPointerGestureSwipeV1,
            zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1,
            zwp_pointer_gesture_hold_v1::ZwpPointerGestureHoldV1,
            wl_shm_pool::WlShmPool,
            wl_buffer::WlBuffer,
            wl_surface::WlSurface,
            xdg_surface::XdgSurface,
            xdg_toplevel::XdgToplevel,
        ),
    }
    impl Client {
        fn sync(&mut self, d: &mut Display<State>, st: &mut State) -> TestResult {
            let before = self.cli.syncs;
            self.conn.display().sync(&self.qh, ());
            self.q.flush()?;
            display::step(d, st)?;
            self.q.dispatch_pending(&mut self.cli)?;
            if let Some(g) = self.q.prepare_read() {
                g.read()?;
            }
            self.q.dispatch_pending(&mut self.cli)?;
            assert_eq!(self.cli.syncs, before + 1);
            Ok(())
        }
    }

    fn setup(cfg_tail: &str) -> Result<(Display<State>, State, Client), Box<dyn Error>> {
        let size = OutputSize::new(800, 600).ok_or("bad size")?;
        let cols = Layout::columns(NonZeroU32::new(2).unwrap(), 0, 0, [0; 4], [0; 4]);
        let max = Layout::max(true, 0, [0; 4]);
        let core = Core::with_groups(size, [("a".into(), vec![max, cols], 0)]).ok_or("core")?;
        let (mut d, mut st) = display::tests::setup_with(core, None);
        let cfg = parse(&format!(
            "screen=[{{width=800,height=600}}]\ngroup=[{{name='a'}}]\n\
            layout=[{{type='max'}},{{type='columns'}}]\n{cfg_tail}"
        ))?;
        let prepared = reload::prepare(cfg, None)?;
        st.seat.gestures.replace_bindings(prepared.gestures);

        let (srv_fd, cli_fd) = UnixStream::pair()?;
        st.insert_peer(&mut d.handle(), srv_fd)?;
        let conn = Connection::from_socket(cli_fd)?;
        let mut q = conn.new_event_queue();
        let qh = q.handle();
        conn.display().get_registry(&qh, ());
        let mut cli = Cli::default();
        let sync =
            |c: &mut Cli, q: &mut EventQueue<Cli>, d: &mut Display<State>, st: &mut State| {
                let b = c.syncs;
                conn.display().sync(&qh, ());
                q.flush()?;
                display::step(d, st)?;
                q.dispatch_pending(c)?;
                if let Some(g) = q.prepare_read() {
                    g.read()?;
                }
                q.dispatch_pending(c)?;
                assert_eq!(c.syncs, b + 1);
                Ok::<_, Box<dyn Error>>(())
            };
        sync(&mut cli, &mut q, &mut d, &mut st)?;
        sync(&mut cli, &mut q, &mut d, &mut st)?;
        let (mgr, ver) = cli.gestures.as_ref().unwrap().clone();
        assert_eq!(ver, 3);
        let ptr = cli.seat.as_ref().unwrap().get_pointer(&qh, ());
        let swipe = mgr.get_swipe_gesture(&ptr, &qh, ());
        let pinch = mgr.get_pinch_gesture(&ptr, &qh, ());
        let hold = mgr.get_hold_gesture(&ptr, &qh, ());
        let file = File::from(memfd_create(c"qtile-g", MemfdFlags::CLOEXEC)?);
        let len = 800 * 600 * 4;
        file.set_len(len as u64)?;
        file.write_all_at(&[0], 0)?;
        let pool = cli
            .shm
            .as_ref()
            .unwrap()
            .create_pool(file.as_fd(), len, &qh, ());
        let buf = pool.create_buffer(0, 800, 600, 3200, wl_shm::Format::Argb8888, &qh, ());
        let surf = cli.comp.as_ref().unwrap().create_surface(&qh, ());
        let xdg = cli.wm.as_ref().unwrap().get_xdg_surface(&surf, &qh, ());
        let top = xdg.get_toplevel(&qh, ());
        surf.commit();
        sync(&mut cli, &mut q, &mut d, &mut st)?;
        xdg.ack_configure(cli.serial);
        surf.attach(Some(&buf), 0, 0);
        surf.commit();
        sync(&mut cli, &mut q, &mut d, &mut st)?;
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::PointerMotion {
                event: Rel(10.0, 10.0),
            },
        );
        sync(&mut cli, &mut q, &mut d, &mut st)?;
        cli.pointer_events.clear();
        let client = Client {
            conn,
            q,
            qh,
            cli,
            _keep: (ptr, swipe, pinch, hold, pool, buf, surf, xdg, top),
        };
        Ok((d, st, client))
    }

    #[test]
    fn routes_swallows_forwards_cancels_and_reloads_gestures() -> TestResult {
        let (mut d, mut st, mut c) = setup(
            "[[swipe]]\nfingers=4\nmodifiers=['mod4']\n\
            start={cmd='root.next_layout'}\n\
            run=[{cmd='root.reconfigure_screens'}]\n\
            [[drag]]\nbind='mod4+Button1'\nwarp_pointer=true\n\
            start={cmd='root.next_layout'}\n",
        )?;
        let kb = st.seat.seat.get_keyboard().unwrap();
        let mod4_numlock = smithay::input::keyboard::ModifiersState {
            logo: true,
            num_lock: true,
            ..Default::default()
        };
        kb.set_modifier_state(mod4_numlock);

        // Matched 4-finger swipe ignores NumLock, runs start, and swallows client events.
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeBegin { event: Begin(4) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeUpdate {
                event: SwipeUp(f64::NAN, 10.0),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeUpdate {
                event: SwipeUp(12.0, -4.0),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeEnd { event: End(true) },
        );
        c.sync(&mut d, &mut st)?;
        assert_eq!(st.core.layout_index(), 1);
        assert!(c.cli.events.is_empty());

        // Unmatched swipe, pinch, and hold forward; non-finite updates drop silently.
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeBegin { event: Begin(3) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeUpdate {
                event: SwipeUp(5.0, 6.0),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeEnd { event: End(false) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GesturePinchBegin { event: Begin(2) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GesturePinchUpdate {
                event: PinchUp(1.0, 2.0, f64::INFINITY, 0.0),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GesturePinchUpdate {
                event: PinchUp(1.0, 2.0, 1.5, 3.0),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GesturePinchEnd { event: End(false) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureHoldBegin { event: Begin(3) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureHoldEnd { event: End(true) },
        );
        c.sync(&mut d, &mut st)?;
        assert_eq!(
            c.cli.events,
            [
                "swipe_begin:3",
                "swipe_update:5:6",
                "swipe_end:0",
                "pinch_begin:2",
                "pinch_update:1:2:1.5:3",
                "pinch_end:0",
                "hold_begin:3",
                "hold_end:1",
            ]
        );
        c.cli.events.clear();

        // Matched drag swallows press/motion/release, updates location when warp_pointer=true,
        // and cancel_grabs ends the active drag cleanly.
        let before_loc = st.seat.seat.get_pointer().unwrap().current_location();
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::PointerButton {
                event: Btn(0x110, ButtonState::Pressed),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::PointerMotion {
                event: Rel(25.0, 15.0),
            },
        );
        let after_loc = st.seat.seat.get_pointer().unwrap().current_location();
        assert_eq!(after_loc, (before_loc.x + 25.0, before_loc.y + 15.0).into());
        assert_eq!(st.core.layout_index(), 0);
        c.sync(&mut d, &mut st)?;
        assert!(c.cli.pointer_events.is_empty());
        cancel_grabs(&mut st);
        assert!(st.seat.gestures.active.is_none());

        // Atomic reload detaches an in-flight gesture while still swallowing its end event.
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeBegin { event: Begin(4) },
        );
        assert_eq!(st.core.layout_index(), 1);
        let next_cfg = parse(
            "screen=[{width=800,height=600}]\ngroup=[{name='a'}]\n\
            layout=[{type='max'},{type='columns'}]\n",
        )?;
        st.apply_reload(reload::prepare(next_cfg, None))?;
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeUpdate {
                event: SwipeUp(3.0, 4.0),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeEnd { event: End(false) },
        );
        c.sync(&mut d, &mut st)?;
        assert!(c.cli.events.is_empty());
        // After reload clears the binding, a new 4-finger swipe forwards to the client.
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeBegin { event: Begin(4) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeEnd { event: End(false) },
        );
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.cli.events, ["swipe_begin:4", "swipe_end:0"]);
        let mut swipe_act = [KeyAction::Command {
            target: qtile_core::command::Target::Root,
            name: "reconfigure_screens".into(),
            args: vec![Value::from(true)],
            when_layouts: vec![],
        }];
        append_args(&mut swipe_act, &[12.0, -4.0, f64::NAN]);
        let mut pinch_act = [KeyAction::Command {
            target: qtile_core::command::Target::Root,
            name: "reconfigure_screens".into(),
            args: vec![],
            when_layouts: vec![],
        }];
        append_args(&mut pinch_act, &[1.0, 2.0, 1.5, 3.0]);
        assert!(matches!(
            &swipe_act[0],
            KeyAction::Command { args, .. } if args == &[Value::from(true), Value::from(12.0), Value::from(-4.0)]
        ));
        assert!(matches!(
            &pinch_act[0],
            KeyAction::Command { args, .. } if args == &[Value::from(1.0), Value::from(2.0), Value::from(1.5), Value::from(3.0)]
        ));
        Ok(())
    }

    #[test]
    fn swallows_overlapping_same_and_different_kind_gestures() -> TestResult {
        let (mut d, mut st, mut c) =
            setup("[[swipe]]\nfingers=4\nstart={cmd='root.next_layout'}\n")?;

        // Different-kind overlap: PinchBegin and HoldBegin during active Swipe
        // are swallowed along with their matching End events, even after SwipeEnd.
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeBegin { event: Begin(4) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GesturePinchBegin { event: Begin(2) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureHoldBegin { event: Begin(3) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureHoldEnd { event: End(false) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeEnd { event: End(false) },
        );
        // Trailing PinchUpdate/PinchEnd arriving after SwipeEnd stay swallowed.
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GesturePinchUpdate {
                event: PinchUp(1.0, 2.0, 1.5, 0.0),
            },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GesturePinchEnd { event: End(false) },
        );
        c.sync(&mut d, &mut st)?;
        assert_eq!(st.core.layout_index(), 1);
        assert!(c.cli.events.is_empty());
        assert!(st.seat.gestures.active.is_none());

        // Same-kind overlap: second SwipeBegin and both SwipeEnd events stay swallowed.
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeBegin { event: Begin(4) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeBegin { event: Begin(3) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeEnd { event: End(false) },
        );
        assert!(st.seat.gestures.active.is_some());
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeEnd { event: End(false) },
        );
        assert!(st.seat.gestures.active.is_none());
        // Fresh unmatched gestures forward normally once overlaps drain.
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeBegin { event: Begin(3) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeEnd { event: End(false) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GesturePinchBegin { event: Begin(2) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GesturePinchEnd { event: End(false) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureHoldBegin { event: Begin(3) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureHoldEnd { event: End(false) },
        );
        c.sync(&mut d, &mut st)?;
        assert_eq!(
            c.cli.events,
            [
                "swipe_begin:3",
                "swipe_end:0",
                "pinch_begin:2",
                "pinch_end:0",
                "hold_begin:3",
                "hold_end:0",
            ]
        );
        Ok(())
    }

    #[test]
    fn suppresses_bindings_when_locked_crashed_constrained_or_settling() -> TestResult {
        let (mut d, mut st, mut c) = setup(
            "[[swipe]]\nfingers=4\nstart={cmd='root.next_layout'}\n\
            [[drag]]\nbind='Button1'\nstart={cmd='root.next_layout'}\n",
        )?;
        for lock in [LockState::Locked, LockState::Crashed] {
            let _ = st.core.handle(Event::SessionLock(lock));
            assert!(is_suppressed(&st));
            handle_event(
                &mut st,
                InputEvent::<FakeIn>::GestureSwipeBegin { event: Begin(4) },
            );
            handle_event(
                &mut st,
                InputEvent::<FakeIn>::GestureSwipeEnd { event: End(false) },
            );
            assert!(!drag_begin(&mut st, 0x110, 1));
            assert_eq!(st.core.layout_index(), 0);
        }
        c.sync(&mut d, &mut st)?;
        // Locked/crashed sessions without lock surfaces drop non-release gestures.
        assert!(c.cli.events.is_empty());

        let (mut d, mut st, mut c) =
            setup("[[swipe]]\nfingers=4\nstart={cmd='root.next_layout'}\n")?;
        st.seat.gestures.pointer_constrained = true;
        assert!(is_suppressed(&st));
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeBegin { event: Begin(4) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeEnd { event: End(false) },
        );
        assert_eq!(st.core.layout_index(), 0);
        st.seat.gestures.pointer_constrained = false;
        st.seat.gestures.settling = true;
        assert!(is_suppressed(&st));
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeBegin { event: Begin(4) },
        );
        handle_event(
            &mut st,
            InputEvent::<FakeIn>::GestureSwipeEnd { event: End(false) },
        );
        assert_eq!(st.core.layout_index(), 0);
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.cli.events.len(), 4);
        Ok(())
    }
}
