//! `ext-workspace-v1` (`ext_workspace_manager_v1` v1) protocol handler.
//!
//! Exports one global workspace group covering all outputs, matching
//! `libqtile/backend/wayland/qw/workspace-manager.c`.

use crate::{
    display::{self, State},
    outputs::Outputs,
    xdg,
};
use qtile_core::{Core, Event, GroupId, OutputId};
use qtile_ipc::events::EventKind;
use smithay::{
    output::Output,
    reexports::{
        wayland_protocols::ext::workspace::v1::server::{
            ext_workspace_group_handle_v1::{self as wg, ExtWorkspaceGroupHandleV1 as GroupHandle},
            ext_workspace_handle_v1::{
                self as wh, ExtWorkspaceHandleV1 as WsHandle, State as WsState,
            },
            ext_workspace_manager_v1::{self as wm, ExtWorkspaceManagerV1 as Manager},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
            backend::{ClientId, GlobalId, ObjectId},
            protocol::wl_output::WlOutput,
        },
    },
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    mem,
};

const MAX_PENDING_OPS: usize = 64;
const MAX_WORKSPACE_NAME_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceSnapshot {
    id: String,
    name: String,
    active: bool,
    hidden: bool,
    urgent: bool,
}

impl WorkspaceSnapshot {
    fn flags(&self) -> WsState {
        let mut f = WsState::empty();
        if self.active {
            f |= WsState::Active;
        }
        if self.urgent {
            f |= WsState::Urgent;
        }
        if self.hidden {
            f |= WsState::Hidden;
        }
        f
    }
}

fn snapshot_from_core(core: &Core) -> Vec<WorkspaceSnapshot> {
    core.group_entries()
        .map(|(gid, g)| {
            let urgent = g
                .members
                .iter()
                .any(|&w| core.window_state(w).is_some_and(|s| s.urgent));
            // shortcut: Core Group has no label field yet; use group.label when available.
            let name = g.name.clone();
            WorkspaceSnapshot {
                id: g.name.clone(),
                hidden: name.is_empty(),
                name,
                active: core.is_group_visible(gid),
                urgent,
            }
        })
        .collect()
}

fn find_group_id(core: &Core, name: &str) -> Option<GroupId> {
    core.group_entries()
        .find(|(_, g)| g.name == name)
        .map(|(id, _)| id)
}

enum PendingOp {
    Activate(String),
    Create(String),
    Remove(String),
}

struct ClientManager {
    client_id: ClientId,
    manager: Manager,
    group: Option<GroupHandle>,
    outputs: HashMap<ObjectId, (OutputId, Weak<WlOutput>)>,
    workspaces: BTreeMap<String, (WsHandle, WorkspaceSnapshot)>,
    known: BTreeSet<String>,
    pending: Vec<PendingOp>,
    dirty: bool,
}

pub(crate) struct HandleData {
    mgr: u64,
    ws_id: String,
}

pub(crate) struct WorkspaceManagerState {
    #[allow(dead_code)] // Keeps the ext_workspace_manager_v1 global registered.
    global: GlobalId,
    next_mgr: u64,
    clients: BTreeMap<u64, ClientManager>,
}

impl WorkspaceManagerState {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        Self {
            global: display.create_global::<State, Manager, ()>(1, ()),
            next_mgr: 1,
            clients: BTreeMap::new(),
        }
    }

    pub(crate) fn sync(&mut self, dh: &DisplayHandle, core: &Core) {
        if !self.clients.is_empty() {
            let snaps = snapshot_from_core(core);
            for (&id, mgr) in &mut self.clients {
                sync_client(dh, id, mgr, &snaps);
            }
        }
    }

    pub(crate) fn on_output_bound(&mut self, out: &Output, wl: &WlOutput, outputs: &Outputs) {
        let Some(out_id) = outputs
            .entries()
            .iter()
            .find(|e| e.output == *out)
            .map(|e| e.id)
        else {
            return;
        };
        let Some(cid) = wl.client().map(|c| c.id()) else {
            return;
        };
        for mgr in self.clients.values_mut().filter(|m| m.client_id == cid) {
            if let Some(group) = mgr.group.as_ref().filter(|g| g.is_alive())
                && mgr
                    .outputs
                    .insert(wl.id(), (out_id, wl.downgrade()))
                    .is_none()
            {
                group.output_enter(wl);
                if mgr.manager.is_alive() {
                    mgr.manager.done();
                }
            }
        }
    }

    #[allow(dead_code)] // Hook for output hotplug removal in DRM track.
    pub(crate) fn on_output_removed(&mut self, out_id: OutputId) {
        for mgr in self.clients.values_mut() {
            let leaving: Vec<_> = mgr
                .outputs
                .iter()
                .filter(|(_, (id, _))| *id == out_id)
                .map(|(oid, _)| oid.clone())
                .collect();
            for oid in leaving {
                if let Some((_, weak)) = mgr.outputs.remove(&oid)
                    && let (Ok(wl), Some(group)) =
                        (weak.upgrade(), mgr.group.as_ref().filter(|g| g.is_alive()))
                    && wl.is_alive()
                {
                    group.output_leave(&wl);
                    mgr.dirty = true;
                }
            }
        }
    }

    fn queue_handle(&mut self, data: &HandleData, res: &WsHandle, remove: bool, locked: bool) {
        if locked {
            return;
        }
        let Some(mgr) = self.clients.get_mut(&data.mgr) else {
            return;
        };
        if mgr.pending.len() >= MAX_PENDING_OPS {
            return;
        }
        // Ignore stale handles left in flight after workspace removal or replacement.
        if mgr
            .workspaces
            .get(&data.ws_id)
            .is_some_and(|(h, _)| Resource::id(h) == Resource::id(res))
        {
            mgr.pending.push(if remove {
                PendingOp::Remove(data.ws_id.clone())
            } else {
                PendingOp::Activate(data.ws_id.clone())
            });
        }
    }
}

fn sync_client(
    dh: &DisplayHandle,
    mgr_id: u64,
    mgr: &mut ClientManager,
    snaps: &[WorkspaceSnapshot],
) {
    mgr.outputs
        .retain(|_, (_, w)| w.upgrade().is_ok_and(|o| o.is_alive()));
    mgr.workspaces.retain(|_, (h, _)| h.is_alive());
    let live: BTreeSet<&str> = snaps.iter().map(|s| s.id.as_str()).collect();
    let mut changed = false;

    let removed: Vec<String> = mgr
        .known
        .iter()
        .filter(|id| !live.contains(id.as_str()))
        .cloned()
        .collect();
    for id in removed {
        mgr.known.remove(&id);
        if let Some((h, _)) = mgr.workspaces.remove(&id) {
            // Protocol requires workspace_leave before removed.
            if let Some(group) = mgr.group.as_ref().filter(|g| g.is_alive()) {
                group.workspace_leave(&h);
            }
            if h.is_alive() {
                h.removed();
            }
            changed = true;
        }
    }

    let client = mgr.manager.client();
    for snap in snaps {
        if let Some((h, prev)) = mgr.workspaces.get_mut(&snap.id) {
            if prev.name != snap.name {
                h.name(snap.name.clone());
                changed = true;
            }
            if prev.flags() != snap.flags() {
                h.state(snap.flags());
                changed = true;
            }
            *prev = snap.clone();
            continue;
        }
        if mgr.known.contains(&snap.id) {
            continue;
        }
        let Some(c) = client.as_ref() else { continue };
        let data = HandleData {
            mgr: mgr_id,
            ws_id: snap.id.clone(),
        };
        let Ok(h) = c.create_resource::<WsHandle, _, State>(dh, mgr.manager.version(), data) else {
            continue;
        };
        // Emit manager.workspace before group.workspace_enter so clients resolve handles.
        mgr.manager.workspace(&h);
        h.id(snap.id.clone());
        h.name(snap.name.clone());
        h.state(snap.flags());
        h.capabilities(wh::WorkspaceCapabilities::Activate | wh::WorkspaceCapabilities::Remove);
        if let Some(group) = mgr.group.as_ref().filter(|g| g.is_alive()) {
            group.workspace_enter(&h);
        }
        mgr.known.insert(snap.id.clone());
        mgr.workspaces.insert(snap.id.clone(), (h, snap.clone()));
        changed = true;
    }

    if (changed || mem::take(&mut mgr.dirty)) && mgr.manager.is_alive() {
        mgr.manager.done();
    }
}

fn commit(state: &mut State, mgr_id: u64) {
    let Some(pending) = state
        .proto
        .workspace
        .clients
        .get_mut(&mgr_id)
        .map(|m| mem::take(&mut m.pending))
    else {
        return;
    };
    if pending.is_empty() || state.core.is_locked() {
        return;
    }
    let prev_active = state.core.active_group_id();
    let mut effects = Vec::new();
    for op in pending {
        match op {
            PendingOp::Activate(id) => {
                if let Some(group) = find_group_id(&state.core, &id) {
                    effects.extend(state.core.handle(Event::ToScreen {
                        group,
                        screen: None,
                    }));
                }
            }
            PendingOp::Create(name) => {
                effects.extend(state.core.handle(Event::AddGroup {
                    name,
                    screen_affinity: None,
                }));
            }
            PendingOp::Remove(id) => {
                if let Some(gid) = find_group_id(&state.core, &id) {
                    effects.extend(state.core.handle(Event::RemoveGroup(gid)));
                }
            }
        }
    }
    if !effects.is_empty() {
        xdg::apply(state, &effects);
        state.sync_surface_outputs();
        if state.core.active_group_id() != prev_active
            && let Some(g) = state.core.active_group()
            && let Some(layout) = g.layouts.get(g.layout_index)
        {
            state.emit(
                EventKind::LayoutChange,
                None,
                Some(g.name.clone()),
                Some(display::layout_name(layout).into()),
            );
        }
    }
}

impl GlobalDispatch<Manager, ()> for State {
    fn bind(
        state: &mut Self,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<Manager>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let mgr_id = state.proto.workspace.next_mgr;
        state.proto.workspace.next_mgr = mgr_id.saturating_add(1);
        let manager = data_init.init(resource, mgr_id);
        let Ok(group) =
            client.create_resource::<GroupHandle, _, State>(dh, manager.version(), mgr_id)
        else {
            return;
        };
        manager.workspace_group(&group);
        group.capabilities(wg::GroupCapabilities::CreateWorkspace);
        let mut outputs = HashMap::new();
        for e in state.outputs.entries() {
            for wl in e.output.client_outputs(client) {
                if outputs.insert(wl.id(), (e.id, wl.downgrade())).is_none() {
                    group.output_enter(&wl);
                }
            }
        }
        let mut mgr = ClientManager {
            client_id: client.id(),
            manager,
            group: Some(group),
            outputs,
            workspaces: BTreeMap::new(),
            known: BTreeSet::new(),
            pending: Vec::new(),
            dirty: true,
        };
        let snaps = snapshot_from_core(&state.core);
        sync_client(dh, mgr_id, &mut mgr, &snaps);
        state.proto.workspace.clients.insert(mgr_id, mgr);
    }
}

impl Dispatch<Manager, u64> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        res: &Manager,
        req: wm::Request,
        &mgr_id: &u64,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match req {
            wm::Request::Commit => commit(state, mgr_id),
            wm::Request::Stop => {
                if state.proto.workspace.clients.remove(&mgr_id).is_some() && res.is_alive() {
                    res.finished();
                }
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, _: &Manager, &mgr_id: &u64) {
        state.proto.workspace.clients.remove(&mgr_id);
    }
}

impl Dispatch<GroupHandle, u64> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        res: &GroupHandle,
        req: wg::Request,
        &mgr_id: &u64,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let wg::Request::CreateWorkspace { workspace } = req
            && !state.core.is_locked()
            && workspace.len() <= MAX_WORKSPACE_NAME_BYTES
            && let Some(mgr) = state.proto.workspace.clients.get_mut(&mgr_id)
            && mgr.pending.len() < MAX_PENDING_OPS
            && mgr.group.as_ref().is_some_and(|g| g.id() == res.id())
        {
            mgr.pending.push(PendingOp::Create(workspace));
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, res: &GroupHandle, &mgr_id: &u64) {
        if let Some(mgr) = state.proto.workspace.clients.get_mut(&mgr_id)
            && mgr.group.as_ref().is_some_and(|g| g.id() == res.id())
        {
            mgr.group = None;
        }
    }
}

impl Dispatch<WsHandle, HandleData> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        res: &WsHandle,
        req: wh::Request,
        data: &HandleData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let locked = state.core.is_locked();
        match req {
            wh::Request::Activate => state.proto.workspace.queue_handle(data, res, false, locked),
            wh::Request::Remove => state.proto.workspace.queue_handle(data, res, true, locked),
            // Deactivate and assign are intentionally ignored for a single global group.
            wh::Request::Deactivate | wh::Request::Assign { .. } | wh::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, res: &WsHandle, data: &HandleData) {
        if let Some(mgr) = state.proto.workspace.clients.get_mut(&data.mgr)
            && mgr
                .workspaces
                .get(&data.ws_id)
                .is_some_and(|(h, _)| Resource::id(h) == Resource::id(res))
        {
            mgr.workspaces.remove(&data.ws_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{display::step, outputs::OutputSpec};
    use qtile_core::{Effect, LockState, OutputSize, WindowId, WindowState, layout::Layout};
    use smithay::reexports::{
        wayland_protocols::ext::workspace::v1::client::{
            ext_workspace_group_handle_v1 as cg, ext_workspace_handle_v1 as cw,
            ext_workspace_manager_v1 as cm,
        },
        wayland_server::Display,
    };
    use std::{error::Error, os::unix::net::UnixStream};
    use wayland_client::{
        Connection, Dispatch as CDispatch, EventQueue, Proxy, QueueHandle, WEnum,
        event_created_child,
        protocol::{wl_output, wl_registry},
    };

    #[derive(Default)]
    struct WsView {
        oid: u32,
        handle: Option<cw::ExtWorkspaceHandleV1>,
        id: String,
        name: String,
        state: u32,
        caps: u32,
        removed: bool,
    }

    #[derive(Default)]
    struct ClientWs {
        mgr: Option<cm::ExtWorkspaceManagerV1>,
        mgr_ver: u32,
        bind_outputs: bool,
        outputs: Vec<(u32, wl_output::WlOutput)>,
        group: Option<cg::ExtWorkspaceGroupHandleV1>,
        group_caps: u32,
        group_count: usize,
        entered_outputs: Vec<u32>,
        events: Vec<String>,
        workspaces: Vec<WsView>,
        done: usize,
        finished: bool,
    }

    impl ClientWs {
        fn ws(&self, id: &str) -> Option<&WsView> {
            self.workspaces.iter().find(|w| w.id == id && !w.removed)
        }
        fn out_name(&self, obj: &wl_output::WlOutput) -> u32 {
            self.outputs
                .iter()
                .find(|(_, o)| o == obj)
                .map_or(0, |(n, _)| *n)
        }
        fn pos(&self, key: String) -> Option<usize> {
            self.events.iter().position(|e| e == &key)
        }
        fn handle(&self, id: &str) -> Result<cw::ExtWorkspaceHandleV1, Box<dyn Error>> {
            Ok(self.ws(id).ok_or(id)?.handle.as_ref().ok_or("h")?.clone())
        }
    }

    impl CDispatch<wl_registry::WlRegistry, ()> for ClientWs {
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
                if interface == "ext_workspace_manager_v1" {
                    s.mgr_ver = version;
                    s.mgr = Some(reg.bind(name, version.min(1), qh, ()));
                } else if interface == "wl_output" && s.bind_outputs {
                    s.outputs
                        .push((name, reg.bind(name, version.min(4), qh, ())));
                }
            }
        }
    }

    impl CDispatch<wl_output::WlOutput, ()> for ClientWs {
        fn event(
            _: &mut Self,
            _: &wl_output::WlOutput,
            _: wl_output::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl CDispatch<cm::ExtWorkspaceManagerV1, ()> for ClientWs {
        fn event(
            s: &mut Self,
            _: &cm::ExtWorkspaceManagerV1,
            ev: cm::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match ev {
                cm::Event::WorkspaceGroup { workspace_group } => {
                    s.group_count += 1;
                    s.group = Some(workspace_group);
                }
                cm::Event::Workspace { workspace } => {
                    let oid = workspace.id().protocol_id();
                    s.events.push(format!("ws:{oid}"));
                    s.workspaces.push(WsView {
                        oid,
                        handle: Some(workspace),
                        ..WsView::default()
                    });
                }
                cm::Event::Done => s.done += 1,
                cm::Event::Finished => s.finished = true,
                _ => {}
            }
        }
        event_created_child!(ClientWs, cm::ExtWorkspaceManagerV1, [
            cm::EVT_WORKSPACE_GROUP_OPCODE => (cg::ExtWorkspaceGroupHandleV1, ()),
            cm::EVT_WORKSPACE_OPCODE => (cw::ExtWorkspaceHandleV1, ()),
        ]);
    }

    impl CDispatch<cg::ExtWorkspaceGroupHandleV1, ()> for ClientWs {
        fn event(
            s: &mut Self,
            _: &cg::ExtWorkspaceGroupHandleV1,
            ev: cg::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match ev {
                cg::Event::Capabilities {
                    capabilities: WEnum::Value(c),
                } => s.group_caps = c.bits(),
                cg::Event::OutputEnter { output } => s.entered_outputs.push(s.out_name(&output)),
                cg::Event::OutputLeave { output } => {
                    let name = s.out_name(&output);
                    s.entered_outputs.retain(|&n| n != name);
                }
                cg::Event::WorkspaceEnter { workspace } => s
                    .events
                    .push(format!("enter:{}", workspace.id().protocol_id())),
                cg::Event::WorkspaceLeave { workspace } => s
                    .events
                    .push(format!("leave:{}", workspace.id().protocol_id())),
                _ => {}
            }
        }
    }

    impl CDispatch<cw::ExtWorkspaceHandleV1, ()> for ClientWs {
        fn event(
            s: &mut Self,
            h: &cw::ExtWorkspaceHandleV1,
            ev: cw::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            let oid = h.id().protocol_id();
            let Some(ws) = s.workspaces.iter_mut().find(|w| w.oid == oid) else {
                return;
            };
            match ev {
                cw::Event::Id { id } => ws.id = id,
                cw::Event::Name { name } => ws.name = name,
                cw::Event::State {
                    state: WEnum::Value(st),
                } => ws.state = st.bits(),
                cw::Event::Capabilities {
                    capabilities: WEnum::Value(c),
                } => ws.caps = c.bits(),
                cw::Event::Removed => {
                    ws.removed = true;
                    s.events.push(format!("removed:{oid}"));
                }
                _ => {}
            }
        }
    }

    struct Client {
        _sock: UnixStream,
        queue: EventQueue<ClientWs>,
        data: ClientWs,
    }

    impl Client {
        fn connect(
            d: &mut Display<State>,
            st: &mut State,
            bind_outputs: bool,
        ) -> Result<Self, Box<dyn Error>> {
            let (sfd, cfd) = UnixStream::pair()?;
            let _sock = cfd.try_clone()?;
            let _peer = st.insert_peer(&mut d.handle(), sfd)?;
            let conn = Connection::from_socket(cfd)?;
            let queue = conn.new_event_queue::<ClientWs>();
            conn.display().get_registry(&queue.handle(), ());
            let mut c = Self {
                _sock,
                queue,
                data: ClientWs {
                    bind_outputs,
                    ..ClientWs::default()
                },
            };
            c.sync(d, st)?;
            c.sync(d, st)?;
            Ok(c)
        }
        fn sync(&mut self, d: &mut Display<State>, st: &mut State) -> Result<(), Box<dyn Error>> {
            self.queue.flush()?;
            step(d, st)?;
            self.read_events()
        }
        fn read_events(&mut self) -> Result<(), Box<dyn Error>> {
            self.queue.dispatch_pending(&mut self.data)?;
            if let Some(g) = self.queue.prepare_read() {
                let _ = g.read();
            }
            self.queue.dispatch_pending(&mut self.data)?;
            Ok(())
        }
    }

    #[test]
    fn workspace_protocol_lifecycle() -> Result<(), Box<dyn Error>> {
        let s1 = OutputSize::new(800, 600).ok_or("s1")?;
        let s2 = OutputSize::new(1024, 768).ok_or("s2")?;
        let specs = ["a", "b", "c", "d"]
            .into_iter()
            .map(|n| (n.to_owned(), vec![Layout::max(true, 0, [0; 4])], 0));
        let mut d = Display::<State>::new()?;
        let mut st = State::new_with_outputs(
            &d.handle(),
            "qtile-1".into(),
            &[s1, s2],
            Core::with_groups(s1, specs).ok_or("groups")?,
            None,
        )?;
        let mut c = Client::connect(&mut d, &mut st, true)?;
        assert_eq!(
            (
                c.data.mgr_ver,
                c.data.group_count,
                c.data.entered_outputs.len()
            ),
            (1, 1, 2)
        );
        assert_eq!(
            c.data.group_caps,
            u32::from(wg::GroupCapabilities::CreateWorkspace)
        );
        assert!(c.data.done >= 1);

        let a = c.data.ws("a").ok_or("a")?;
        let caps =
            u32::from(wh::WorkspaceCapabilities::Activate | wh::WorkspaceCapabilities::Remove);
        assert_eq!((a.caps, a.state), (caps, u32::from(WsState::Active)));
        assert_eq!(c.data.ws("b").ok_or("b")?.state, u32::from(WsState::Active));
        assert_eq!(c.data.ws("c").ok_or("c")?.state, 0);
        let a_oid = a.oid;
        assert!(c.data.pos(format!("ws:{a_oid}")) < c.data.pos(format!("enter:{a_oid}")));

        // Urgent flag updates workspace state.
        let _ = st.core.handle(Event::Map("u".into()));
        let urgent = WindowState {
            urgent: true,
            ..WindowState::default()
        };
        assert!(
            st.core
                .handle(Event::SetWindowState {
                    window: WindowId(1),
                    state: urgent
                })
                .contains(&Effect::SyncWorkspaces)
        );
        st.sync_workspaces();
        c.sync(&mut d, &mut st)?;
        assert_eq!(
            c.data.ws("a").ok_or("a")?.state,
            u32::from(WsState::Active | WsState::Urgent)
        );

        // Batched commit: create, remove, activate; ignore deactivate and assign.
        let grp = c.data.group.as_ref().ok_or("grp")?.clone();
        let mgr = c.data.mgr.as_ref().ok_or("mgr")?.clone();
        let (bh, ch, dh) = (
            c.data.handle("b")?,
            c.data.handle("c")?,
            c.data.handle("d")?,
        );
        bh.deactivate();
        bh.assign(&grp);
        grp.create_workspace("x".into());
        dh.remove();
        ch.activate();
        mgr.commit();
        c.sync(&mut d, &mut st)?;
        assert!(c.data.ws("x").is_some() && c.data.ws("d").is_none());
        assert_eq!(
            (
                c.data.ws("c").ok_or("c")?.state,
                c.data.ws("b").ok_or("b")?.state
            ),
            (1, 1)
        );
        let doid = dh.id().protocol_id();
        assert!(c.data.pos(format!("leave:{doid}")) < c.data.pos(format!("removed:{doid}")));
        assert!(st.events.iter().any(|e| {
            e.kind == EventKind::LayoutChange
                && e.group.as_deref() == Some("c")
                && e.layout.as_deref() == Some("max")
        }));

        // Stale removed handle is ignored even after a group with the same name returns.
        grp.create_workspace("d".into());
        mgr.commit();
        c.sync(&mut d, &mut st)?;
        dh.activate();
        mgr.commit();
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.data.ws("d").ok_or("d")?.state, 0);

        // Bounds: reject names > 128 bytes and cap pending batch at 64 entries.
        grp.create_workspace("n".repeat(MAX_WORKSPACE_NAME_BYTES + 1));
        for i in 0..MAX_PENDING_OPS {
            grp.create_workspace(format!("cap{i}"));
        }
        grp.create_workspace("overflow".into());
        c.sync(&mut d, &mut st)?;
        assert_eq!(
            st.proto
                .workspace
                .clients
                .values()
                .next()
                .ok_or("mgr")?
                .pending
                .len(),
            MAX_PENDING_OPS
        );
        mgr.commit();
        c.sync(&mut d, &mut st)?;
        assert!(c.data.ws("cap0").is_some() && c.data.ws("overflow").is_none());
        assert!(
            c.data
                .ws(&"n".repeat(MAX_WORKSPACE_NAME_BYTES + 1))
                .is_none()
        );

        // Output removal sends output_leave and updates active state.
        let out2 = st.outputs.entries().get(1).ok_or("out2")?.id;
        assert!(st.remove_output(out2));
        c.sync(&mut d, &mut st)?;
        assert_eq!(
            (
                c.data.entered_outputs.len(),
                c.data.ws("b").ok_or("b")?.state
            ),
            (1, 0)
        );

        // Locked drops requests at arrival so post-unlock commit has no effect; Crashed blocks too.
        st.core.handle(Event::SessionLock(LockState::Locked));
        grp.create_workspace("blocked".into());
        c.data.handle("a")?.activate();
        c.data.handle("x")?.remove();
        c.sync(&mut d, &mut st)?;
        assert!(
            st.proto
                .workspace
                .clients
                .values()
                .next()
                .ok_or("mgr")?
                .pending
                .is_empty()
        );
        st.core.handle(Event::SessionLock(LockState::Unlocked));
        mgr.commit();
        c.sync(&mut d, &mut st)?;
        assert!(c.data.ws("blocked").is_none() && c.data.ws("x").is_some());
        assert_eq!(c.data.ws("c").ok_or("c")?.state, 1);

        st.core.handle(Event::SessionLock(LockState::Crashed));
        grp.create_workspace("blocked".into());
        c.data.handle("a")?.activate();
        c.data.handle("x")?.remove();
        mgr.commit();
        c.sync(&mut d, &mut st)?;
        assert!(c.data.ws("blocked").is_none() && c.data.ws("x").is_some());
        assert_eq!(c.data.ws("c").ok_or("c")?.state, 1);

        // Snapshot diffing sends empty-label hidden state and name changes.
        for (name, hidden, state) in [
            ("", true, u32::from(WsState::Hidden)),
            ("renamed", false, 0),
        ] {
            let snap = [WorkspaceSnapshot {
                id: "a".into(),
                name: name.into(),
                active: false,
                hidden,
                urgent: false,
            }];
            for (&id, m) in &mut st.proto.workspace.clients {
                sync_client(&d.handle(), id, m, &snap);
            }
            d.flush_clients()?;
            c.read_events()?;
            let wa = c.data.ws("a").ok_or("a")?;
            assert_eq!((wa.name.as_str(), wa.state), (name, state));
        }

        // Hotplug add + late wl_output bind sends output_enter; stop and drop clean up.
        let mut s3 = OutputSpec::new("qtile-1-3".into(), "Headless", s1);
        s3.location = (800, 0);
        let _out3 = st.add_output(s3);
        c.sync(&mut d, &mut st)?;
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.data.entered_outputs.len(), 2);
        let c2 = Client::connect(&mut d, &mut st, false)?;
        assert_eq!(st.proto.workspace.clients.len(), 2);
        mgr.stop();
        c.sync(&mut d, &mut st)?;
        assert!(c.data.finished && st.proto.workspace.clients.len() == 1);
        drop(c2);
        step(&mut d, &mut st)?;
        assert!(st.proto.workspace.clients.is_empty());
        Ok(())
    }
}
