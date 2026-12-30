//! Custom `zwlr_foreign_toplevel_manager_v1` v3 protocol handler.

use crate::{display::State, outputs::Outputs};
use qtile_core::{BackendError, Core, Event, OutputId, WindowId, WindowState, layout::Placement};
use smithay::{
    input::Seat,
    reexports::{
        wayland_protocols_wlr::foreign_toplevel::v1::server::{
            zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
            zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::{ClientId, ObjectId},
            protocol::{wl_output::WlOutput, wl_surface::WlSurface},
        },
    },
    wayland::{compositor, shell::xdg::XdgToplevelSurfaceData},
};
use std::collections::{BTreeMap, BTreeSet, HashMap};

const VERSION: u32 = 3;

#[derive(Debug, Clone, Copy)]
pub(crate) struct ManagerUserData(u64);

#[derive(Debug, Clone, Copy)]
pub(crate) struct HandleUserData {
    manager_id: u64,
    window: WindowId,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Snapshot {
    title: String,
    app_id: String,
    parent: Option<WindowId>,
    outputs: BTreeSet<OutputId>,
    activated: bool,
    maximized: bool,
    minimized: bool,
    fullscreen: bool,
}

struct HandleEntry {
    resource: ZwlrForeignToplevelHandleV1,
    sent_outputs: Vec<(OutputId, WlOutput)>,
}

struct ManagerEntry {
    resource: Option<ZwlrForeignToplevelManagerV1>,
    handles: BTreeMap<WindowId, HandleEntry>,
}

impl ManagerEntry {
    fn parent_res(&self, parent: Option<WindowId>) -> Option<ZwlrForeignToplevelHandleV1> {
        parent
            .and_then(|pid| self.handles.get(&pid))
            .map(|h| h.resource.clone())
            .filter(Resource::is_alive)
    }

    fn sync_handle(
        &mut self,
        id: WindowId,
        prev: Option<&Snapshot>,
        next: &Snapshot,
        outputs: &Outputs,
    ) {
        let initial = prev.is_none();
        let parent_res = if initial || prev.is_some_and(|p| p.parent != next.parent) {
            self.parent_res(next.parent)
        } else {
            None
        };
        let Some(handle) = self.handles.get_mut(&id) else {
            return;
        };
        if !handle.resource.is_alive() {
            return;
        }
        let mut dirty = initial;
        if initial || prev.is_some_and(|p| p.title != next.title) {
            handle.resource.title(next.title.clone());
            dirty = true;
        }
        if initial || prev.is_some_and(|p| p.app_id != next.app_id) {
            handle.resource.app_id(next.app_id.clone());
            dirty = true;
        }
        if initial || prev.is_some_and(|p| !same_wire_state(p, next)) {
            send_state(&handle.resource, next);
            dirty = true;
        }
        if sync_handle_outputs(handle, outputs, &next.outputs) {
            dirty = true;
        }
        let parent_changed = prev.is_some_and(|p| p.parent != next.parent);
        if handle.resource.version() >= 3 && (parent_changed || (initial && parent_res.is_some())) {
            handle.resource.parent(parent_res.as_ref());
            dirty = true;
        }
        if dirty {
            handle.resource.done();
        }
    }
}

struct ToplevelEntry {
    surface: WlSurface,
    snapshot: Snapshot,
}

pub(crate) struct ForeignToplevelState {
    next_manager_id: u64,
    managers: BTreeMap<u64, ManagerEntry>,
    toplevels: BTreeMap<WindowId, ToplevelEntry>,
    by_surface: HashMap<ObjectId, WindowId>,
}

impl ForeignToplevelState {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        display.create_global::<State, ZwlrForeignToplevelManagerV1, _>(VERSION, ());
        Self {
            next_manager_id: 1,
            managers: BTreeMap::new(),
            toplevels: BTreeMap::new(),
            by_surface: HashMap::new(),
        }
    }

    pub(crate) fn window_for_surface(&self, surface: &WlSurface) -> Option<WindowId> {
        self.by_surface.get(&surface.id()).copied()
    }
}

fn create_handle(
    dh: &DisplayHandle,
    client: &Client,
    manager: &ZwlrForeignToplevelManagerV1,
    manager_id: u64,
    window: WindowId,
) -> Option<HandleEntry> {
    let resource = client
        .create_resource::<ZwlrForeignToplevelHandleV1, HandleUserData, State>(
            dh,
            manager.version(),
            HandleUserData { manager_id, window },
        )
        .ok()?;
    manager.toplevel(&resource);
    Some(HandleEntry {
        resource,
        sent_outputs: Vec::new(),
    })
}

fn same_wire_state(a: &Snapshot, b: &Snapshot) -> bool {
    (a.activated, a.maximized, a.minimized, a.fullscreen)
        == (b.activated, b.maximized, b.minimized, b.fullscreen)
}

fn send_state(handle: &ZwlrForeignToplevelHandleV1, snap: &Snapshot) {
    use zwlr_foreign_toplevel_handle_v1::State as S;
    let version = handle.version();
    let mut bytes = Vec::with_capacity(16);
    for (flag, val) in [
        (snap.maximized, S::Maximized),
        (snap.minimized, S::Minimized),
        (snap.activated, S::Activated),
        (snap.fullscreen && version >= 2, S::Fullscreen),
    ] {
        if flag {
            bytes.extend_from_slice(&(val as u32).to_ne_bytes());
        }
    }
    handle.state(bytes);
}

fn sync_handle_outputs(
    handle: &mut HandleEntry,
    outputs: &Outputs,
    desired: &BTreeSet<OutputId>,
) -> bool {
    let mut changed = false;
    handle.sent_outputs.retain(|(oid, out)| {
        if !out.is_alive() {
            return false;
        }
        if !desired.contains(oid) {
            handle.resource.output_leave(out);
            changed = true;
            return false;
        }
        true
    });
    let Some(client) = handle.resource.client() else {
        return changed;
    };
    for &oid in desired {
        let Some(managed) = outputs.entries().iter().find(|e| e.id == oid) else {
            continue;
        };
        for wl_out in managed.output.client_outputs(&client) {
            if wl_out.is_alive()
                && !handle
                    .sent_outputs
                    .iter()
                    .any(|(seen_id, seen_out)| *seen_id == oid && seen_out == &wl_out)
            {
                handle.resource.output_enter(&wl_out);
                handle.sent_outputs.push((oid, wl_out));
                changed = true;
            }
        }
    }
    changed
}

fn surface_role_meta(surface: &WlSurface) -> (String, String, Option<WlSurface>) {
    compositor::with_states(surface, |states| {
        states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .and_then(|data| data.lock().ok())
            .map(|r| {
                (
                    r.title.clone().unwrap_or_default(),
                    r.app_id.clone().unwrap_or_default(),
                    r.parent.clone(),
                )
            })
            .unwrap_or_default()
    })
}

fn outputs_for_placement(outputs: &Outputs, placement: Option<Placement>) -> BTreeSet<OutputId> {
    let Some(p) = placement else {
        return BTreeSet::new();
    };
    let (w, h, b) = (
        i64::from(p.size.dimensions().0),
        i64::from(p.size.dimensions().1),
        i64::from(p.border),
    );
    let (ax0, ay0) = (i64::from(p.x), i64::from(p.y));
    let (ax1, ay1) = (
        ax0.saturating_add(w).saturating_add(2 * b),
        ay0.saturating_add(h).saturating_add(2 * b),
    );
    outputs
        .entries()
        .iter()
        .filter(|e| {
            e.logical_rect().is_some_and(|r| {
                let (bx0, by0) = (i64::from(r.x), i64::from(r.y));
                let (bx1, by1) = (
                    bx0.saturating_add(i64::from(r.size.dimensions().0)),
                    by0.saturating_add(i64::from(r.size.dimensions().1)),
                );
                ax0 < bx1 && ax1 > bx0 && ay0 < by1 && ay1 > by0
            })
        })
        .map(|e| e.id)
        .collect()
}

fn build_snapshot(
    id: WindowId,
    surface: &WlSurface,
    core: &Core,
    by_surface: &HashMap<ObjectId, WindowId>,
    outputs: &Outputs,
    placement: Option<Placement>,
) -> Snapshot {
    let (role_title, role_app_id, role_parent) = surface_role_meta(surface);
    let meta = core.window_meta(id);
    let ws = core.window_state(id).unwrap_or_default();
    Snapshot {
        title: meta.and_then(|m| m.title.clone()).unwrap_or(role_title),
        app_id: meta.and_then(|m| m.app_id.clone()).unwrap_or(role_app_id),
        parent: role_parent
            .and_then(|p| by_surface.get(&p.id()).copied())
            .filter(|&pid| pid != id),
        outputs: outputs_for_placement(outputs, placement),
        activated: core.focus() == Some(id),
        maximized: ws.maximized,
        minimized: ws.minimized,
        fullscreen: ws.fullscreen,
    }
}

fn placement_of(state: &State, id: WindowId) -> Option<Placement> {
    state
        .windows
        .visible_top_down()
        .find(|w| w.id == id)
        .map(|w| w.placement)
}

fn prune_stopped(ftl: &mut ForeignToplevelState) {
    ftl.managers
        .retain(|_, entry| entry.resource.is_some() || !entry.handles.is_empty());
}

/// Register a newly mapped toplevel and advertise its complete initial snapshot.
pub(crate) fn on_map(state: &mut State, id: WindowId, surface: &WlSurface) {
    let (role_title, role_app_id, _) = surface_role_meta(surface);
    if !role_app_id.is_empty()
        && let Some(mut meta) = state.core.window_meta(id).cloned()
    {
        if meta.title.is_none() && !role_title.is_empty() {
            meta.title = Some(role_title);
        }
        meta.app_id = Some(role_app_id);
        let _ = state.core.handle(Event::SetWindowMeta { window: id, meta });
    }
    let placement = placement_of(state, id);
    let snap = build_snapshot(
        id,
        surface,
        &state.core,
        &state.proto.foreign_toplevel.by_surface,
        &state.outputs,
        placement,
    );
    let ftl = &mut state.proto.foreign_toplevel;
    ftl.by_surface.insert(surface.id(), id);
    for (&manager_id, manager) in &mut ftl.managers {
        let Some(res) = manager.resource.as_ref() else {
            continue;
        };
        let Some(client) = res.client() else {
            continue;
        };
        if let Some(handle) = create_handle(&state.display, &client, res, manager_id, id) {
            manager.handles.insert(id, handle);
            manager.sync_handle(id, None, &snap, &state.outputs);
        }
    }
    ftl.toplevels.insert(
        id,
        ToplevelEntry {
            surface: surface.clone(),
            snapshot: snap,
        },
    );
}

/// Close and remove a retired toplevel, updating any children whose parent changed.
pub(crate) fn on_unmap(state: &mut State, id: WindowId) {
    let ftl = &mut state.proto.foreign_toplevel;
    if let Some(entry) = ftl.toplevels.remove(&id) {
        ftl.by_surface.remove(&entry.surface.id());
    }
    for manager in ftl.managers.values_mut() {
        if let Some(handle) = manager.handles.remove(&id)
            && handle.resource.is_alive()
        {
            handle.resource.closed();
        }
    }
    prune_stopped(ftl);
    let children: Vec<WindowId> = ftl
        .toplevels
        .iter()
        .filter(|(_, e)| e.snapshot.parent == Some(id))
        .map(|(&wid, _)| wid)
        .collect();
    for child in children {
        sync_toplevel(state, child);
    }
}

/// Sync title, app_id, parent, outputs, and window state for one mapped toplevel.
pub(crate) fn sync_toplevel(state: &mut State, id: WindowId) {
    let Some(surface) = state
        .proto
        .foreign_toplevel
        .toplevels
        .get(&id)
        .map(|e| e.surface.clone())
    else {
        return;
    };
    let placement = placement_of(state, id);
    let next = build_snapshot(
        id,
        &surface,
        &state.core,
        &state.proto.foreign_toplevel.by_surface,
        &state.outputs,
        placement,
    );
    let ftl = &mut state.proto.foreign_toplevel;
    let Some(entry) = ftl.toplevels.get_mut(&id) else {
        return;
    };
    let prev = std::mem::replace(&mut entry.snapshot, next.clone());
    for manager in ftl.managers.values_mut() {
        manager.sync_handle(id, Some(&prev), &next, &state.outputs);
    }
}

/// Sync activated flag across all tracked toplevels after a Core focus change.
pub(crate) fn sync_focus(state: &mut State) {
    let focused = state.core.focus();
    let ftl = &mut state.proto.foreign_toplevel;
    for (&id, entry) in &mut ftl.toplevels {
        let active = focused == Some(id);
        if entry.snapshot.activated == active {
            continue;
        }
        entry.snapshot.activated = active;
        for manager in ftl.managers.values() {
            if let Some(handle) = manager.handles.get(&id)
                && handle.resource.is_alive()
            {
                send_state(&handle.resource, &entry.snapshot);
                handle.resource.done();
            }
        }
    }
}

/// Sync `output_enter`/`output_leave` across all tracked toplevels.
pub(crate) fn sync_outputs(state: &mut State) {
    let visible: BTreeMap<WindowId, Placement> = state
        .windows
        .visible_top_down()
        .map(|w| (w.id, w.placement))
        .collect();
    let ftl = &mut state.proto.foreign_toplevel;
    for (&id, entry) in &mut ftl.toplevels {
        entry.snapshot.outputs = outputs_for_placement(&state.outputs, visible.get(&id).copied());
        for manager in ftl.managers.values_mut() {
            if let Some(handle) = manager.handles.get_mut(&id)
                && handle.resource.is_alive()
                && sync_handle_outputs(handle, &state.outputs, &entry.snapshot.outputs)
            {
                handle.resource.done();
            }
        }
    }
}

/// Sync XDG `title` and `app_id` role attributes into `Core` metadata.
pub(crate) fn sync_role_meta(state: &mut State, surface: &WlSurface) {
    let Some(id) = state.proto.foreign_toplevel.window_for_surface(surface) else {
        return;
    };
    let (role_title, role_app_id, _) = surface_role_meta(surface);
    let Some(mut meta) = state.core.window_meta(id).cloned() else {
        return;
    };
    let title_opt = (!role_title.is_empty()).then_some(role_title);
    if title_opt.is_none() && meta.title.is_some() {
        state.core.set_title(id, String::new());
    }
    meta.title = title_opt;
    meta.app_id = (!role_app_id.is_empty()).then_some(role_app_id);
    let effects = state.core.handle(Event::SetWindowMeta { window: id, meta });
    if !effects.is_empty() {
        crate::xdg::apply(state, &effects);
    }
}

/// Send `xdg_toplevel.close` for a tracked window ID.
pub(crate) fn send_close(state: &State, id: WindowId) -> Result<(), BackendError> {
    let surface = &state
        .proto
        .foreign_toplevel
        .toplevels
        .get(&id)
        .ok_or(BackendError::MissingWindow(id))?
        .surface;
    state
        .xdg
        .toplevel_surfaces()
        .iter()
        .find(|t| t.wl_surface() == surface)
        .ok_or(BackendError::MissingWindow(id))?
        .send_close();
    Ok(())
}

fn update_window_state(state: &mut State, id: WindowId, mutate: impl FnOnce(&mut WindowState)) {
    let Some(mut ws) = state.core.window_state(id) else {
        return;
    };
    mutate(&mut ws);
    let effects = state.core.handle(Event::SetWindowState {
        window: id,
        state: ws,
    });
    if !effects.is_empty() {
        crate::xdg::apply(state, &effects);
    }
}

impl GlobalDispatch<ZwlrForeignToplevelManagerV1, ()> for State {
    fn bind(
        state: &mut Self,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<ZwlrForeignToplevelManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let ftl = &mut state.proto.foreign_toplevel;
        let id = ftl.next_manager_id;
        ftl.next_manager_id = id.saturating_add(1);
        let manager = data_init.init(resource, ManagerUserData(id));
        let mut entry = ManagerEntry {
            handles: BTreeMap::new(),
            resource: None,
        };
        // First pass creates all handles so parent links can reference any existing toplevel.
        for &win_id in ftl.toplevels.keys() {
            if let Some(handle) = create_handle(dh, client, &manager, id, win_id) {
                entry.handles.insert(win_id, handle);
            }
        }
        entry.resource = Some(manager);
        for (&win_id, top) in &ftl.toplevels {
            entry.sync_handle(win_id, None, &top.snapshot, &state.outputs);
        }
        ftl.managers.insert(id, entry);
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ManagerUserData> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &ZwlrForeignToplevelManagerV1,
        request: zwlr_foreign_toplevel_manager_v1::Request,
        data: &ManagerUserData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Request::Stop = request {
            let ftl = &mut state.proto.foreign_toplevel;
            if let Some(entry) = ftl.managers.get_mut(&data.0)
                && let Some(manager) = entry.resource.take()
                && manager.is_alive()
            {
                manager.finished();
            }
            prune_stopped(ftl);
        }
    }

    fn destroyed(
        state: &mut Self,
        _: ClientId,
        _: &ZwlrForeignToplevelManagerV1,
        data: &ManagerUserData,
    ) {
        let ftl = &mut state.proto.foreign_toplevel;
        if let Some(entry) = ftl.managers.get_mut(&data.0) {
            entry.resource = None;
        }
        prune_stopped(ftl);
    }
}

impl Dispatch<ZwlrForeignToplevelHandleV1, HandleUserData> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        handle: &ZwlrForeignToplevelHandleV1,
        request: zwlr_foreign_toplevel_handle_v1::Request,
        data: &HandleUserData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Request as R;
        let is_live = state
            .proto
            .foreign_toplevel
            .managers
            .get(&data.manager_id)
            .and_then(|m| m.handles.get(&data.window))
            .is_some_and(|h| h.resource.id() == handle.id());
        if !is_live || state.core.is_locked() {
            return;
        }
        match request {
            R::SetMaximized => update_window_state(state, data.window, |ws| ws.maximized = true),
            R::UnsetMaximized => update_window_state(state, data.window, |ws| ws.maximized = false),
            R::SetMinimized => update_window_state(state, data.window, |ws| ws.minimized = true),
            R::UnsetMinimized => update_window_state(state, data.window, |ws| ws.minimized = false),
            R::SetFullscreen { .. } => {
                update_window_state(state, data.window, |ws| ws.fullscreen = true);
            }
            R::UnsetFullscreen => {
                update_window_state(state, data.window, |ws| ws.fullscreen = false);
            }
            R::Activate { seat } if Seat::<State>::from_resource(&seat).is_some() => {
                let effects = state.core.handle(Event::Focus {
                    window: data.window,
                    warp: false,
                });
                if !effects.is_empty() {
                    crate::xdg::apply(state, &effects);
                    state.sync_surface_outputs();
                }
            }
            R::Close => {
                let effects = state.core.handle(Event::RequestClose(data.window));
                if !effects.is_empty() {
                    crate::xdg::apply(state, &effects);
                }
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _: ClientId,
        handle: &ZwlrForeignToplevelHandleV1,
        data: &HandleUserData,
    ) {
        let ftl = &mut state.proto.foreign_toplevel;
        if let Some(manager) = ftl.managers.get_mut(&data.manager_id)
            && manager
                .handles
                .get(&data.window)
                .is_some_and(|h| h.resource.id() == handle.id())
        {
            manager.handles.remove(&data.window);
        }
        prune_stopped(ftl);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        display::{State, step, tests::setup_with},
        outputs::OutputSpec,
    };
    use qtile_core::{Core, Effect, LockState, OutputSize};
    use rustix::fs::{MemfdFlags, memfd_create};
    use smithay::reexports::{
        wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
        wayland_protocols_wlr::foreign_toplevel::v1::client::{
            zwlr_foreign_toplevel_handle_v1::{self as fh, ZwlrForeignToplevelHandleV1},
            zwlr_foreign_toplevel_manager_v1::{self as fm, ZwlrForeignToplevelManagerV1},
        },
        wayland_server::Display,
    };
    use std::{
        error::Error,
        fs::File,
        io,
        os::{
            fd::AsFd,
            unix::{fs::FileExt, net::UnixStream},
        },
    };
    use wayland_client::{
        Connection, Dispatch as CDispatch, EventQueue, Proxy, QueueHandle,
        backend::ObjectId as CObjectId,
        delegate_noop, event_created_child,
        protocol::{
            wl_callback, wl_compositor, wl_output, wl_registry, wl_seat, wl_shm, wl_shm_pool,
            wl_surface,
        },
    };

    #[derive(Default, Debug, Clone)]
    struct Seen {
        title: Option<String>,
        app_id: Option<String>,
        states: Vec<u32>,
        outputs: Vec<u32>,
        parent: Option<Option<CObjectId>>,
        done: usize,
        closed: bool,
    }

    #[derive(Default)]
    struct ClientState {
        bind_ftl: bool,
        comp: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        seat: Option<wl_seat::WlSeat>,
        wm_base: Option<xdg_wm_base::XdgWmBase>,
        ftl: Option<ZwlrForeignToplevelManagerV1>,
        outputs: Vec<(u32, wl_output::WlOutput)>,
        handles: Vec<ZwlrForeignToplevelHandleV1>,
        seen: HashMap<CObjectId, Seen>,
        finished: bool,
        serials: Vec<u32>,
        xdg_closes: usize,
        syncs: usize,
    }

    impl CDispatch<wl_registry::WlRegistry, ()> for ClientState {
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
                    "wl_seat" => s.seat = Some(reg.bind(name, version.min(7), qh, ())),
                    "xdg_wm_base" => s.wm_base = Some(reg.bind(name, version.min(6), qh, ())),
                    "wl_output" => s
                        .outputs
                        .push((name, reg.bind(name, version.min(4), qh, ()))),
                    "zwlr_foreign_toplevel_manager_v1" if s.bind_ftl => {
                        s.ftl = Some(reg.bind(name, version.min(3), qh, ()));
                    }
                    _ => {}
                }
            }
        }
    }

    macro_rules! on_ev {
        ($t:ty, |$s:ident, $p:ident, $e:ident| $b:expr $(; $($x:tt)*)?) => {
            impl CDispatch<$t, ()> for ClientState {
                fn event($s: &mut Self, $p: &$t, $e: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) { $b }
                $($($x)*)?
            }
        };
    }

    on_ev!(ZwlrForeignToplevelManagerV1, |s, _p, ev| match ev {
        fm::Event::Toplevel { toplevel } => {
            s.seen.entry(toplevel.id()).or_default();
            s.handles.push(toplevel);
        }
        fm::Event::Finished => s.finished = true,
        _ => {}
    }; event_created_child!(Self, ZwlrForeignToplevelManagerV1, [
        fm::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]););
    on_ev!(ZwlrForeignToplevelHandleV1, |s, h, ev| {
        let oid = match &ev {
            fh::Event::OutputEnter { output } | fh::Event::OutputLeave { output } => s
                .outputs
                .iter()
                .find(|(_, o)| o == output)
                .map_or(0, |(n, _)| *n),
            _ => 0,
        };
        let e = s.seen.entry(h.id()).or_default();
        match ev {
            fh::Event::Title { title } => e.title = Some(title),
            fh::Event::AppId { app_id } => e.app_id = Some(app_id),
            fh::Event::State { state } => {
                e.states = state
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&b| u32::from_ne_bytes(b))
                    .collect();
            }
            fh::Event::OutputEnter { .. } => e.outputs.push(oid),
            fh::Event::OutputLeave { .. } => e.outputs.retain(|&x| x != oid),
            fh::Event::Parent { parent } => e.parent = Some(parent.map(|p| p.id())),
            fh::Event::Done => e.done += 1,
            fh::Event::Closed => e.closed = true,
            _ => {}
        }
    });
    on_ev!(xdg_surface::XdgSurface, |s, _p, ev| {
        if let xdg_surface::Event::Configure { serial } = ev {
            s.serials.push(serial);
        }
    });
    on_ev!(xdg_toplevel::XdgToplevel, |s, _p, ev| {
        if matches!(ev, xdg_toplevel::Event::Close) {
            s.xdg_closes += 1;
        }
    });
    on_ev!(wl_callback::WlCallback, |s, _p, ev| {
        if matches!(ev, wl_callback::Event::Done { .. }) {
            s.syncs += 1;
        }
    });

    delegate_noop!(ClientState: ignore wl_compositor::WlCompositor);
    delegate_noop!(ClientState: ignore wl_surface::WlSurface);
    delegate_noop!(ClientState: ignore wl_shm::WlShm);
    delegate_noop!(ClientState: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(ClientState: ignore wayland_client::protocol::wl_buffer::WlBuffer);
    delegate_noop!(ClientState: ignore wl_seat::WlSeat);
    delegate_noop!(ClientState: ignore wl_output::WlOutput);
    delegate_noop!(ClientState: ignore xdg_wm_base::XdgWmBase);

    struct PeerClient {
        conn: Connection,
        queue: EventQueue<ClientState>,
        qh: QueueHandle<ClientState>,
        s: ClientState,
    }

    impl PeerClient {
        fn connect(
            d: &mut Display<State>,
            st: &mut State,
            bind_ftl: bool,
        ) -> Result<Self, Box<dyn Error>> {
            let (srv, cli) = UnixStream::pair()?;
            let _ = st.insert_peer(&mut d.handle(), srv)?;
            let conn = Connection::from_socket(cli)?;
            let queue = conn.new_event_queue();
            let qh = queue.handle();
            conn.display().get_registry(&qh, ());
            let mut c = Self {
                conn,
                queue,
                qh,
                s: ClientState {
                    bind_ftl,
                    ..ClientState::default()
                },
            };
            c.sync(d, st)?;
            c.sync(d, st)?;
            Ok(c)
        }

        fn sync(&mut self, d: &mut Display<State>, st: &mut State) -> Result<(), Box<dyn Error>> {
            let before = self.s.syncs;
            self.conn.display().sync(&self.qh, ());
            self.queue.flush()?;
            step(d, st)?;
            self.queue.dispatch_pending(&mut self.s)?;
            if let Some(guard) = self.queue.prepare_read() {
                guard.read()?;
            }
            self.queue.dispatch_pending(&mut self.s)?;
            if self.s.syncs != before + 1 {
                return Err(io::Error::other("missed sync").into());
            }
            Ok(())
        }

        fn map(
            &mut self,
            d: &mut Display<State>,
            st: &mut State,
            title: &str,
            app_id: &str,
            parent: Option<&xdg_toplevel::XdgToplevel>,
        ) -> Result<
            (
                wl_surface::WlSurface,
                xdg_surface::XdgSurface,
                xdg_toplevel::XdgToplevel,
            ),
            Box<dyn Error>,
        > {
            let surf = self
                .s
                .comp
                .as_ref()
                .ok_or("comp")?
                .create_surface(&self.qh, ());
            let xdg = self
                .s
                .wm_base
                .as_ref()
                .ok_or("wm")?
                .get_xdg_surface(&surf, &self.qh, ());
            let top = xdg.get_toplevel(&self.qh, ());
            top.set_title(title.into());
            top.set_app_id(app_id.into());
            top.set_parent(parent);
            let file = File::from(memfd_create(c"ftl-test", MemfdFlags::CLOEXEC)?);
            file.set_len(16)?;
            file.write_all_at(&[0u8; 16], 0)?;
            let pool =
                self.s
                    .shm
                    .as_ref()
                    .ok_or("shm")?
                    .create_pool(file.as_fd(), 16, &self.qh, ());
            let buf = pool.create_buffer(0, 2, 2, 8, wl_shm::Format::Argb8888, &self.qh, ());
            surf.commit();
            self.sync(d, st)?;
            xdg.ack_configure(*self.s.serials.last().ok_or("serial")?);
            surf.attach(Some(&buf), 0, 0);
            surf.commit();
            self.sync(d, st)?;
            Ok((surf, xdg, top))
        }

        fn by_title(&self, title: &str) -> Option<(ZwlrForeignToplevelHandleV1, Seen)> {
            self.s.handles.iter().find_map(|h| {
                let seen = self.s.seen.get(&h.id())?;
                (seen.title.as_deref() == Some(title)).then(|| (h.clone(), seen.clone()))
            })
        }
    }

    #[test]
    fn lifecycle_meta_states_requests_outputs_lock_and_stop() -> Result<(), Box<dyn Error>> {
        let size = OutputSize::new(800, 600).ok_or("size")?;
        let (mut display, mut state) = setup_with(Core::new(size), None);
        let mut s2 = OutputSpec::new("qtile-1-2".into(), "Headless", size);
        s2.location = (800, 0);
        state.add_output(s2);

        let mut app = PeerClient::connect(&mut display, &mut state, false)?;
        let (surf1, _xdg1, top1) = app.map(&mut display, &mut state, "one", "app.one", None)?;
        let (_surf2, _xdg2, _top2) =
            app.map(&mut display, &mut state, "two", "app.two", Some(&top1))?;

        // Late-binding manager receives full initial snapshots including parent and outputs.
        let mut mgr = PeerClient::connect(&mut display, &mut state, true)?;
        let (h1, e1) = mgr.by_title("one").ok_or("one")?;
        let (h2, e2) = mgr.by_title("two").ok_or("two")?;
        assert_eq!(
            (e1.app_id.as_deref(), e2.app_id.as_deref()),
            (Some("app.one"), Some("app.two"))
        );
        assert!(e1.done >= 1 && e2.done >= 1 && e2.parent == Some(Some(h1.id())));
        assert!(e2.states.contains(&(fh::State::Activated as u32)) && e1.states.is_empty());
        let (out1, out2) = (
            mgr.s.outputs.first().ok_or("out1")?.0,
            mgr.s.outputs.get(1).ok_or("out2")?.0,
        );
        assert!(e1.outputs.is_empty() && e2.outputs == [out1]);

        // Title and app_id updates, including clearing title to empty string.
        top1.set_title("renamed".into());
        top1.set_app_id("app.renamed".into());
        app.sync(&mut display, &mut state)?;
        mgr.sync(&mut display, &mut state)?;
        assert_eq!(
            mgr.by_title("renamed")
                .ok_or("renamed")?
                .1
                .app_id
                .as_deref(),
            Some("app.renamed")
        );
        top1.set_title(String::new());
        app.sync(&mut display, &mut state)?;
        mgr.sync(&mut display, &mut state)?;
        assert_eq!(
            mgr.s.seen.get(&h1.id()).and_then(|e| e.title.as_deref()),
            Some("")
        );
        assert_eq!(state.core.title(WindowId(1)), Some(""));
        top1.set_title("one".into());
        app.sync(&mut display, &mut state)?;
        mgr.sync(&mut display, &mut state)?;

        // Client state requests, ignored set_rectangle, activate, and output enter/leave.
        let mgr_surf = mgr
            .s
            .comp
            .as_ref()
            .ok_or("comp")?
            .create_surface(&mgr.qh, ());
        h1.set_rectangle(&mgr_surf, 0, 0, 10, 10);
        h1.set_maximized();
        h1.set_minimized();
        h1.set_fullscreen(None);
        mgr.sync(&mut display, &mut state)?;
        let st = &mgr.s.seen.get(&h1.id()).ok_or("h1")?.states;
        assert!(
            [
                fh::State::Maximized,
                fh::State::Minimized,
                fh::State::Fullscreen
            ]
            .iter()
            .all(|&f| st.contains(&(f as u32)))
        );
        h1.unset_maximized();
        h1.unset_minimized();
        h1.unset_fullscreen();
        h1.activate(mgr.s.seat.as_ref().ok_or("seat")?);
        mgr.sync(&mut display, &mut state)?;
        let s1 = mgr.s.seen.get(&h1.id()).ok_or("h1")?;
        let s2 = mgr.s.seen.get(&h2.id()).ok_or("h2")?;
        assert_eq!(s1.states, [fh::State::Activated as u32]);
        assert_eq!(s1.outputs, [out1]);
        assert!(s2.states.is_empty() && s2.outputs.is_empty());

        let p2 = Placement {
            x: 800,
            y: 0,
            border: 0,
            size,
        };
        crate::xdg::apply(&mut state, &[Effect::Place(WindowId(1), p2)]);
        state.sync_surface_outputs();
        mgr.sync(&mut display, &mut state)?;
        assert_eq!(mgr.s.seen.get(&h1.id()).ok_or("h1")?.outputs, [out2]);

        // Close while unlocked sends xdg_toplevel.close; Locked and Crashed reject mutations.
        let mut mgr2 = PeerClient::connect(&mut display, &mut state, true)?;
        mgr2.by_title("two").ok_or("m2 two")?.0.close();
        mgr2.sync(&mut display, &mut state)?;
        app.sync(&mut display, &mut state)?;
        assert_eq!(app.s.xdg_closes, 1);
        for lock in [LockState::Locked, LockState::Crashed] {
            let _ = state.core.handle(Event::SessionLock(lock));
            h2.activate(mgr.s.seat.as_ref().ok_or("seat")?);
            h2.set_maximized();
            h2.set_minimized();
            h2.set_fullscreen(None);
            h2.close();
            mgr.sync(&mut display, &mut state)?;
            app.sync(&mut display, &mut state)?;
            assert_eq!(state.core.focus(), Some(WindowId(1)));
            assert_eq!(
                state.core.window_state(WindowId(2)),
                Some(WindowState::default())
            );
            assert_eq!(app.s.xdg_closes, 1);
        }

        // Unmap emits closed and clears child's parent; stop emits finished and halts new events.
        top1.destroy();
        surf1.destroy();
        app.sync(&mut display, &mut state)?;
        mgr.sync(&mut display, &mut state)?;
        assert!(mgr.s.seen.get(&h1.id()).is_some_and(|e| e.closed));
        assert_eq!(
            mgr.s.seen.get(&h2.id()).and_then(|e| e.parent.clone()),
            Some(None)
        );
        mgr2.s.ftl.take().ok_or("ftl2")?.stop();
        mgr2.sync(&mut display, &mut state)?;
        assert!(mgr2.s.finished);
        let before = mgr2.s.handles.len();
        let _w3 = app.map(&mut display, &mut state, "three", "app.three", None)?;
        mgr2.sync(&mut display, &mut state)?;
        mgr.sync(&mut display, &mut state)?;
        assert_eq!(mgr2.s.handles.len(), before);
        assert!(mgr.by_title("three").is_some());
        Ok(())
    }
}
