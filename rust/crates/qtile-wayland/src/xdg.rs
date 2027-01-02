//! XDG shell protocol handler and non-reentrant Core effect dispatch.
use crate::{
    display::State,
    input::FocusTarget,
    windows::{Ack, Commit},
};
use qtile_core::{Effect, Event, WindowId};
use qtile_ipc::events::EventKind;
use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    reexports::{
        wayland_protocols::xdg::shell::server::{
            xdg_popup::XdgPopup,
            xdg_positioner::{self, XdgPositioner},
            xdg_surface::{self, XdgSurface},
            xdg_toplevel::XdgToplevel,
            xdg_wm_base::{self, XdgWmBase},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, Resource,
            backend::{ClientId, ObjectId},
            delegate_dispatch, delegate_global_dispatch,
            protocol::{wl_output::WlOutput, wl_seat::WlSeat, wl_surface::WlSurface},
        },
    },
    utils::{SERIAL_COUNTER, Serial},
    wayland::{
        compositor::{self, BufferAssignment, SurfaceAttributes},
        shell::xdg::{
            Configure, PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface,
            XdgPositionerUserData, XdgShellHandler, XdgShellState, XdgShellSurfaceUserData,
            XdgSurfaceUserData, XdgToplevelSurfaceData, XdgToplevelSurfaceRoleAttributes,
            XdgWmBaseUserData,
        },
    },
};

const POS_LIMIT: i32 = i32::MAX / 4;

pub(crate) fn commit(state: &mut State, surface: &WlSurface) {
    let has_buffer = has_committed_buffer(surface);
    match state.windows.commit(surface, has_buffer) {
        Commit::None => {}
        Commit::Map(title) => {
            let effects = state.core.handle(Event::Map(title));
            let new_id = effects.iter().find_map(|effect| match *effect {
                Effect::Show(id, _) if !state.windows.contains_id(id) => Some(id),
                _ => None,
            });
            let mut mapped = None;
            if let Some(id) = new_id {
                state.windows.bind(surface, id);
                log_event(state, "map", id);
                let group = state.core.active_group().map(|g| g.name.clone());
                // Emit managed before focus so observers learn the ID without client_new (baseline focuses first).
                state.emit(EventKind::ClientManaged, Some(id.0), group, None);
                mapped = Some(id);
            }
            apply(state, &effects);
            if let Some(id) = mapped {
                crate::proto::foreign_toplevel::on_map(state, id, surface);
            }
        }
        Commit::Unmap(id) => {
            crate::proto::popup::dismiss_for_parent(state, surface);
            reparent_children(state, surface);
            reset_role(surface);
            retire(state, id);
        }
    }
}

pub(crate) fn reap_dead(state: &mut State) {
    let (dead, retired) = state.windows.drain_dead();
    for surface in &dead {
        crate::proto::popup::dismiss_for_parent(state, surface);
        reparent_children(state, surface);
    }
    crate::proto::popup::cleanup(state);
    for id in retired {
        retire(state, id);
    }
}

pub(crate) fn apply(state: &mut State, effects: &[Effect]) {
    let mut focus_changed = false;
    let mut sync_ws = false;
    for effect in effects {
        crate::proto::idle::apply(state, effect);
        match *effect {
            Effect::SyncToplevel(id) => crate::proto::foreign_toplevel::sync_toplevel(state, id),
            Effect::Close(id) => {
                let _ = crate::proto::foreign_toplevel::send_close(state, id);
            }
            Effect::SyncWorkspaces => sync_ws = true,
            Effect::Focus(_) => focus_changed = true,
            _ => {}
        }
    }
    if sync_ws {
        state.sync_workspaces();
    }
    if effects.iter().all(|e| {
        matches!(
            e,
            Effect::ReloadConfig
                | Effect::WarpPointer { .. }
                | Effect::SetIdleInhibited(_)
                | Effect::SetIdleTimers(_)
                | Effect::ChangeVt(_)
                | Effect::SyncWorkspaces
                | Effect::SyncToplevel(_)
                | Effect::Shutdown
        )
    }) {
        return;
    }
    state.dirty = true;
    for effect in effects {
        if let Effect::Focus(target) = *effect {
            state.emit(EventKind::ClientFocus, target.map(|id| id.0), None, None);
        }
    }
    let hiding: Vec<WlSurface> = effects
        .iter()
        .filter_map(|e| match *e {
            Effect::Hide(id) => state
                .windows
                .visible_top_down()
                .find(|w| w.id == id)
                .map(|w| w.surface.clone()),
            _ => None,
        })
        .collect();
    for surface in &hiding {
        crate::proto::popup::dismiss_for_parent(state, surface);
    }
    let wl_target = state.windows.apply(effects);
    #[cfg(feature = "xwayland")]
    let x11_target = crate::xwayland::wm::apply(state, effects);
    #[cfg(not(feature = "xwayland"))]
    let x11_target: Option<Option<FocusTarget>> = None;
    let target = match (wl_target, x11_target) {
        (Some(Some(wl)), _) => Some(Some(FocusTarget::Wayland(wl))),
        (_, Some(Some(x11))) => Some(Some(x11)),
        (Some(None), _) | (_, Some(None)) => Some(None),
        (None, None) => None,
    };
    let Some(target) = target else {
        if focus_changed {
            crate::proto::foreign_toplevel::sync_focus(state);
        }
        return;
    };
    if focus_changed {
        crate::proto::foreign_toplevel::sync_focus(state);
    }
    if state.core.is_locked() {
        return;
    }
    let mut target = target;
    let keep_exclusive = crate::proto::layer_shell::exclusive_focus_surface(state);
    if let Some(layer_wl) = keep_exclusive {
        target = Some(FocusTarget::Wayland(layer_wl));
    }
    crate::proto::popup::dismiss_for_focus_change(state, target.as_ref().map(|t| t.surface()));
    let clear = target.is_none();
    if let Some(keyboard) = state.seat.seat.get_keyboard() {
        keyboard.set_focus(state, target, SERIAL_COUNTER.next_serial());
    }
    if clear {
        // Smithay 0.7.1 skips focus_changed when clearing focus, retaining the client.
        crate::proto::selection::clear_focus(&state.display, &state.seat.seat);
        state.seat.keyboard.cancel_repeat_if_idle();
    }
}

fn retire(state: &mut State, id: WindowId) {
    state.dirty = true;
    let effects = state.core.handle(Event::Remove(id));
    log_event(state, "remove", id);
    state.emit(EventKind::ClientKilled, Some(id.0), None, None);
    crate::proto::foreign_toplevel::on_unmap(state, id);
    apply(state, &effects);
}

fn log_event(state: &mut State, kind: &str, id: WindowId) {
    if let Some(log) = state.log.as_mut() {
        let line = format!("qtile: {kind} {}\n", id.0);
        let _ = log.write_all(line.as_bytes());
    }
}

fn has_committed_buffer(surface: &WlSurface) -> bool {
    with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false)
}

fn has_pending_buffer(surface: &WlSurface) -> bool {
    compositor::with_states(surface, |states| {
        let mut attrs = states.cached_state.get::<SurfaceAttributes>();
        matches!(attrs.pending().buffer, Some(BufferAssignment::NewBuffer(_)))
            || matches!(attrs.current().buffer, Some(BufferAssignment::NewBuffer(_)))
    })
}

fn with_role<R>(
    surface: &WlSurface,
    f: impl FnOnce(&mut XdgToplevelSurfaceRoleAttributes) -> R,
) -> Option<R> {
    compositor::with_states(surface, |states| {
        let data = states.data_map.get::<XdgToplevelSurfaceData>()?;
        Some(f(&mut *data.lock().ok()?))
    })
}

fn has_toplevel(xdg: &XdgShellState, wl: &WlSurface, except: Option<&ObjectId>) -> bool {
    xdg.toplevel_surfaces()
        .iter()
        .any(|t| t.wl_surface() == wl && except != Some(&t.xdg_toplevel().id()))
}

fn reparent_children(state: &State, departing: &WlSurface) {
    let parent_of = |s: &WlSurface| with_role(s, |r| r.parent.clone()).flatten();
    let mut next = parent_of(departing);
    for _ in 0..=state.xdg.toplevel_surfaces().len() {
        let Some(parent) = next.as_ref().filter(|p| !state.windows.is_mapped(p)) else {
            break;
        };
        next = parent_of(parent);
    }
    let next = next.filter(|p| state.windows.is_mapped(p));
    for top in state.xdg.toplevel_surfaces() {
        let child = top.wl_surface();
        with_role(child, |role| {
            if role.parent.as_ref() == Some(departing) {
                role.parent = next.clone().filter(|p| p != child);
            }
        });
    }
}

fn reset_role(surface: &WlSurface) {
    with_role(surface, |role| {
        let caps = role.current.capabilities.clone();
        *role = XdgToplevelSurfaceRoleAttributes::default();
        role.current.capabilities = caps;
    });
    compositor::with_states(surface, |states| {
        let mut cached = states.cached_state.get::<SurfaceCachedState>();
        *cached.pending() = Default::default();
        *cached.current() = Default::default();
    });
}

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let Some(xdg) = self.windows.pending_xdg.take() else {
            return;
        };
        use xdg_surface::Error;
        let wl = surface.wl_surface();
        let id = surface.xdg_toplevel().id();
        if self.windows.contains_surface(wl) || has_toplevel(&self.xdg, wl, Some(&id)) {
            return xdg.post_error(Error::AlreadyConstructed, "surface already has a toplevel");
        }
        if !wl.is_alive() {
            return xdg.post_error(Error::NotConstructed, "wl_surface is destroyed");
        }
        if has_committed_buffer(wl) || has_pending_buffer(wl) {
            return xdg.post_error(Error::UnconfiguredBuffer, "buffer before initial configure");
        }
        self.windows.insert(surface, xdg, String::new());
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        crate::proto::popup::new_popup(self, surface, positioner);
    }

    fn grab(&mut self, surface: PopupSurface, seat: WlSeat, serial: Serial) {
        crate::proto::popup::grab(self, surface, seat, serial);
    }

    fn reposition_request(&mut self, surface: PopupSurface, pos: PositionerState, token: u32) {
        crate::proto::popup::reposition(self, surface, pos, token);
    }

    fn popup_destroyed(&mut self, _surface: PopupSurface) {
        crate::proto::popup::cleanup(self);
    }

    // Override Smithay defaults so client requests stay bounded and wait for initial commit.
    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.windows.request_configure(surface.wl_surface());
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.windows.request_configure(surface.wl_surface());
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
        self.windows.request_configure(surface.wl_surface());
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        self.windows.request_configure(surface.wl_surface());
    }

    fn ack_configure(&mut self, surface: WlSurface, configure: Configure) {
        if let Configure::Toplevel(cfg) = configure {
            if let Some(xdg) = self.windows.pending_xdg.take() {
                if self.windows.contains_surface(&surface) {
                    xdg.post_error(xdg_surface::Error::NotConstructed, "no active toplevel");
                }
                return;
            }
            self.windows.ack(&surface, cfg.serial);
        }
    }

    fn parent_changed(&mut self, surface: ToplevelSurface) {
        // xdg-shell treats an unmapped parent as null; hidden mapped parents stay valid.
        with_role(surface.wl_surface(), |role| {
            role.parent.take_if(|p| !self.windows.is_mapped(p));
        });
        if let Some(id) = self
            .proto
            .foreign_toplevel
            .window_for_surface(surface.wl_surface())
        {
            crate::proto::foreign_toplevel::sync_toplevel(self, id);
        }
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        let wl = surface.wl_surface();
        let title = with_role(wl, |r| r.title.clone())
            .flatten()
            .unwrap_or_default();
        if self.windows.set_title(wl, title).is_some() {
            crate::proto::foreign_toplevel::sync_role_meta(self, wl);
        }
    }

    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        crate::proto::foreign_toplevel::sync_role_meta(self, surface.wl_surface());
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        crate::proto::popup::dismiss_for_parent(self, surface.wl_surface());
        reparent_children(self, surface.wl_surface());
        if let Some(id) = self.windows.remove(&surface) {
            retire(self, id);
        }
    }
}

// Wrap XdgWmBase, XdgPositioner and XdgSurface (like shm.rs) to guard Smithay 0.7.1 gaps:
// duplicate xdg_surface, unchecked i32 math in get_geometry(), hidden XdgSurface handle, and
// missing or mismatched protocol errors.
impl Dispatch<XdgWmBase, XdgWmBaseUserData> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        wm: &XdgWmBase,
        request: xdg_wm_base::Request,
        data: &XdgWmBaseUserData,
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let popups = state.xdg.popup_surfaces();
        if let xdg_wm_base::Request::GetXdgSurface { ref surface, .. } = request
            && (state.windows.contains_surface(surface)
                || has_toplevel(&state.xdg, surface, None)
                || popups.iter().any(|p| p.wl_surface() == surface))
        {
            return wm.post_error(xdg_wm_base::Error::Role, "surface already has an xdg role");
        }
        <XdgShellState as Dispatch<XdgWmBase, XdgWmBaseUserData, Self>>::request(
            state, client, wm, request, data, dh, init,
        );
    }

    fn destroyed(state: &mut Self, id: ClientId, wm: &XdgWmBase, data: &XdgWmBaseUserData) {
        <XdgShellState as Dispatch<XdgWmBase, XdgWmBaseUserData, Self>>::destroyed(
            state, id, wm, data,
        );
    }
}

impl Dispatch<XdgPositioner, XdgPositionerUserData> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        pos: &XdgPositioner,
        mut request: xdg_positioner::Request,
        data: &XdgPositionerUserData,
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        use xdg_positioner::Request as R;
        // Pass sizes < 1 through so Smithay still posts InvalidInput.
        if let R::SetAnchorRect { x, y, .. } | R::SetOffset { x, y } = &mut request {
            *x = (*x).clamp(-POS_LIMIT, POS_LIMIT);
            *y = (*y).clamp(-POS_LIMIT, POS_LIMIT);
        }
        if let R::SetAnchorRect { width, height, .. } | R::SetSize { width, height } = &mut request
        {
            *width = (*width).min(POS_LIMIT);
            *height = (*height).min(POS_LIMIT);
        }
        <XdgShellState as Dispatch<XdgPositioner, XdgPositionerUserData, Self>>::request(
            state, client, pos, request, data, dh, init,
        );
    }
}

impl Dispatch<XdgSurface, XdgSurfaceUserData> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        xdg: &XdgSurface,
        request: xdg_surface::Request,
        data: &XdgSurfaceUserData,
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        use xdg_surface::{Error, Request};
        match request {
            Request::Destroy if state.windows.has_xdg(xdg) => {
                return xdg.post_error(Error::DefunctRoleObject, "destroyed before role object");
            }
            Request::GetToplevel { .. } if state.windows.has_xdg(xdg) => {
                return xdg.post_error(Error::AlreadyConstructed, "already has a toplevel");
            }
            Request::GetToplevel { .. } => state.windows.pending_xdg = Some(xdg.clone()),
            Request::SetWindowGeometry { width, height, .. } if width <= 0 || height <= 0 => {
                return xdg.post_error(Error::InvalidSize, "window geometry must be positive");
            }
            Request::SetWindowGeometry { .. } => state.windows.mark_geometry(xdg),
            Request::AckConfigure { serial } => {
                match state.windows.check_ack(xdg, Serial::from(serial)) {
                    Ack::Forward => {}
                    Ack::Stale => return,
                    Ack::Unknown => state.windows.pending_xdg = Some(xdg.clone()),
                    Ack::Invalid => {
                        let msg = format!("invalid configure serial: {serial}");
                        return xdg.post_error(Error::InvalidSerial, msg);
                    }
                }
            }
            _ => {}
        }
        <XdgShellState as Dispatch<XdgSurface, XdgSurfaceUserData, Self>>::request(
            state, client, xdg, request, data, dh, init,
        );
        state.windows.pending_xdg = None;
    }
}

delegate_global_dispatch!(State: [XdgWmBase: ()] => XdgShellState);
delegate_dispatch!(State: [XdgPopup: XdgShellSurfaceUserData] => XdgShellState);
delegate_dispatch!(State: [XdgToplevel: XdgShellSurfaceUserData] => XdgShellState);

#[cfg(test)]
mod tests;
