//! Conditional `wl_touch` forwarding enabled only after a touch device attaches.

use super::{
    focus_window, hit_test, output_rects,
    pointer::{clamp_absolute, is_finite_point, output_bbox},
};
use crate::display::State;
use smithay::{
    backend::input::{AbsolutePositionEvent, Event as _, InputBackend, TouchEvent},
    input::touch::{DownEvent, MotionEvent, UpEvent},
    utils::{Logical, Point, SERIAL_COUNTER},
};

fn mapped_point<B: InputBackend, E: AbsolutePositionEvent<B>>(
    state: &State,
    event: &E,
) -> Option<Point<f64, Logical>> {
    let rects = output_rects(state);
    let (origin, size) = output_bbox(&rects)?;
    let pos = event.position_transformed(size) + origin.to_f64();
    if !is_finite_point(pos) {
        return None;
    }
    Some(clamp_absolute(&rects, pos))
}

pub(crate) fn down<B: InputBackend>(state: &mut State, event: B::TouchDownEvent) {
    let Some(location) = mapped_point(state, &event) else {
        return;
    };
    let time = event.time_msec();
    state.seat.last_time = time;
    let touch = state.seat.ensure_touch();
    let (hit, win_id) = hit_test(state, location);
    if !touch.is_grabbed()
        && let Some(id) = win_id
    {
        focus_window(state, id, state.seat.general.bring_front_click);
    }
    let focus = hit.map(|h| (h.target.surface().clone(), h.origin));
    touch.down(
        state,
        focus,
        &DownEvent {
            slot: event.slot(),
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        },
    );
}

pub(crate) fn up<B: InputBackend>(state: &mut State, event: B::TouchUpEvent) {
    let Some(touch) = state.seat.seat.get_touch() else {
        return;
    };
    let time = event.time_msec();
    state.seat.last_time = time;
    touch.up(
        state,
        &UpEvent {
            slot: event.slot(),
            serial: SERIAL_COUNTER.next_serial(),
            time,
        },
    );
}

pub(crate) fn motion<B: InputBackend>(state: &mut State, event: B::TouchMotionEvent) {
    let Some(touch) = state.seat.seat.get_touch() else {
        return;
    };
    let Some(location) = mapped_point(state, &event) else {
        return;
    };
    let time = event.time_msec();
    state.seat.last_time = time;
    let (hit, _) = hit_test(state, location);
    let focus = hit.map(|h| (h.target.surface().clone(), h.origin));
    touch.motion(
        state,
        focus,
        &MotionEvent {
            slot: event.slot(),
            location,
            time,
        },
    );
    if !state.core.is_locked() && state.proto.selection.drag_icon(false).is_some() {
        state.dirty = true;
    }
}

pub(crate) fn frame<B: InputBackend>(state: &mut State, _event: B::TouchFrameEvent) {
    if let Some(touch) = state.seat.seat.get_touch() {
        touch.frame(state);
    }
}

pub(crate) fn cancel<B: InputBackend>(state: &mut State, _event: B::TouchCancelEvent) {
    if let Some(touch) = state.seat.seat.get_touch() {
        touch.cancel(state);
    }
}
