//! XDG popup tracking, output unconstraining, and pointer/keyboard grabs.

use crate::{
    display::State,
    input::{self, FocusTarget},
    windows::SceneWindow,
};
use qtile_core::{Rect, layout::Placement};
use smithay::{
    backend::input::ButtonState,
    desktop::{
        PopupGrab, PopupKeyboardGrab, PopupManager, PopupPointerGrab, PopupUngrabStrategy,
        find_popup_root_surface, get_popup_toplevel_coords,
    },
    input::{
        Seat,
        pointer::{
            AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent,
            GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
            GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent,
            GrabStartData as PointerGrabStartData, MotionEvent, PointerGrab, PointerInnerHandle,
            RelativeMotionEvent,
        },
    },
    reexports::wayland_server::{
        Resource,
        protocol::{wl_seat::WlSeat, wl_surface::WlSurface},
    },
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Serial},
    wayland::shell::xdg::{PopupSurface, PositionerState},
};

const POS_BOUND: i64 = (i32::MAX / 4) as i64;

#[derive(Default)]
pub(crate) struct PopupState {
    manager: PopupManager,
    active_grab: Option<(WlSurface, PopupGrab<State>)>,
}

/// Convert a popup's relative geometry offset into global logical surface-origin coordinates.
pub(crate) fn popup_origin(
    placement: Placement,
    rel_loc: Point<i32, Logical>,
    geo_loc: Point<i32, Logical>,
) -> Option<(i32, i32)> {
    let b = i64::from(placement.border);
    let x = i64::from(placement.x) + b + i64::from(rel_loc.x) - i64::from(geo_loc.x);
    let y = i64::from(placement.y) + b + i64::from(rel_loc.y) - i64::from(geo_loc.y);
    Some((i32::try_from(x).ok()?, i32::try_from(y).ok()?))
}

fn find_visible<'a>(state: &'a State, root: &WlSurface) -> Option<SceneWindow<'a>> {
    state.windows.visible_top_down().find(|w| w.surface == root)
}

fn output_for_placement(state: &State, p: Placement) -> Option<Rect> {
    let (pw, ph) = p.size.dimensions();
    let (px0, py0) = (i64::from(p.x), i64::from(p.y));
    let (px1, py1) = (px0 + i64::from(pw), py0 + i64::from(ph));
    let entries = state.outputs.entries();
    entries
        .iter()
        .filter_map(|e| e.logical_rect())
        .find(|r| {
            let (rw, rh) = r.size.dimensions();
            let (rx0, ry0) = (i64::from(r.x), i64::from(r.y));
            px0 < rx0 + i64::from(rw) && px1 > rx0 && py0 < ry0 + i64::from(rh) && py1 > ry0
        })
        .or_else(|| entries.iter().find_map(|e| e.logical_rect()))
}

fn root_bounds(state: &State, root: &WlSurface) -> Option<(Placement, Rect)> {
    if let Some(win) = find_visible(state, root) {
        let out = output_for_placement(state, win.placement)?;
        return Some((win.placement, out));
    }
    crate::proto::layer_shell::popup_bounds(state, root)
}

fn unconstrain(state: &State, popup: &PopupSurface, positioner: PositionerState) {
    let kind = popup.clone().into();
    let Ok(root) = find_popup_root_surface(&kind) else {
        return;
    };
    let Some((placement, out)) = root_bounds(state, &root) else {
        return;
    };
    let nested = get_popup_toplevel_coords(&kind);
    let b = i64::from(placement.border);
    let win_x = i64::from(placement.x) + b + i64::from(nested.x);
    let win_y = i64::from(placement.y) + b + i64::from(nested.y);
    let (ow, oh) = out.size.dimensions();
    let tx = (i64::from(out.x) - win_x).clamp(-POS_BOUND, POS_BOUND) as i32;
    let ty = (i64::from(out.y) - win_y).clamp(-POS_BOUND, POS_BOUND) as i32;
    let target = Rectangle::new((tx, ty).into(), (ow, oh).into());
    let geo = positioner.get_unconstrained_geometry(target);
    popup.with_pending_state(|s| {
        s.geometry = geo;
        s.positioner = positioner;
    });
}

fn current_positioner(popup: &PopupSurface) -> Option<PositionerState> {
    let mut pos = None;
    popup.with_pending_state(|s| pos = Some(s.positioner));
    pos
}

/// Register a new popup under a visible toplevel/layer root, or park it for `layer.get_popup`.
pub(crate) fn new_popup(state: &mut State, surface: PopupSurface, positioner: PositionerState) {
    surface.with_pending_state(|s| s.positioner = positioner);
    let kind = surface.clone().into();
    let root = match find_popup_root_surface(&kind) {
        Ok(root) => root,
        Err(_) => {
            if state.proto.popups.manager.track_popup(kind).is_err() {
                surface.send_popup_done();
            }
            return;
        }
    };
    if root_bounds(state, &root).is_none() {
        surface.send_popup_done();
        return;
    }
    unconstrain(state, &surface, positioner);
    if state.proto.popups.manager.track_popup(kind).is_err() {
        surface.send_popup_done();
    }
}

/// Bind a parked parentless popup after `zwlr_layer_surface_v1.get_popup`.
pub(crate) fn attach_layer_popup(state: &mut State, surface: &PopupSurface) {
    if let Some(pos) = current_positioner(surface) {
        unconstrain(state, surface, pos);
    }
    state.proto.popups.manager.commit(surface.wl_surface());
    if state
        .proto
        .popups
        .manager
        .find_popup(surface.wl_surface())
        .is_none()
    {
        let _ = state
            .proto
            .popups
            .manager
            .track_popup(surface.clone().into());
    }
    state.dirty = true;
}

/// Grab keyboard and pointer for a popup, dismissing any unrelated active grab.
pub(crate) fn grab(state: &mut State, surface: PopupSurface, seat_res: WlSeat, _serial: Serial) {
    if state.core.is_locked() || !surface.alive() {
        surface.send_popup_done();
        return;
    }
    let Some(seat) = Seat::<State>::from_resource(&seat_res) else {
        surface.send_popup_done();
        return;
    };
    let kind = surface.clone().into();
    let Ok(root) = find_popup_root_surface(&kind) else {
        surface.send_popup_done();
        return;
    };
    if root_bounds(state, &root).is_none()
        || crate::proto::layer_shell::exclusive_focus_surface(state).is_some_and(|ex| ex != root)
    {
        surface.send_popup_done();
        return;
    }
    if state
        .proto
        .popups
        .active_grab
        .as_ref()
        .is_some_and(|(r, _)| r != &root)
    {
        dismiss_active_grab(state, false);
    }
    // Use a fresh serial so clients sending serial 0 never collide across nested grabs.
    let grab_serial = SERIAL_COUNTER.next_serial();
    let Ok(grab) = state.proto.popups.manager.grab_popup(
        FocusTarget::Wayland(root.clone()),
        kind,
        &seat,
        grab_serial,
    ) else {
        return;
    };
    state.proto.popups.active_grab = Some((root, grab.clone()));
    if let Some(kb) = seat.get_keyboard() {
        kb.set_grab(state, PopupKeyboardGrab::new(&grab), grab.serial());
        kb.set_focus(
            state,
            Some(FocusTarget::Wayland(surface.wl_surface().clone())),
            grab.serial(),
        );
    }
    if let Some(ptr) = seat.get_pointer() {
        ptr.set_grab(
            state,
            ShellPopupPointerGrab::new(grab),
            grab_serial,
            smithay::input::pointer::Focus::Keep,
        );
    }
}

/// Unconstrain and acknowledge a client `xdg_popup.reposition` request.
pub(crate) fn reposition(
    state: &mut State,
    surface: PopupSurface,
    positioner: PositionerState,
    token: u32,
) {
    if !surface.alive() {
        return;
    }
    let kind = surface.clone().into();
    let Ok(root) = find_popup_root_surface(&kind) else {
        surface.send_popup_done();
        return;
    };
    if root_bounds(state, &root).is_none() {
        surface.send_popup_done();
        return;
    }
    unconstrain(state, &surface, positioner);
    let _ = surface.send_repositioned(token);
    state.dirty = true;
}

/// Return the toplevel or layer surface that owns the tree or popup chain of `surface`.
pub(crate) fn tree_root(state: &State, surface: &WlSurface) -> WlSurface {
    let mut root = surface.clone();
    while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
        root = parent;
    }
    state
        .proto
        .popups
        .manager
        .find_popup(&root)
        .and_then(|popup| find_popup_root_surface(&popup).ok())
        .unwrap_or(root)
}

/// Advance popup tracking on commit and send the initial configure after unconstraining.
pub(crate) fn on_commit(state: &mut State, surface: &WlSurface) {
    if !surface.is_alive() {
        return;
    }
    state.proto.popups.manager.commit(surface);
    let Some(smithay::desktop::PopupKind::Xdg(popup)) =
        state.proto.popups.manager.find_popup(surface)
    else {
        return;
    };
    if !popup.alive() {
        return;
    }
    if find_popup_root_surface(&popup.clone().into()).is_err() {
        popup.send_popup_done();
        return;
    }
    if !popup.is_initial_configure_sent() {
        if let Some(pos) = current_positioner(&popup) {
            unconstrain(state, &popup, pos);
        }
        let _ = popup.send_configure();
    }
    state.dirty = true;
}

/// Drop dead popups and clear any ended popup grab.
pub(crate) fn cleanup(state: &mut State) {
    state.proto.popups.manager.cleanup();
    let ended = state
        .proto
        .popups
        .active_grab
        .as_ref()
        .is_some_and(|(_, g)| g.has_ended());
    if ended {
        dismiss_active_grab(state, true);
    }
}

/// Dismiss all popups owned by `parent` (e.g. on hide, unmap, or destroy).
pub(crate) fn dismiss_for_parent(state: &mut State, parent: &WlSurface) {
    crate::proto::surface_ext::on_surface_hidden(parent);
    if state
        .proto
        .popups
        .active_grab
        .as_ref()
        .is_some_and(|(r, _)| r == parent)
    {
        dismiss_active_grab(state, false);
    }
    let popups: Vec<_> = PopupManager::popups_for_surface(parent)
        .map(|(p, _)| p)
        .collect();
    if !popups.is_empty() {
        for popup in &popups {
            let _ = PopupManager::dismiss_popup(parent, popup);
        }
        state.dirty = true;
    }
    state.proto.popups.manager.cleanup();
}

/// Dismiss the active popup grab when keyboard focus moves to a different root surface.
pub(crate) fn dismiss_for_focus_change(state: &mut State, target: Option<&WlSurface>) {
    let other = state
        .proto
        .popups
        .active_grab
        .as_ref()
        .is_some_and(|(r, _)| target != Some(r));
    if other {
        dismiss_active_grab(state, false);
    }
}

/// Dismiss any active grabbing popup (used by `input::cancel_grabs`).
pub(crate) fn dismiss_all(state: &mut State) {
    dismiss_active_grab(state, false);
    state.proto.popups.manager.cleanup();
}

fn ungrab_popups(grab: &mut PopupGrab<State>) {
    let root = grab
        .keyboard_grab_start_data()
        .focus
        .as_ref()
        .map(|f| f.surface().clone());
    let popups = |r: &WlSurface| {
        PopupManager::popups_for_surface(r)
            .map(|(p, _)| p.wl_surface().clone())
            .collect::<Vec<_>>()
    };
    let before = root.as_ref().map(popups).unwrap_or_default();
    let _ = grab.ungrab(PopupUngrabStrategy::All);
    let after = root.as_ref().map(popups).unwrap_or_default();
    for surface in before {
        if !after.contains(&surface) {
            crate::proto::surface_ext::on_surface_hidden(&surface);
        }
    }
}

fn dismiss_active_grab(state: &mut State, restore_root: bool) {
    let Some((root, mut grab)) = state.proto.popups.active_grab.take() else {
        return;
    };
    ungrab_popups(&mut grab);
    let serial = SERIAL_COUNTER.next_serial();
    if let Some(kb) = state.seat.seat.get_keyboard()
        && kb.is_grabbed()
    {
        kb.unset_grab(state);
        if let Some(ex) = crate::proto::layer_shell::exclusive_focus_surface(state) {
            kb.set_focus(state, Some(FocusTarget::Wayland(ex)), serial);
        } else if restore_root && root_bounds(state, &root).is_some() {
            kb.set_focus(state, Some(FocusTarget::Wayland(root)), serial);
        }
    }
    if let Some(ptr) = state.seat.seat.get_pointer()
        && ptr.is_grabbed()
    {
        ptr.unset_grab(state, serial, state.seat.last_time);
    }
    state.dirty = true;
}

struct ShellPopupPointerGrab {
    inner: PopupPointerGrab<State>,
    grab: PopupGrab<State>,
    restore_root: bool,
}

impl ShellPopupPointerGrab {
    fn new(grab: PopupGrab<State>) -> Self {
        Self {
            inner: PopupPointerGrab::new(&grab),
            grab,
            restore_root: true,
        }
    }

    fn same_client(&self, handle: &PointerInnerHandle<'_, State>) -> bool {
        handle
            .current_focus()
            .and_then(|f| {
                self.grab
                    .current_grab()
                    .map(|g| g.surface().id().same_client_as(&f.0.id()))
            })
            .unwrap_or(false)
    }
}

impl PointerGrab<State> for ShellPopupPointerGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        self.inner.motion(data, handle, focus, event);
    }

    fn relative_motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        self.inner.relative_motion(data, handle, focus, event);
    }

    fn button(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &ButtonEvent,
    ) {
        if self.grab.has_ended() {
            self.restore_root = false;
            data.proto.popups.active_grab = None;
            handle.unset_grab(self, data, event.serial, event.time, true);
            handle.button(data, event);
            return;
        }
        if event.state == ButtonState::Pressed && !self.same_client(handle) {
            let loc = handle.current_location();
            let (hit, win_id) = input::hit_test(data, loc);
            let focus_outside = win_id.is_some()
                || hit.as_ref().is_some_and(|h| {
                    crate::proto::layer_shell::is_on_demand_surface(data, h.target.surface())
                });
            self.restore_root = !focus_outside;
            data.proto.popups.active_grab = None;
            ungrab_popups(&mut self.grab);
            handle.unset_grab(self, data, event.serial, event.time, true);
            input::on_pointer_press(data, loc);
            handle.button(data, event);
            data.dirty = true;
            return;
        }
        handle.button(data, event);
    }

    fn axis(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        details: AxisFrame,
    ) {
        self.inner.axis(data, handle, details);
    }

    fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
        self.inner.frame(data, handle);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeBeginEvent,
    ) {
        self.inner.gesture_swipe_begin(data, handle, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeUpdateEvent,
    ) {
        self.inner.gesture_swipe_update(data, handle, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeEndEvent,
    ) {
        self.inner.gesture_swipe_end(data, handle, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchBeginEvent,
    ) {
        self.inner.gesture_pinch_begin(data, handle, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchUpdateEvent,
    ) {
        self.inner.gesture_pinch_update(data, handle, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchEndEvent,
    ) {
        self.inner.gesture_pinch_end(data, handle, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldBeginEvent,
    ) {
        self.inner.gesture_hold_begin(data, handle, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldEndEvent,
    ) {
        self.inner.gesture_hold_end(data, handle, event);
    }

    fn start_data(&self) -> &PointerGrabStartData<State> {
        self.inner.start_data()
    }

    fn unset(&mut self, data: &mut State) {
        if self.restore_root {
            self.inner.unset(data);
        } else if let Some(kb) = data.seat.seat.get_keyboard()
            && kb.is_grabbed()
        {
            kb.unset_grab(data);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::display::tests::setup_with;
    use qtile_core::{Core, Event, LockState, OutputSize, WindowId, layout::Layout};
    use qtile_ipc::events::EventKind;
    use smithay::{
        input::pointer::ButtonEvent as PtrBtn,
        reexports::{
            wayland_protocols::xdg::{
                activation::v1::client::{xdg_activation_token_v1, xdg_activation_v1},
                decoration::zv1::client::{
                    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
                },
                shell::client::{xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel},
                system_bell::v1::client::xdg_system_bell_v1,
            },
            wayland_server::Display,
        },
        wayland::shell::xdg::XdgShellHandler,
    };
    use std::{
        error::Error,
        io::{Read, Write},
        num::NonZeroU32,
    };
    use wayland_client::{
        Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
        protocol::{
            wl_buffer, wl_callback, wl_compositor, wl_registry, wl_seat, wl_shm, wl_shm_pool,
            wl_surface,
        },
    };

    type TestResult = Result<(), Box<dyn Error>>;

    #[derive(Default)]
    struct ShellProbe {
        comp: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        seat: Option<wl_seat::WlSeat>,
        wm: Option<
            smithay::reexports::wayland_protocols::xdg::shell::client::xdg_wm_base::XdgWmBase,
        >,
        xdg_deco_mgr: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
        activation: Option<xdg_activation_v1::XdgActivationV1>,
        bell: Option<xdg_system_bell_v1::XdgSystemBellV1>,
        xdg_modes: Vec<zxdg_toplevel_decoration_v1::Mode>,
        tokens: Vec<String>,
        popup_geos: Vec<(i32, i32, i32, i32)>,
        popup_done: usize,
        serials: Vec<u32>,
        syncs: usize,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for ShellProbe {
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
                    "wl_seat" => s.seat = Some(reg.bind(name, 5, qh, ())),
                    "xdg_wm_base" => s.wm = Some(reg.bind(name, version.min(6), qh, ())),
                    "zxdg_decoration_manager_v1" => {
                        s.xdg_deco_mgr = Some(reg.bind(name, 1, qh, ()))
                    }
                    "xdg_activation_v1" => s.activation = Some(reg.bind(name, 1, qh, ())),
                    "xdg_system_bell_v1" => s.bell = Some(reg.bind(name, 1, qh, ())),
                    _ => {}
                }
            }
        }
    }

    macro_rules! noop_s {
        ($($t:ty),+) => { $(wayland_client::delegate_noop!(ShellProbe: ignore $t);)+ };
    }
    noop_s!(
        wl_compositor::WlCompositor,
        wl_shm::WlShm,
        wl_shm_pool::WlShmPool,
        wl_buffer::WlBuffer,
        wl_surface::WlSurface,
        wl_seat::WlSeat,
        smithay::reexports::wayland_protocols::xdg::shell::client::xdg_wm_base::XdgWmBase,
        xdg_positioner::XdgPositioner,
        xdg_toplevel::XdgToplevel,
        zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
        xdg_activation_v1::XdgActivationV1,
        xdg_system_bell_v1::XdgSystemBellV1
    );

    impl Dispatch<wl_callback::WlCallback, ()> for ShellProbe {
        fn event(
            s: &mut Self,
            _: &wl_callback::WlCallback,
            ev: wl_callback::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if matches!(ev, wl_callback::Event::Done { .. }) {
                s.syncs += 1;
            }
        }
    }
    impl Dispatch<xdg_surface::XdgSurface, ()> for ShellProbe {
        fn event(
            s: &mut Self,
            _: &xdg_surface::XdgSurface,
            ev: xdg_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_surface::Event::Configure { serial } = ev {
                s.serials.push(serial);
            }
        }
    }
    impl Dispatch<xdg_popup::XdgPopup, ()> for ShellProbe {
        fn event(
            s: &mut Self,
            _: &xdg_popup::XdgPopup,
            ev: xdg_popup::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match ev {
                xdg_popup::Event::Configure {
                    x,
                    y,
                    width,
                    height,
                } => s.popup_geos.push((x, y, width, height)),
                xdg_popup::Event::PopupDone => s.popup_done += 1,
                _ => {}
            }
        }
    }
    impl Dispatch<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, ()> for ShellProbe {
        fn event(
            s: &mut Self,
            _: &zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
            ev: zxdg_toplevel_decoration_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let zxdg_toplevel_decoration_v1::Event::Configure {
                mode: WEnum::Value(m),
            } = ev
            {
                s.xdg_modes.push(m);
            }
        }
    }
    impl Dispatch<xdg_activation_token_v1::XdgActivationTokenV1, ()> for ShellProbe {
        fn event(
            s: &mut Self,
            _: &xdg_activation_token_v1::XdgActivationTokenV1,
            ev: xdg_activation_token_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_activation_token_v1::Event::Done { token } = ev {
                s.tokens.push(token);
            }
        }
    }

    struct Client {
        conn: Connection,
        queue: EventQueue<ShellProbe>,
        qh: QueueHandle<ShellProbe>,
        probe: ShellProbe,
        _sock: std::os::unix::net::UnixStream,
    }

    impl Client {
        fn connect(d: &mut Display<State>, st: &mut State) -> Result<Self, Box<dyn Error>> {
            let (srv, cli) = std::os::unix::net::UnixStream::pair()?;
            let _sock = cli.try_clone()?;
            st.insert_peer(&mut d.handle(), srv)?;
            let conn = Connection::from_socket(cli)?;
            let queue = conn.new_event_queue();
            let qh = queue.handle();
            conn.display().get_registry(&qh, ());
            let mut c = Self {
                conn,
                queue,
                qh,
                probe: ShellProbe::default(),
                _sock,
            };
            c.sync(d, st)?;
            c.sync(d, st)?;
            Ok(c)
        }

        fn sync(&mut self, d: &mut Display<State>, st: &mut State) -> TestResult {
            let before = self.probe.syncs;
            self.conn.display().sync(&self.qh, ());
            self.queue.flush()?;
            crate::display::step(d, st)?;
            self.queue.dispatch_pending(&mut self.probe)?;
            if let Some(guard) = self.queue.prepare_read() {
                guard.read()?;
            }
            self.queue.dispatch_pending(&mut self.probe)?;
            assert_eq!(self.probe.syncs, before + 1);
            Ok(())
        }
    }

    fn cols_state() -> (Display<State>, State) {
        let size = OutputSize::new(800, 600).unwrap();
        let cols = NonZeroU32::new(2).unwrap();
        let core = Core::with_groups(
            size,
            [(
                "a".into(),
                vec![
                    Layout::columns(cols, 0, 0, [0; 4], [0; 4]),
                    Layout::max(true, 0, [0; 4]),
                ],
                0,
            )],
        )
        .unwrap();
        setup_with(core, None)
    }

    type MappedTop = (
        wl_surface::WlSurface,
        xdg_surface::XdgSurface,
        xdg_toplevel::XdgToplevel,
        wl_shm_pool::WlShmPool,
        wl_buffer::WlBuffer,
    );

    fn map_top(
        c: &mut Client,
        d: &mut Display<State>,
        st: &mut State,
        w: i32,
        h: i32,
    ) -> Result<MappedTop, Box<dyn Error>> {
        let file = std::fs::File::from(rustix::fs::memfd_create(
            c"qtile-shell-t",
            rustix::fs::MemfdFlags::CLOEXEC,
        )?);
        file.set_len((w * h * 4) as u64)?;
        let pool = c.probe.shm.as_ref().unwrap().create_pool(
            std::os::fd::AsFd::as_fd(&file),
            w * h * 4,
            &c.qh,
            (),
        );
        let buf = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &c.qh, ());
        let wl = c.probe.comp.as_ref().unwrap().create_surface(&c.qh, ());
        let xdg = c.probe.wm.as_ref().unwrap().get_xdg_surface(&wl, &c.qh, ());
        let top = xdg.get_toplevel(&c.qh, ());
        wl.commit();
        c.sync(d, st)?;
        xdg.ack_configure(*c.probe.serials.last().unwrap());
        wl.attach(Some(&buf), 0, 0);
        wl.commit();
        c.sync(d, st)?;
        Ok((wl, xdg, top, pool, buf))
    }

    #[test]
    fn grabbing_popup_unconstrains_holds_focus_dismisses_and_handles_post_destroy_commit()
    -> TestResult {
        let (mut d, mut st) = cols_state();
        let mut a = Client::connect(&mut d, &mut st)?;
        let mut b = Client::connect(&mut d, &mut st)?;
        let (_wa_wl, wa_xdg, _wa_top, wa_pool, _wa_buf) =
            map_top(&mut a, &mut d, &mut st, 400, 600)?;
        let (_wb_wl, _wb_xdg, _wb_top, _wb_pool, _wb_buf) =
            map_top(&mut b, &mut d, &mut st, 400, 600)?;
        input::focus_window(&mut st, WindowId(1), false);
        assert_eq!(st.core.focus(), Some(WindowId(1)));

        let pos = a.probe.wm.as_ref().unwrap().create_positioner(&a.qh, ());
        pos.set_size(200, 150);
        pos.set_anchor_rect(350, 0, 50, 50);
        pos.set_constraint_adjustment(xdg_positioner::ConstraintAdjustment::SlideX);
        let p_wl = a.probe.comp.as_ref().unwrap().create_surface(&a.qh, ());
        let p_xdg = a
            .probe
            .wm
            .as_ref()
            .unwrap()
            .get_xdg_surface(&p_wl, &a.qh, ());
        let popup = p_xdg.get_popup(Some(&wa_xdg), &pos, &a.qh, ());
        popup.grab(a.probe.seat.as_ref().unwrap(), 0);
        p_wl.commit();
        a.sync(&mut d, &mut st)?;
        let p_buf = wa_pool.create_buffer(0, 200, 150, 800, wl_shm::Format::Argb8888, &a.qh, ());
        p_xdg.ack_configure(*a.probe.serials.last().unwrap());
        p_wl.attach(Some(&p_buf), 0, 0);
        p_wl.commit();
        a.sync(&mut d, &mut st)?;

        // Hit-test finds the popup above the neighboring toplevel (x=450 is inside window 2).
        let (hit, hit_id) = input::hit_test(&st, (450.0, 50.0).into());
        assert!(hit.is_some());
        assert_eq!(hit_id, Some(WindowId(1)));
        // Grab holds focus when pointer moves over window 2; clicking outside dismisses and focuses window 2.
        let ptr = st.seat.seat.get_pointer().unwrap();
        let kb = st.seat.seat.get_keyboard().unwrap();
        assert!(ptr.is_grabbed() && kb.is_grabbed());
        let (h2, _) = input::hit_test(&st, (700.0, 300.0).into());
        ptr.motion(
            &mut st,
            h2.map(|h| (h.target.surface().clone(), h.origin)),
            &MotionEvent {
                location: (700.0, 300.0).into(),
                serial: SERIAL_COUNTER.next_serial(),
                time: 10,
            },
        );
        assert_eq!(st.core.focus(), Some(WindowId(1)));
        ptr.button(
            &mut st,
            &PtrBtn {
                serial: SERIAL_COUNTER.next_serial(),
                time: 11,
                button: 272,
                state: ButtonState::Pressed,
            },
        );
        a.sync(&mut d, &mut st)?;
        assert_eq!(a.probe.popup_done, 1);
        assert_eq!(st.core.focus(), Some(WindowId(2)));
        assert!(!ptr.is_grabbed() && !kb.is_grabbed());

        // Destroy popup and commit again; server must stay healthy.
        popup.destroy();
        p_xdg.destroy();
        p_wl.commit();
        a.sync(&mut d, &mut st)?;
        let popup_handle = st.xdg.popup_surfaces().first().cloned();
        if let Some(handle) = popup_handle {
            XdgShellHandler::popup_destroyed(&mut st, handle);
        }

        // Hiding parent dismisses its popup; cancel_grabs dismisses a grabbing popup.
        let p2_wl = a.probe.comp.as_ref().unwrap().create_surface(&a.qh, ());
        let p2_xdg = a
            .probe
            .wm
            .as_ref()
            .unwrap()
            .get_xdg_surface(&p2_wl, &a.qh, ());
        let p2 = p2_xdg.get_popup(Some(&wa_xdg), &pos, &a.qh, ());
        p2.grab(a.probe.seat.as_ref().unwrap(), 0);
        p2_wl.commit();
        a.sync(&mut d, &mut st)?;
        input::cancel_grabs(&mut st);
        a.sync(&mut d, &mut st)?;
        assert_eq!(a.probe.popup_done, 2);
        assert!(!ptr.is_grabbed() && !kb.is_grabbed());

        p2.destroy();
        p2_xdg.destroy();
        let p3_wl = a.probe.comp.as_ref().unwrap().create_surface(&a.qh, ());
        let p3_xdg = a
            .probe
            .wm
            .as_ref()
            .unwrap()
            .get_xdg_surface(&p3_wl, &a.qh, ());
        let _p3 = p3_xdg.get_popup(Some(&wa_xdg), &pos, &a.qh, ());
        p3_wl.commit();
        a.sync(&mut d, &mut st)?;
        crate::xdg::apply(&mut st, &[qtile_core::Effect::Hide(WindowId(1))]);
        a.sync(&mut d, &mut st)?;
        assert_eq!(a.probe.popup_done, 3);

        // SlideX on window 1 vs right edge of 800px output: popup at x=350 width=200 stays inside output (x=0..800).
        pos.set_anchor_rect(700, 0, 50, 50);
        crate::xdg::apply(
            &mut st,
            &[qtile_core::Effect::Show(
                WindowId(1),
                Placement {
                    x: 0,
                    y: 0,
                    border: 0,
                    size: OutputSize::new(400, 600).unwrap(),
                },
            )],
        );
        let p4_wl = a.probe.comp.as_ref().unwrap().create_surface(&a.qh, ());
        let p4_xdg = a
            .probe
            .wm
            .as_ref()
            .unwrap()
            .get_xdg_surface(&p4_wl, &a.qh, ());
        let _p4 = p4_xdg.get_popup(Some(&wa_xdg), &pos, &a.qh, ());
        p4_wl.commit();
        a.sync(&mut d, &mut st)?;
        assert!(
            a.probe
                .popup_geos
                .last()
                .is_some_and(|&(x, _, w, _)| x >= 0 && x + w <= 800)
        );
        Ok(())
    }

    fn check_kde_ssd(d: &mut Display<State>, st: &mut State) -> TestResult {
        fn send(
            sock: &mut std::os::unix::net::UnixStream,
            oid: u32,
            op: u16,
            body: &[u8],
        ) -> std::io::Result<()> {
            let hdr = (((body.len() + 8) as u32) << 16) | u32::from(op);
            sock.write_all(&oid.to_ne_bytes())?;
            sock.write_all(&hdr.to_ne_bytes())?;
            sock.write_all(body)
        }
        fn wl_str(s: &str) -> Vec<u8> {
            let mut out = ((s.len() + 1) as u32).to_ne_bytes().to_vec();
            out.extend_from_slice(s.as_bytes());
            out.push(0);
            while !out.len().is_multiple_of(4) {
                out.push(0);
            }
            out
        }
        fn sync_wire(
            sock: &mut std::os::unix::net::UnixStream,
            d: &mut Display<State>,
            st: &mut State,
            cb: u32,
            mut on_ev: impl FnMut(u32, u16, &[u8]),
        ) -> TestResult {
            send(sock, 1, 0, &cb.to_ne_bytes())?;
            crate::display::step(d, st)?;
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = sock.read(&mut tmp)?;
                buf.extend_from_slice(&tmp[..n]);
                let mut off = 0;
                while buf.len() - off >= 8 {
                    let oid = u32::from_ne_bytes(buf[off..off + 4].try_into()?);
                    let hdr = u32::from_ne_bytes(buf[off + 4..off + 8].try_into()?);
                    let (sz, op) = ((hdr >> 16) as usize, (hdr & 0xffff) as u16);
                    if buf.len() - off < sz {
                        break;
                    }
                    let body = &buf[off + 8..off + sz];
                    off += sz;
                    on_ev(oid, op, body);
                    if oid == cb && op == 0 {
                        return Ok(());
                    }
                }
                buf.drain(..off);
            }
        }
        let (srv, mut cli) = std::os::unix::net::UnixStream::pair()?;
        cli.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
        st.insert_peer(&mut d.handle(), srv)?;
        send(&mut cli, 1, 1, &2u32.to_ne_bytes())?;
        let (mut comp_id, mut kde_id) = (None, None);
        sync_wire(&mut cli, d, st, 3, |oid, op, body| {
            if oid == 2 && op == 0 {
                let name = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                let len = u32::from_ne_bytes(body[4..8].try_into().unwrap()) as usize;
                let iface = std::str::from_utf8(&body[8..8 + len - 1]).unwrap();
                if iface == "wl_compositor" {
                    comp_id = Some(name);
                } else if iface == "org_kde_kwin_server_decoration_manager" {
                    kde_id = Some(name);
                }
            }
        })?;
        let mut bind = comp_id.unwrap().to_ne_bytes().to_vec();
        bind.extend(wl_str("wl_compositor"));
        bind.extend(1u32.to_ne_bytes());
        bind.extend(4u32.to_ne_bytes());
        send(&mut cli, 2, 0, &bind)?;
        let mut kbind = kde_id.unwrap().to_ne_bytes().to_vec();
        kbind.extend(wl_str("org_kde_kwin_server_decoration_manager"));
        kbind.extend(1u32.to_ne_bytes());
        kbind.extend(5u32.to_ne_bytes());
        send(&mut cli, 2, 0, &kbind)?;
        send(&mut cli, 4, 0, &6u32.to_ne_bytes())?;
        send(
            &mut cli,
            5,
            0,
            &[7u32.to_ne_bytes(), 6u32.to_ne_bytes()].concat(),
        )?;
        // Request Client mode (1); server must reply with Server mode (2).
        send(&mut cli, 7, 1, &1u32.to_ne_bytes())?;
        let (mut default_mode, mut modes) = (None, Vec::new());
        sync_wire(&mut cli, d, st, 8, |oid, op, body| {
            if oid == 5 && op == 0 {
                default_mode = Some(u32::from_ne_bytes(body[0..4].try_into().unwrap()));
            } else if oid == 7 && op == 0 {
                modes.push(u32::from_ne_bytes(body[0..4].try_into().unwrap()));
            }
        })?;
        assert_eq!(default_mode, Some(2));
        assert_eq!(modes, [2, 2]);
        Ok(())
    }

    #[test]
    fn ssd_activation_and_system_bell_contracts() -> TestResult {
        let (mut d, mut st) = cols_state();
        let mut a = Client::connect(&mut d, &mut st)?;
        let mut b = Client::connect(&mut d, &mut st)?;
        let (wa_wl, _wa_xdg, wa_top, _pa, _ba) = map_top(&mut a, &mut d, &mut st, 400, 600)?;
        let (wb_wl, _wb_xdg, _wb_top, _pb, _bb) = map_top(&mut b, &mut d, &mut st, 400, 600)?;
        assert_eq!(st.core.focus(), Some(WindowId(2)));

        // XDG and KDE decorations enforce server-side mode even after client requests client-side.
        let xdg_d = a
            .probe
            .xdg_deco_mgr
            .as_ref()
            .unwrap()
            .get_toplevel_decoration(&wa_top, &a.qh, ());
        a.sync(&mut d, &mut st)?;
        xdg_d.set_mode(zxdg_toplevel_decoration_v1::Mode::ClientSide);
        xdg_d.unset_mode();
        a.sync(&mut d, &mut st)?;
        assert!(a.probe.xdg_modes.len() >= 3);
        assert!(
            a.probe
                .xdg_modes
                .iter()
                .all(|&m| m == zxdg_toplevel_decoration_v1::Mode::ServerSide)
        );
        check_kde_ssd(&mut d, &mut st)?;

        // Activation without seat is denied.
        let act = a.probe.activation.as_ref().unwrap().clone();
        let t_no_seat = act.get_activation_token(&a.qh, ());
        t_no_seat.commit();
        a.sync(&mut d, &mut st)?;
        act.activate(a.probe.tokens.pop().unwrap(), &wa_wl);
        a.sync(&mut d, &mut st)?;
        assert_eq!(st.core.focus(), Some(WindowId(2)));

        // Valid seat token ignored while locked.
        let t_locked = act.get_activation_token(&a.qh, ());
        t_locked.set_serial(1, a.probe.seat.as_ref().unwrap());
        t_locked.commit();
        a.sync(&mut d, &mut st)?;
        st.core.handle(Event::SessionLock(LockState::Locked));
        act.activate(a.probe.tokens.pop().unwrap(), &wa_wl);
        a.sync(&mut d, &mut st)?;
        assert_eq!(st.core.focus(), Some(WindowId(2)));
        st.core.handle(Event::SessionLock(LockState::Unlocked));

        // Valid seat token activates while unlocked.
        let t_ok = act.get_activation_token(&a.qh, ());
        t_ok.set_serial(2, a.probe.seat.as_ref().unwrap());
        t_ok.commit();
        a.sync(&mut d, &mut st)?;
        act.activate(a.probe.tokens.pop().unwrap(), &wa_wl);
        a.sync(&mut d, &mut st)?;
        assert_eq!(st.core.focus(), Some(WindowId(1)));

        // System bell emits with and without a surface, including hidden mapped windows.
        st.events.clear();
        let bell = a.probe.bell.as_ref().unwrap().clone();
        bell.ring(None);
        bell.ring(Some(&wa_wl));
        // Switch to Max so window 2 is hidden yet mapped.
        let effects = st.core.handle(Event::NextLayout);
        crate::xdg::apply(&mut st, &effects);
        let bell_b = b.probe.bell.as_ref().unwrap().clone();
        bell_b.ring(Some(&wb_wl));
        a.sync(&mut d, &mut st)?;
        b.sync(&mut d, &mut st)?;
        let bells: Vec<_> = st
            .events
            .iter()
            .filter(|e| e.kind == EventKind::SystemBell)
            .map(|e| e.window_id)
            .collect();
        assert_eq!(bells, [None, Some(1), Some(2)]);
        Ok(())
    }

    #[test]
    fn decoration_on_destroyed_toplevel_posts_error_without_panic() -> TestResult {
        let (mut d, mut st) = cols_state();
        let mut healthy = Client::connect(&mut d, &mut st)?;
        let _hw = map_top(&mut healthy, &mut d, &mut st, 400, 600)?;

        // Dead wl_surface hits the get_toplevel().filter(alive).is_none() branch with pipelined set_mode.
        let mut bad1 = Client::connect(&mut d, &mut st)?;
        let (wl1, _xdg1, top1, _p1, _b1) = map_top(&mut bad1, &mut d, &mut st, 200, 200)?;
        wl1.destroy();
        bad1.sync(&mut d, &mut st)?;
        let mgr1 = bad1.probe.xdg_deco_mgr.as_ref().unwrap();
        let deco1 = mgr1.get_toplevel_decoration(&top1, &bad1.qh, ());
        deco1.set_mode(zxdg_toplevel_decoration_v1::Mode::ClientSide);
        let err1 = bad1.sync(&mut d, &mut st).unwrap_err();
        assert!(
            matches!(
                err1.downcast_ref::<wayland_client::backend::WaylandError>(),
                Some(wayland_client::backend::WaylandError::Protocol(p))
                    if p.object_interface == "zxdg_decoration_manager_v1"
                        && p.code == u32::from(zxdg_toplevel_decoration_v1::Error::Orphaned)
            ),
            "unexpected error for dead wl_surface: {err1}"
        );

        // Pipeline xdg_toplevel.destroy + get_toplevel_decoration + set_mode directly on the wire
        // (wayland-client drops requests referencing a proxy after local destroy()).
        let mut bad2 = Client::connect(&mut d, &mut st)?;
        let (_wl2, _xdg2, top2, _p2, _b2) = map_top(&mut bad2, &mut d, &mut st, 200, 200)?;
        let top2_id = top2.id().protocol_id();
        let mgr2_id = bad2.probe.xdg_deco_mgr.as_ref().unwrap().id().protocol_id();
        let mut raw = Vec::new();
        for (oid, op, body) in [
            (top2_id, 0u16, vec![]),
            (
                mgr2_id,
                1u16,
                [99u32.to_ne_bytes(), top2_id.to_ne_bytes()].concat(),
            ),
            (99u32, 1u16, 1u32.to_ne_bytes().to_vec()),
        ] {
            let hdr = (((body.len() + 8) as u32) << 16) | u32::from(op);
            raw.extend_from_slice(&oid.to_ne_bytes());
            raw.extend_from_slice(&hdr.to_ne_bytes());
            raw.extend_from_slice(&body);
        }
        bad2._sock.write_all(&raw)?;
        assert!(bad2.sync(&mut d, &mut st).is_err());

        healthy.sync(&mut d, &mut st)?;
        assert_eq!(st.core.members(), [WindowId(1)]);
        Ok(())
    }
}
