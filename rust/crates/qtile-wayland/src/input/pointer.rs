//! Pointer motion clamping, focus policy, implicit grabs, axis scroll, and warping.

use super::{contains_point, focus_window, hit_test, on_pointer_press, output_rects};
use crate::{
    display::State,
    proto::pointer_constraints::{self, MotionClamp},
};
use qtile_core::Rect;
use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event as _, InputBackend,
        PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
    },
    input::pointer::{AxisFrame, ButtonEvent, MotionEvent, RelativeMotionEvent},
    utils::{Logical, Point, SERIAL_COUNTER, Size},
};

const WHEEL_STEP_PX: f64 = 15.0;

fn clamp_in_rect(r: Rect, p: Point<f64, Logical>) -> Point<f64, Logical> {
    let (w, h) = r.size.dimensions();
    let max_x = f64::from(r.x) + f64::from((w - 1).max(0));
    let max_y = f64::from(r.y) + f64::from((h - 1).max(0));
    Point::from((
        p.x.clamp(f64::from(r.x), max_x),
        p.y.clamp(f64::from(r.y), max_y),
    ))
}

pub(crate) fn output_bbox(rects: &[Rect]) -> Option<(Point<i32, Logical>, Size<i32, Logical>)> {
    let (first, rest) = rects.split_first()?;
    let (fw, fh) = first.size.dimensions();
    let mut min_x = first.x;
    let mut min_y = first.y;
    let mut max_x = first.x.saturating_add(fw);
    let mut max_y = first.y.saturating_add(fh);
    for r in rest {
        let (w, h) = r.size.dimensions();
        min_x = min_x.min(r.x);
        min_y = min_y.min(r.y);
        max_x = max_x.max(r.x.saturating_add(w));
        max_y = max_y.max(r.y.saturating_add(h));
    }
    Some((
        Point::from((min_x, min_y)),
        Size::from((max_x - min_x, max_y - min_y)),
    ))
}

/// Clamp `pos` to the nearest point inside the union of `rects`.
pub(crate) fn clamp_absolute(rects: &[Rect], pos: Point<f64, Logical>) -> Point<f64, Logical> {
    if rects.is_empty() || rects.iter().any(|&r| contains_point(r, pos)) {
        return pos;
    }
    rects
        .iter()
        .map(|&r| clamp_in_rect(r, pos))
        .min_by(|a, b| {
            let da = (a.x - pos.x).powi(2) + (a.y - pos.y).powi(2);
            let db = (b.x - pos.x).powi(2) + (b.y - pos.y).powi(2);
            da.total_cmp(&db)
        })
        .unwrap_or(pos)
}

/// Advance from `cur` by `delta` across the output union, jumping gaps toward another output.
pub(crate) fn clamp_relative(
    rects: &[Rect],
    cur: Point<f64, Logical>,
    delta: Point<f64, Logical>,
) -> Point<f64, Logical> {
    let raw = cur + delta;
    if rects.is_empty() || rects.iter().any(|&r| contains_point(r, raw)) {
        return raw;
    }
    // When leaving an output across a gap, snap to the nearest output in the travel direction
    // so small relative deltas do not trap the pointer on the starting edge.
    let jump = rects
        .iter()
        .filter(|&&r| !contains_point(r, cur))
        .filter_map(|&r| {
            let (w, h) = r.size.dimensions();
            let (x0, y0) = (f64::from(r.x), f64::from(r.y));
            let (x1, y1) = (x0 + f64::from(w), y0 + f64::from(h));
            let horiz = (delta.x > 0.0 && x0 >= raw.x && raw.y >= y0 && raw.y < y1)
                || (delta.x < 0.0 && x1 <= raw.x && raw.y >= y0 && raw.y < y1);
            let vert = (delta.y > 0.0 && y0 >= raw.y && raw.x >= x0 && raw.x < x1)
                || (delta.y < 0.0 && y1 <= raw.y && raw.x >= x0 && raw.x < x1);
            (horiz || vert).then(|| clamp_in_rect(r, raw))
        })
        .min_by(|a, b| {
            let da = (a.x - raw.x).powi(2) + (a.y - raw.y).powi(2);
            let db = (b.x - raw.x).powi(2) + (b.y - raw.y).powi(2);
            da.total_cmp(&db)
        });
    jump.unwrap_or_else(|| clamp_absolute(rects, raw))
}

fn update_location(
    state: &mut State,
    location: Point<f64, Logical>,
    time: u32,
    follow_focus: bool,
    allow_constraint: bool,
) {
    let Some(pointer) = state.seat.seat.get_pointer() else {
        return;
    };
    state.seat.last_time = time;
    let grabbed = pointer.is_grabbed();
    let (hit, win_id) = hit_test(state, location);
    let focus = hit.map(|h| (h.target.surface().clone(), h.origin));
    // Deactivate before pointer.motion so WlSurface::leave cannot drop a oneshot hint first.
    if state
        .proto
        .active_constraint
        .as_ref()
        .is_some_and(|_| !allow_constraint)
        || focus.as_ref().map(|(s, _)| s) != pointer.current_focus().as_ref()
    {
        pointer_constraints::deactivate_active(state, allow_constraint);
    }
    pointer.motion(
        state,
        focus,
        &MotionEvent {
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        },
    );
    pointer.frame(state);
    if allow_constraint {
        pointer_constraints::try_activate_focused(state);
    }
    if !state.core.is_locked() && state.proto.selection.drag_icon(false).is_some() {
        state.dirty = true;
    }
    if follow_focus
        && !grabbed
        && state.seat.general.follow_mouse_focus
        && let Some(id) = win_id
    {
        focus_window(state, id, false);
    }
}

pub(crate) fn is_finite_point(p: Point<f64, Logical>) -> bool {
    p.x.is_finite() && p.y.is_finite()
}

fn emit_relative(
    state: &mut State,
    cur: Point<f64, Logical>,
    delta: Point<f64, Logical>,
    delta_unaccel: Point<f64, Logical>,
    utime: u64,
) {
    let Some(pointer) = state.seat.seat.get_pointer() else {
        return;
    };
    let (hit, _) = hit_test(state, cur);
    let focus = hit.map(|h| (h.target.surface().clone(), h.origin));
    pointer.relative_motion(
        state,
        focus,
        &RelativeMotionEvent {
            delta,
            delta_unaccel: if is_finite_point(delta_unaccel) {
                delta_unaccel
            } else {
                delta
            },
            utime,
        },
    );
}

pub(crate) fn motion<B: InputBackend>(state: &mut State, event: B::PointerMotionEvent) {
    let delta = event.delta();
    if !is_finite_point(delta) {
        return;
    }
    let Some(pointer) = state.seat.seat.get_pointer() else {
        return;
    };
    let (cur, time) = (pointer.current_location(), event.time_msec());
    let (unaccel, utime) = (event.delta_unaccel(), event.time());
    match pointer_constraints::constrain_motion(state, cur, cur + delta) {
        MotionClamp::Locked => {
            state.seat.last_time = time;
            emit_relative(state, cur, delta, unaccel, utime);
            pointer.frame(state);
        }
        MotionClamp::Move(next) => {
            emit_relative(state, cur, delta, unaccel, utime);
            update_location(state, next, time, false, true);
        }
        MotionClamp::Unconstrained => {
            let next = clamp_relative(&output_rects(state), cur, delta);
            if is_finite_point(next) {
                emit_relative(state, cur, delta, unaccel, utime);
                update_location(state, next, time, true, true);
            }
        }
    }
}

pub(crate) fn motion_absolute<B: InputBackend>(
    state: &mut State,
    event: B::PointerMotionAbsoluteEvent,
) {
    let rects = output_rects(state);
    let Some((origin, size)) = output_bbox(&rects) else {
        return;
    };
    let pos = event.position_transformed(size) + origin.to_f64();
    let Some(pointer) = state
        .seat
        .seat
        .get_pointer()
        .filter(|_| is_finite_point(pos))
    else {
        return;
    };
    let (cur, clamped) = (pointer.current_location(), clamp_absolute(&rects, pos));
    let (delta, time, utime) = (pos - cur, event.time_msec(), event.time());
    let maybe_rel = |state: &mut State| {
        if delta.x != 0.0 || delta.y != 0.0 {
            emit_relative(state, cur, delta, delta, utime);
        }
    };
    match pointer_constraints::constrain_motion(state, cur, clamped) {
        MotionClamp::Locked => {
            state.seat.last_time = time;
            maybe_rel(state);
            pointer.frame(state);
        }
        MotionClamp::Move(next) => {
            maybe_rel(state);
            update_location(state, next, time, false, true);
        }
        MotionClamp::Unconstrained => {
            maybe_rel(state);
            update_location(state, clamped, time, true, true);
        }
    }
}

pub(crate) fn button<B: InputBackend>(state: &mut State, event: B::PointerButtonEvent) {
    let Some(pointer) = state.seat.seat.get_pointer() else {
        return;
    };
    let time = event.time_msec();
    let btn_state = event.state();
    state.seat.last_time = time;
    let was_grabbed = pointer.is_grabbed();
    let constrained = pointer_constraints::is_active(state);
    // Skip compositor button grabs and focus changes while a pointer constraint is active.
    if !constrained && btn_state == ButtonState::Pressed && !was_grabbed {
        on_pointer_press(state, pointer.current_location());
    }
    pointer.button(
        state,
        &ButtonEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time,
            button: event.button_code(),
            state: btn_state,
        },
    );
    pointer.frame(state);
    // Smithay's ClickGrab unsets with restore_focus=false; re-hit-test so focus moves
    // to whatever surface lies under the cursor once all buttons are released.
    if btn_state == ButtonState::Released && was_grabbed && !pointer.is_grabbed() {
        update_location(state, pointer.current_location(), time, true, true);
    }
}

pub(crate) fn axis<B: InputBackend>(state: &mut State, event: B::PointerAxisEvent) {
    let Some(pointer) = state.seat.seat.get_pointer() else {
        return;
    };
    let time = event.time_msec();
    state.seat.last_time = time;
    // Skip compositor axis grabs while a pointer constraint is active (qw/cursor.c:444).
    let _skip_grab = pointer_constraints::is_active(state);
    let source = event.source();
    let mut frame = AxisFrame::new(time).source(source);
    for axis in [Axis::Horizontal, Axis::Vertical] {
        let v120 = event.amount_v120(axis).filter(|v| v.is_finite());
        let value = event
            .amount(axis)
            .filter(|v| v.is_finite())
            .or_else(|| v120.map(|v| v / 120.0 * WHEEL_STEP_PX));
        if let Some(v) = value {
            frame = frame.value(axis, v);
            if v == 0.0 && matches!(source, AxisSource::Finger | AxisSource::Continuous) {
                frame = frame.stop(axis);
            }
        }
        if let Some(steps) = v120 {
            frame = frame.v120(axis, steps.round() as i32);
        }
        if value.is_some() || v120.is_some() {
            frame = frame.relative_direction(axis, event.relative_direction(axis));
        }
    }
    pointer.axis(state, frame);
    pointer.frame(state);
}

/// Warp the pointer to `location`, clamped to outputs, and refresh its focused surface.
pub(crate) fn warp(state: &mut State, location: Point<f64, Logical>) {
    if !is_finite_point(location) {
        return;
    }
    let rects = output_rects(state);
    let clamped = clamp_absolute(&rects, location);
    let time = state.seat.last_time;
    update_location(state, clamped, time, false, false);
}

/// Warp the pointer to a constraint hint or shrunk region without re-activating constraints.
pub(crate) fn warp_hint(state: &mut State, location: Point<f64, Logical>) {
    if !is_finite_point(location) {
        return;
    }
    let rects = output_rects(state);
    let clamped = clamp_absolute(&rects, location);
    let time = state.seat.last_time;
    let Some(pointer) = state.seat.seat.get_pointer() else {
        return;
    };
    let (hit, _) = hit_test(state, clamped);
    let focus = hit.map(|h| (h.target.surface().clone(), h.origin));
    pointer.motion(
        state,
        focus,
        &MotionEvent {
            location: clamped,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        },
    );
    pointer.frame(state);
}
