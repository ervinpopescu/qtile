//! Relative pointer (`zwp_relative_pointer_manager_v1` v1) and pointer constraints
//! (`zwp_pointer_constraints_v1` v1) handlers.

use crate::{display::State, input};
use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    delegate_pointer_constraints, delegate_relative_pointer,
    input::pointer::PointerHandle,
    reexports::wayland_server::{DisplayHandle, Resource, protocol::wl_surface::WlSurface},
    utils::{Logical, Point, Rectangle},
    wayland::{
        compositor::{
            RectangleKind, RegionAttributes, SubsurfaceCachedState, SurfaceAttributes, get_parent,
            with_states,
        },
        pointer_constraints::{
            PointerConstraint, PointerConstraintsHandler, PointerConstraintsState,
            with_pointer_constraint,
        },
        relative_pointer::RelativePointerManagerState,
    },
};

const CONFINE_BISECT_STEPS: usize = 16;
type SurfaceGeom = (
    Point<f64, Logical>,
    Rectangle<i32, Logical>,
    Option<RegionAttributes>,
);

/// Tracks the currently active constraint so client destroy and deactivation preserve hints.
pub(crate) struct ActiveConstraint {
    surface: WlSurface,
    hint: Option<Point<f64, Logical>>,
}

/// Result of applying any active pointer constraint to a proposed pointer move.
pub(crate) enum MotionClamp {
    Unconstrained,
    Locked,
    Move(Point<f64, Logical>),
}

/// Register both globals on `display`.
pub(crate) fn init(
    display: &DisplayHandle,
) -> (RelativePointerManagerState, PointerConstraintsState) {
    (
        RelativePointerManagerState::new::<State>(display),
        PointerConstraintsState::new::<State>(display),
    )
}

fn root_surface(surface: &WlSurface) -> WlSurface {
    let mut cur = surface.clone();
    while let Some(parent) = get_parent(&cur) {
        cur = parent;
    }
    cur
}

fn surface_geom(state: &State, surface: &WlSurface) -> Option<SurfaceGeom> {
    let bounds = with_renderer_surface_state(surface, |s| s.surface_size())
        .flatten()
        .filter(|sz| sz.w > 0 && sz.h > 0)
        .map(Rectangle::from_size)?;
    let (mut offset, mut cur) = (Point::<i32, Logical>::default(), surface.clone());
    while let Some(parent) = get_parent(&cur) {
        offset += with_states(&cur, |s| {
            s.cached_state
                .get::<SubsurfaceCachedState>()
                .current()
                .location
        });
        cur = parent;
    }
    let win = state
        .windows
        .visible_top_down()
        .find(|w| w.surface == &cur)?;
    let (gx, gy) = win.origin.unwrap_or((0, 0));
    let b = i32::try_from(win.placement.border).ok()?;
    let origin = Point::from((
        f64::from(win.placement.x.saturating_add(b).saturating_sub(gx) + offset.x),
        f64::from(win.placement.y.saturating_add(b).saturating_sub(gy) + offset.y),
    ));
    let input_reg = with_states(surface, |s| {
        s.cached_state
            .get::<SurfaceAttributes>()
            .current()
            .input_region
            .clone()
    });
    Some((origin, bounds, input_reg))
}

fn clamp_in_rect(r: Rectangle<i32, Logical>, p: Point<f64, Logical>) -> Point<f64, Logical> {
    let max_x = f64::from(r.loc.x) + f64::from((r.size.w - 1).max(0));
    let max_y = f64::from(r.loc.y) + f64::from((r.size.h - 1).max(0));
    Point::from((
        p.x.clamp(f64::from(r.loc.x), max_x),
        p.y.clamp(f64::from(r.loc.y), max_y),
    ))
}

fn point_in_region(
    bounds: Rectangle<i32, Logical>,
    input_reg: Option<&RegionAttributes>,
    constraint_reg: Option<&RegionAttributes>,
    local: Point<f64, Logical>,
) -> bool {
    let (fx, fy) = (local.x.floor(), local.y.floor());
    if !input::pointer::is_finite_point(local)
        || fx < f64::from(i32::MIN)
        || fx > f64::from(i32::MAX)
        || fy < f64::from(i32::MIN)
        || fy > f64::from(i32::MAX)
    {
        return false;
    }
    let pt = Point::from((fx as i32, fy as i32));
    bounds.contains(pt)
        && input_reg.is_none_or(|r| r.contains(pt))
        && constraint_reg.is_none_or(|r| r.contains(pt))
}

fn clamp_in_region(
    bounds: Rectangle<i32, Logical>,
    input_reg: Option<&RegionAttributes>,
    constraint_reg: Option<&RegionAttributes>,
    start: Point<f64, Logical>,
    target: Point<f64, Logical>,
) -> Option<Point<f64, Logical>> {
    if point_in_region(bounds, input_reg, constraint_reg, target) {
        return Some(target);
    }
    let add_rects: Vec<_> = match constraint_reg {
        Some(reg) => reg
            .rects
            .iter()
            .filter_map(|&(k, r)| matches!(k, RectangleKind::Add).then_some(r))
            .collect(),
        None => vec![bounds],
    };
    let clipped: Vec<_> = add_rects
        .iter()
        .filter_map(|r| r.intersection(bounds))
        .filter(|r| r.size.w > 0 && r.size.h > 0)
        .collect();
    if let Some(best) = clipped
        .iter()
        .map(|&r| clamp_in_rect(r, target))
        .filter(|&c| point_in_region(bounds, input_reg, constraint_reg, c))
        .min_by(|a, b| {
            let da = (a.x - target.x).powi(2) + (a.y - target.y).powi(2);
            let db = (b.x - target.x).powi(2) + (b.y - target.y).powi(2);
            da.total_cmp(&db)
        })
    {
        return Some(best);
    }
    // Subtracted holes can block rect clamping; bisect from start to stop at the boundary.
    if point_in_region(bounds, input_reg, constraint_reg, start) {
        let (mut lo, mut hi) = (0.0_f64, 1.0_f64);
        for _ in 0..CONFINE_BISECT_STEPS {
            let mid = (lo + hi) * 0.5;
            let p = Point::from((
                start.x + (target.x - start.x) * mid,
                start.y + (target.y - start.y) * mid,
            ));
            if point_in_region(bounds, input_reg, constraint_reg, p) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        return Some(Point::from((
            start.x + (target.x - start.x) * lo,
            start.y + (target.y - start.y) * lo,
        )));
    }
    clipped
        .iter()
        .map(|r| {
            Point::from((
                f64::from(r.loc.x) + f64::from(r.size.w) * 0.5,
                f64::from(r.loc.y) + f64::from(r.size.h) * 0.5,
            ))
        })
        .find(|&mid| point_in_region(bounds, input_reg, constraint_reg, mid))
}

fn can_hold(state: &State, surface: &WlSurface, pointer: &PointerHandle<State>) -> bool {
    !state.core.is_locked()
        && surface.is_alive()
        && state.windows.is_visible_tree(surface)
        && pointer.current_focus().as_ref() == Some(surface)
        && state.seat.seat.get_keyboard().is_some_and(|kb| {
            kb.current_focus()
                .as_ref()
                .map(crate::input::FocusTarget::surface)
                == Some(&root_surface(surface))
        })
}

fn warp_to_hint(state: &mut State, surface: &WlSurface, hint: Point<f64, Logical>) {
    if !state.core.is_locked()
        && input::pointer::is_finite_point(hint)
        && state.windows.is_visible_tree(surface)
        && let Some((origin, bounds, _)) = surface_geom(state, surface)
    {
        input::pointer::warp_hint(state, origin + clamp_in_rect(bounds, hint));
    }
}

/// True when a pointer constraint is currently active and eligible to skip grabs.
pub(crate) fn is_active(state: &State) -> bool {
    let (Some(active), Some(pointer)) = (
        state.proto.active_constraint.as_ref(),
        state.seat.seat.get_pointer(),
    ) else {
        return false;
    };
    can_hold(state, &active.surface, &pointer)
        && with_pointer_constraint(&active.surface, &pointer, |c| {
            c.is_some_and(|c| c.is_active())
        })
}

/// Deactivate the active constraint, optionally warping to its last valid position hint.
pub(crate) fn deactivate_active(state: &mut State, warp_hint: bool) {
    let Some(active) = state.proto.active_constraint.take() else {
        return;
    };
    let mut hint = active.hint;
    if let Some(pointer) = state.seat.seat.get_pointer() {
        with_pointer_constraint(&active.surface, &pointer, |constraint| {
            if let Some(c) = constraint {
                if let PointerConstraint::Locked(l) = &*c {
                    hint = l.cursor_position_hint().or(hint);
                }
                if c.is_active() {
                    c.deactivate();
                }
            }
        });
    }
    if warp_hint && let Some(hint) = hint {
        warp_to_hint(state, &active.surface, hint);
    }
}

/// Re-validate the active constraint after focus, layout, lock, or client-destroy transitions.
pub(crate) fn sync_active(state: &mut State) {
    let Some(surface) = state
        .proto
        .active_constraint
        .as_ref()
        .map(|a| a.surface.clone())
    else {
        return;
    };
    let Some(pointer) = state.seat.seat.get_pointer() else {
        state.proto.active_constraint = None;
        return;
    };
    if !with_pointer_constraint(&surface, &pointer, |c| c.is_some_and(|c| c.is_active())) {
        if let Some(hint) = state.proto.active_constraint.take().and_then(|a| a.hint) {
            warp_to_hint(state, &surface, hint);
        }
    } else if !can_hold(state, &surface, &pointer) {
        deactivate_active(state, true);
    }
}

/// Try to activate a constraint on the currently focused pointer surface if inside its region.
pub(crate) fn try_activate_focused(state: &mut State) {
    if let Some(pointer) = state.seat.seat.get_pointer()
        && let Some(surface) = pointer.current_focus()
    {
        try_activate(state, &surface, &pointer);
    }
}

fn try_activate(state: &mut State, surface: &WlSurface, pointer: &PointerHandle<State>) {
    if !can_hold(state, surface, pointer) {
        return;
    }
    let Some((origin, bounds, input_reg)) = surface_geom(state, surface) else {
        return;
    };
    let local = pointer.current_location() - origin;
    let activated = with_pointer_constraint(surface, pointer, |c| {
        let c = c.filter(|c| {
            !c.is_active() && point_in_region(bounds, input_reg.as_ref(), c.region(), local)
        })?;
        let hint = match &*c {
            PointerConstraint::Locked(l) => l.cursor_position_hint(),
            PointerConstraint::Confined(_) => None,
        };
        c.activate();
        Some(hint)
    });
    if let Some(hint) = activated {
        if state
            .proto
            .active_constraint
            .as_ref()
            .is_some_and(|a| a.surface != *surface)
        {
            deactivate_active(state, false);
        }
        state.proto.active_constraint = Some(ActiveConstraint {
            surface: surface.clone(),
            hint,
        });
    }
}

/// Apply the active constraint to a proposed pointer move from `cur` to `target`.
pub(crate) fn constrain_motion(
    state: &mut State,
    cur: Point<f64, Logical>,
    target: Point<f64, Logical>,
) -> MotionClamp {
    sync_active(state);
    let (Some(surface), Some(pointer)) = (
        state
            .proto
            .active_constraint
            .as_ref()
            .map(|a| a.surface.clone()),
        state.seat.seat.get_pointer(),
    ) else {
        return MotionClamp::Unconstrained;
    };
    let Some((origin, bounds, input_reg)) = surface_geom(state, &surface) else {
        deactivate_active(state, false);
        return MotionClamp::Unconstrained;
    };
    let outcome = with_pointer_constraint(&surface, &pointer, |constraint| {
        match constraint.as_deref().filter(|c| c.is_active()) {
            Some(PointerConstraint::Locked(_)) => MotionClamp::Locked,
            Some(PointerConstraint::Confined(c)) => {
                let next = clamp_in_region(
                    bounds,
                    input_reg.as_ref(),
                    c.region(),
                    cur - origin,
                    target - origin,
                );
                MotionClamp::Move(next.map_or(cur, |p| origin + p))
            }
            None => MotionClamp::Unconstrained,
        }
    });
    if matches!(outcome, MotionClamp::Unconstrained) {
        deactivate_active(state, false);
    }
    outcome
}

/// Re-check constraints after a surface commit (unmap, region shrink, or region expansion).
pub(crate) fn on_commit(state: &mut State, surface: &WlSurface) {
    sync_active(state);
    if !state
        .proto
        .active_constraint
        .as_ref()
        .is_some_and(|a| a.surface == *surface)
    {
        if let Some(pointer) = state.seat.seat.get_pointer() {
            try_activate(state, surface, &pointer);
        }
        return;
    }
    let (Some(pointer), Some((origin, bounds, input_reg))) =
        (state.seat.seat.get_pointer(), surface_geom(state, surface))
    else {
        deactivate_active(state, false);
        return;
    };
    let local = pointer.current_location() - origin;
    let clamp = with_pointer_constraint(surface, &pointer, |c| {
        let Some(PointerConstraint::Confined(c)) = c.as_deref() else {
            return Some(None);
        };
        if point_in_region(bounds, input_reg.as_ref(), c.region(), local) {
            return Some(None);
        }
        clamp_in_region(bounds, input_reg.as_ref(), c.region(), local, local)
            .map(|p| Some(origin + p))
    });
    match clamp {
        Some(None) => {}
        Some(Some(pos)) => input::pointer::warp_hint(state, pos),
        None => deactivate_active(state, false),
    }
}

impl PointerConstraintsHandler for State {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        // Smithay 0.7.1 still calls new_constraint after AlreadyConstrained post_error.
        if with_pointer_constraint(surface, pointer, |c| c.is_some_and(|c| c.is_active())) {
            return;
        }
        try_activate(self, surface, pointer);
    }

    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        _pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        if input::pointer::is_finite_point(location)
            && let Some(active) = self.proto.active_constraint.as_mut()
            && active.surface == *surface
        {
            active.hint = Some(location);
        }
    }
}

delegate_relative_pointer!(State);
delegate_pointer_constraints!(State);

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::{input, seat, xdg};
    use qtile_core::{Core, Effect, Event, LockState, OutputSize, layout::Layout};
    use rustix::fs::{MemfdFlags, memfd_create};
    use smithay::{
        backend::input::{
            Axis, AxisRelativeDirection, AxisSource, ButtonState, Device, DeviceCapability,
            InputBackend, InputEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
            UnusedEvent,
        },
        reexports::{
            wayland_protocols::{
                wp::{
                    pointer_constraints::zv1::client::{
                        zwp_confined_pointer_v1::{self, ZwpConfinedPointerV1},
                        zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
                        zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
                    },
                    relative_pointer::zv1::client::{
                        zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
                        zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
                    },
                },
                xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
            },
            wayland_server::Display,
        },
    };
    use std::{
        error::Error,
        fs::File,
        os::{fd::AsFd, unix::net::UnixStream},
        path::PathBuf,
    };
    use wayland_client::{
        Connection, Dispatch as CDispatch, EventQueue, QueueHandle, delegate_noop,
        protocol::{
            wl_buffer, wl_callback, wl_compositor, wl_pointer, wl_region, wl_registry, wl_seat,
            wl_shm, wl_shm_pool, wl_surface,
        },
    };

    type TestResult = Result<(), Box<dyn Error>>;
    struct FakeIn;
    #[derive(PartialEq, Eq, Hash)]
    struct FakeDev;
    impl Device for FakeDev {
        fn id(&self) -> String {
            "m".into()
        }
        fn name(&self) -> String {
            "m".into()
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
    struct Rel(f64, f64);
    struct Btn(u32, ButtonState);
    struct Ax(f64);
    macro_rules! ev {
        ($($t:ty),+) => {$(impl smithay::backend::input::Event<FakeIn> for $t {
            fn time(&self) -> u64 { 2000 }
            fn device(&self) -> FakeDev { FakeDev }
        })+};
    }
    ev!(Rel, Btn, Ax);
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
    impl PointerButtonEvent<FakeIn> for Btn {
        fn button_code(&self) -> u32 {
            self.0
        }
        fn state(&self) -> ButtonState {
            self.1
        }
    }
    impl PointerAxisEvent<FakeIn> for Ax {
        fn amount(&self, a: Axis) -> Option<f64> {
            (a == Axis::Vertical).then_some(self.0)
        }
        fn amount_v120(&self, _: Axis) -> Option<f64> {
            None
        }
        fn source(&self) -> AxisSource {
            AxisSource::Finger
        }
        fn relative_direction(&self, _: Axis) -> AxisRelativeDirection {
            AxisRelativeDirection::Identical
        }
    }
    impl InputBackend for FakeIn {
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
    struct CState {
        locked: usize,
        unlocked: usize,
        confined: usize,
        unconfined: usize,
        rel: Vec<(f64, f64)>,
        mgr: Option<ZwpPointerConstraintsV1>,
        rel_mgr: Option<ZwpRelativePointerManagerV1>,
        comp: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        seat: Option<wl_seat::WlSeat>,
        wm: Option<xdg_wm_base::XdgWmBase>,
        serial: u32,
        syncs: usize,
    }
    macro_rules! on_ev {
        ($iface:ty, |$s:ident, $ev:ident| $body:expr) => {
            impl CDispatch<$iface, ()> for CState {
                fn event(
                    $s: &mut Self,
                    _: &$iface,
                    $ev: <$iface as wayland_client::Proxy>::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                    $body
                }
            }
        };
    }
    impl CDispatch<wl_registry::WlRegistry, ()> for CState {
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
                    "wl_compositor" => s.comp = Some(reg.bind(name, version.min(6), qh, ())),
                    "wl_shm" => s.shm = Some(reg.bind(name, 1, qh, ())),
                    "wl_seat" => s.seat = Some(reg.bind(name, version.min(5), qh, ())),
                    "xdg_wm_base" => s.wm = Some(reg.bind(name, version.min(6), qh, ())),
                    "zwp_pointer_constraints_v1" => {
                        assert_eq!(version, 1);
                        s.mgr = Some(reg.bind(name, 1, qh, ()));
                    }
                    "zwp_relative_pointer_manager_v1" => {
                        assert_eq!(version, 1);
                        s.rel_mgr = Some(reg.bind(name, 1, qh, ()));
                    }
                    _ => {}
                }
            }
        }
    }
    on_ev!(ZwpLockedPointerV1, |s, ev| match ev {
        zwp_locked_pointer_v1::Event::Locked => s.locked += 1,
        zwp_locked_pointer_v1::Event::Unlocked => s.unlocked += 1,
        _ => {}
    });
    on_ev!(ZwpConfinedPointerV1, |s, ev| match ev {
        zwp_confined_pointer_v1::Event::Confined => s.confined += 1,
        zwp_confined_pointer_v1::Event::Unconfined => s.unconfined += 1,
        _ => {}
    });
    on_ev!(ZwpRelativePointerV1, |s, ev| {
        if let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = ev {
            s.rel.push((dx, dy));
        }
    });
    on_ev!(xdg_surface::XdgSurface, |s, ev| {
        if let xdg_surface::Event::Configure { serial } = ev {
            s.serial = serial;
        }
    });
    on_ev!(wl_callback::WlCallback, |s, _ev| s.syncs += 1);
    delegate_noop!(CState: ignore wl_compositor::WlCompositor);
    delegate_noop!(CState: ignore wl_surface::WlSurface);
    delegate_noop!(CState: ignore wl_region::WlRegion);
    delegate_noop!(CState: ignore wl_shm::WlShm);
    delegate_noop!(CState: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(CState: ignore wl_buffer::WlBuffer);
    delegate_noop!(CState: ignore wl_seat::WlSeat);
    delegate_noop!(CState: ignore wl_pointer::WlPointer);
    delegate_noop!(CState: ignore xdg_wm_base::XdgWmBase);
    delegate_noop!(CState: ignore xdg_toplevel::XdgToplevel);
    delegate_noop!(CState: ignore ZwpPointerConstraintsV1);
    delegate_noop!(CState: ignore ZwpRelativePointerManagerV1);

    struct Client {
        conn: Connection,
        _sock: UnixStream,
        queue: EventQueue<CState>,
        qh: QueueHandle<CState>,
        cs: CState,
        surf: wl_surface::WlSurface,
        ptr: wl_pointer::WlPointer,
        _keep: (
            ZwpRelativePointerV1,
            wl_shm_pool::WlShmPool,
            wl_buffer::WlBuffer,
            xdg_surface::XdgSurface,
            xdg_toplevel::XdgToplevel,
        ),
    }
    impl Client {
        fn sync_q(
            conn: &Connection,
            queue: &mut EventQueue<CState>,
            qh: &QueueHandle<CState>,
            cs: &mut CState,
            d: &mut Display<State>,
            st: &mut State,
        ) -> TestResult {
            let before = cs.syncs;
            conn.display().sync(qh, ());
            queue.flush()?;
            crate::display::step(d, st)?;
            queue.dispatch_pending(cs)?;
            if let Some(g) = queue.prepare_read() {
                g.read()?;
            }
            queue.dispatch_pending(cs)?;
            assert_eq!(cs.syncs, before + 1);
            Ok(())
        }
        fn map(d: &mut Display<State>, st: &mut State) -> Result<Self, Box<dyn Error>> {
            let (sfd, cfd) = UnixStream::pair()?;
            let _sock = cfd.try_clone()?;
            st.insert_peer(&mut d.handle(), sfd)?;
            let conn = Connection::from_socket(cfd)?;
            let (mut queue, mut cs) = (conn.new_event_queue(), CState::default());
            let qh = queue.handle();
            conn.display().get_registry(&qh, ());
            Self::sync_q(&conn, &mut queue, &qh, &mut cs, d, st)?;
            Self::sync_q(&conn, &mut queue, &qh, &mut cs, d, st)?;
            let ptr = cs.seat.as_ref().unwrap().get_pointer(&qh, ());
            let rel = cs
                .rel_mgr
                .as_ref()
                .unwrap()
                .get_relative_pointer(&ptr, &qh, ());
            let (w, h) = (400i32, 400i32);
            let f = File::from(memfd_create(c"qtile-c-shm", MemfdFlags::CLOEXEC)?);
            f.set_len(u64::try_from(w * h * 4)?)?;
            let pool = cs
                .shm
                .as_ref()
                .unwrap()
                .create_pool(f.as_fd(), w * h * 4, &qh, ());
            let buf = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &qh, ());
            let surf = cs.comp.as_ref().unwrap().create_surface(&qh, ());
            let xdg = cs.wm.as_ref().unwrap().get_xdg_surface(&surf, &qh, ());
            let top = xdg.get_toplevel(&qh, ());
            surf.commit();
            Self::sync_q(&conn, &mut queue, &qh, &mut cs, d, st)?;
            xdg.ack_configure(cs.serial);
            surf.attach(Some(&buf), 0, 0);
            surf.commit();
            Self::sync_q(&conn, &mut queue, &qh, &mut cs, d, st)?;
            Ok(Self {
                conn,
                _sock,
                queue,
                qh,
                cs,
                surf,
                ptr,
                _keep: (rel, pool, buf, xdg, top),
            })
        }
        fn sync(&mut self, d: &mut Display<State>, st: &mut State) -> TestResult {
            Self::sync_q(&self.conn, &mut self.queue, &self.qh, &mut self.cs, d, st)
        }
    }

    fn setup() -> Result<(Display<State>, State), Box<dyn Error>> {
        let size = OutputSize::new(800, 600).ok_or("bad size")?;
        let core = Core::with_groups(size, [("a".into(), vec![Layout::max(true, 0, [0; 4])], 0)])
            .ok_or("bad core")?;
        Ok(crate::display::tests::setup_with(core, None))
    }

    #[test]
    fn locked_relative_hint_and_focus_loss() -> TestResult {
        let (mut d, mut st) = setup()?;
        let mut c = Client::map(&mut d, &mut st)?;
        let ptr = st.seat.seat.get_pointer().unwrap();
        input::pointer::warp(&mut st, (100.0, 100.0).into());
        let lock = c.cs.mgr.as_ref().unwrap().lock_pointer(
            &c.surf,
            &c.ptr,
            None,
            Lifetime::Persistent,
            &c.qh,
            (),
        );
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.cs.locked, 1);
        assert!(is_active(&st));
        input::handle_event(
            &mut st,
            InputEvent::<FakeIn>::PointerMotion {
                event: Rel(25.0, -10.0),
            },
        );
        input::handle_event(
            &mut st,
            InputEvent::<FakeIn>::PointerButton {
                event: Btn(272, ButtonState::Pressed),
            },
        );
        input::handle_event(
            &mut st,
            InputEvent::<FakeIn>::PointerAxis { event: Ax(15.0) },
        );
        c.sync(&mut d, &mut st)?;
        assert_eq!(ptr.current_location(), (100.0, 100.0).into());
        assert_eq!(c.cs.rel, [(25.0, -10.0)]);
        lock.set_cursor_position_hint(f64::NAN, 50.0);
        c.surf.commit();
        c.sync(&mut d, &mut st)?;
        lock.set_cursor_position_hint(220.0, 140.0);
        c.surf.commit();
        c.sync(&mut d, &mut st)?;
        seat::focus_lost(&mut st);
        c.sync(&mut d, &mut st)?;
        assert_eq!(
            (c.cs.unlocked, is_active(&st), ptr.current_location()),
            (1, false, (220.0, 140.0).into())
        );
        input::handle_event(
            &mut st,
            InputEvent::<FakeIn>::PointerMotion {
                event: Rel(1.0, 0.0),
            },
        );
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.cs.locked, 2);
        let _ = st.core.handle(Event::SessionLock(LockState::Locked));
        sync_active(&mut st);
        c.sync(&mut d, &mut st)?;
        assert_eq!((c.cs.unlocked, is_active(&st)), (2, false));
        input::handle_event(
            &mut st,
            InputEvent::<FakeIn>::PointerMotion {
                event: Rel(1.0, 0.0),
            },
        );
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.cs.locked, 2);
        let _ = st.core.handle(Event::SessionLock(LockState::Unlocked));
        // Locked hit_test clears pointer focus on motion; refresh focus after manual unlock.
        input::pointer::warp(&mut st, ptr.current_location());
        lock.destroy();
        c.sync(&mut d, &mut st)?;
        let lock2 = c.cs.mgr.as_ref().unwrap().lock_pointer(
            &c.surf,
            &c.ptr,
            None,
            Lifetime::Persistent,
            &c.qh,
            (),
        );
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.cs.locked, 3);
        lock2.set_cursor_position_hint(150.0, 90.0);
        c.surf.commit();
        c.sync(&mut d, &mut st)?;
        lock2.destroy();
        c.sync(&mut d, &mut st)?;
        assert_eq!(
            (is_active(&st), ptr.current_location()),
            (false, (150.0, 90.0).into())
        );
        Ok(())
    }

    #[test]
    fn confined_clamps_shrinks_and_oneshot_does_not_reactivate() -> TestResult {
        let (mut d, mut st) = setup()?;
        let mut c = Client::map(&mut d, &mut st)?;
        let ptr = st.seat.seat.get_pointer().unwrap();
        let region = c.cs.comp.as_ref().unwrap().create_region(&c.qh, ());
        region.add(50, 50, 100, 100);
        input::pointer::warp(&mut st, (80.0, 80.0).into());
        let conf = c.cs.mgr.as_ref().unwrap().confine_pointer(
            &c.surf,
            &c.ptr,
            Some(&region),
            Lifetime::Oneshot,
            &c.qh,
            (),
        );
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.cs.confined, 1);
        input::handle_event(
            &mut st,
            InputEvent::<FakeIn>::PointerMotion {
                event: Rel(200.0, -200.0),
            },
        );
        c.sync(&mut d, &mut st)?;
        assert_eq!(ptr.current_location(), (149.0, 50.0).into());
        let smaller = c.cs.comp.as_ref().unwrap().create_region(&c.qh, ());
        smaller.add(60, 60, 40, 40);
        conf.set_region(Some(&smaller));
        c.surf.commit();
        c.sync(&mut d, &mut st)?;
        assert_eq!(ptr.current_location(), (99.0, 60.0).into());
        xdg::apply(&mut st, &[Effect::Focus(None)]);
        c.sync(&mut d, &mut st)?;
        assert_eq!((c.cs.unconfined, is_active(&st)), (1, false));
        let top = st.windows.visible_top_down().next().unwrap().id;
        xdg::apply(&mut st, &[Effect::Focus(Some(top))]);
        input::handle_event(
            &mut st,
            InputEvent::<FakeIn>::PointerMotion {
                event: Rel(1.0, 0.0),
            },
        );
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.cs.confined, 1);
        let lock = c.cs.mgr.as_ref().unwrap().lock_pointer(
            &c.surf,
            &c.ptr,
            None,
            Lifetime::Persistent,
            &c.qh,
            (),
        );
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.cs.locked, 1);
        c.surf.attach(None, 0, 0);
        c.surf.commit();
        c.sync(&mut d, &mut st)?;
        assert_eq!((c.cs.unlocked, is_active(&st)), (1, false));
        lock.destroy();
        conf.destroy();
        region.destroy();
        smaller.destroy();
        Ok(())
    }
}
