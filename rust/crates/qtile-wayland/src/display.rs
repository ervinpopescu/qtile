//! Shared Wayland display, core terminal globals and headless event loop.
use crate::{
    cursor::CursorState,
    driver::Driver,
    headless::Headless,
    input, ipc,
    outputs::{self, Outputs},
    proto::Protocols,
    reload::{self, DiagLogger, ReloadResult, ReloadWorker},
    seat, shm,
    spawn::{ChildEnv, Spawner},
    windows::Windows,
    xdg,
};
use calloop::{
    EventLoop, Interest, LoopHandle, Mode, PostAction,
    generic::Generic,
    signals::{Signal, Signals},
};
use qtile_config::{GeneralConfig, IdleTimerConfig, InputConfig, WaylandConfig};
use qtile_core::{
    Core, Effect, Event, GroupId, OutputSize,
    command::{CommandError, ObjectKind, Target},
    keys::{KeyAction, KeyMatcher},
    layout::Layout,
};
use qtile_ipc::events::EventKind;
use rustix::fs::{FlockOperation, flock};
use serde_json::{Map, Value};
use smithay::{
    backend::{
        input::InputEvent,
        renderer::utils::{RendererSurfaceStateUserData, on_commit_buffer_handler},
        winit::WinitInput,
    },
    delegate_output,
    reexports::wayland_server::{
        Client, DataInit, Dispatch, Display, DisplayHandle, Resource,
        backend::{ClientData, ClientId, DisconnectReason},
        delegate_dispatch, delegate_global_dispatch,
        protocol::{
            wl_callback::WlCallback,
            wl_compositor::WlCompositor,
            wl_region::WlRegion,
            wl_subcompositor::WlSubcompositor,
            wl_subsurface::{self, WlSubsurface},
            wl_surface::{self, WlSurface},
        },
    },
    wayland::{
        alpha_modifier::AlphaModifierSurfaceCachedState,
        compositor::{
            BufferAssignment, Cacheable, CompositorClientState, CompositorHandler, CompositorState,
            Damage, RegionUserData, SubsurfaceUserData, SurfaceAttributes, SurfaceData,
            SurfaceUserData, get_children, is_sync_subsurface, with_states,
        },
        output::OutputHandler,
        presentation::{PresentationFeedbackCachedState, PresentationFeedbackCallback},
        shell::xdg::XdgShellState,
        shm::ShmState,
        viewporter::ViewportCachedState,
    },
};
use std::{
    collections::BTreeMap,
    env,
    error::Error,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    mem,
    os::fd::{AsFd, BorrowedFd},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        net::{SocketAddr, UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

type DeadClients = Arc<Mutex<Vec<ClientId>>>;

pub(crate) fn layout_name(layout: &Layout) -> &'static str {
    match layout {
        Layout::Max(_) => "max",
        Layout::Columns(_) => "columns",
    }
}

struct ReloadState {
    path: PathBuf,
    worker: ReloadWorker,
}

pub(crate) enum PendingInput {
    Seat(seat::SeatEvent),
    Winit(InputEvent<WinitInput>),
}

#[derive(Default)]
pub(crate) struct LoopState {
    pub(crate) stop: bool,
    pub(crate) tick: bool,
    pub(crate) anim_tick: bool,
    pub(crate) reload: bool,
    pub(crate) redraw: bool,
    pub(crate) resize: Option<(i32, i32)>,
    pub(crate) input: Vec<PendingInput>,
    #[cfg(feature = "test-input")]
    pub(crate) input_error: Option<String>,
}

pub(crate) struct State {
    pub(crate) display: DisplayHandle,
    display_name: String,
    pub(crate) driver: Driver,
    compositor: CompositorState,
    pub(crate) shm: ShmState,
    pub(crate) seat: seat::SeatGlobals,
    pub(crate) xdg: XdgShellState,
    pub(crate) proto: Protocols,
    #[cfg(feature = "xwayland")]
    pub(crate) xwayland: crate::xwayland::XwaylandState,
    pub(crate) cursor: CursorState,
    pub(crate) core: Core,
    pub(crate) idle: crate::proto::idle::Idle,
    pub(crate) windows: Windows,
    pub(crate) events: Vec<ipc::LiveEvent>,
    pub(crate) spawner: Spawner,
    reload: Option<ReloadState>,
    diag_log: Arc<DiagLogger>,
    pub(crate) outputs: Outputs,
    pub(crate) loop_state: LoopState,
    pub(crate) dirty: bool,
    pub(crate) headless: Option<Headless>,
    dead_clients: DeadClients,
    pub(crate) log: Option<Box<dyn Write>>,
}

impl State {
    #[cfg(test)]
    pub(crate) fn new(
        display: &DisplayHandle,
        name: String,
        size: OutputSize,
        core: Core,
        log: Option<Box<dyn Write>>,
    ) -> Result<Self, Box<dyn Error>> {
        Self::new_with_outputs(display, name, &[size], core, log)
    }

    pub(crate) fn new_with_outputs(
        display: &DisplayHandle,
        name: String,
        sizes: &[OutputSize],
        core: Core,
        log: Option<Box<dyn Write>>,
    ) -> Result<Self, Box<dyn Error>> {
        let specs = outputs::layout_headless_specs(&name, sizes);
        Self::with_outputs(
            display,
            name,
            Driver::headless(),
            specs,
            core,
            shm::init(display)?,
            log,
        )
    }

    pub(crate) fn new_nested(
        display: &DisplayHandle,
        name: String,
        size: OutputSize,
        core: Core,
        shm: ShmState,
        log: Option<Box<dyn Write>>,
    ) -> Result<Self, Box<dyn Error>> {
        let specs = vec![outputs::OutputSpec::new(name.clone(), "Nested", size)];
        Self::with_outputs(display, name, Driver::Nested, specs, core, shm, log)
    }

    #[cfg(feature = "drm")]
    pub(crate) fn new_drm(
        display: &DisplayHandle,
        name: String,
        session: crate::drm::session::DrmSession,
        core: Core,
        log: Option<Box<dyn Write>>,
    ) -> Result<Self, Box<dyn Error>> {
        Self::with_outputs(
            display,
            name,
            Driver::Drm(Box::new(crate::drm::device::DrmDriver::new(session))),
            Vec::new(),
            core,
            shm::init(display)?,
            log,
        )
    }

    fn with_outputs(
        display: &DisplayHandle,
        display_name: String,
        driver: Driver,
        specs: Vec<outputs::OutputSpec>,
        core: Core,
        shm: ShmState,
        log: Option<Box<dyn Write>>,
    ) -> Result<Self, Box<dyn Error>> {
        let mut outputs = Outputs::new();
        for spec in specs {
            outputs.add(display, spec);
        }
        let mut state = Self {
            display: display.clone(),
            display_name: display_name.clone(),
            driver,
            compositor: CompositorState::new_v6::<Self>(display),
            shm,
            seat: seat::SeatGlobals::new(display)?,
            xdg: XdgShellState::new_with_capabilities::<Self>(display, []),
            proto: Protocols::new(display),
            #[cfg(feature = "xwayland")]
            xwayland: crate::xwayland::XwaylandState::new(display),
            cursor: CursorState::from_config(&WaylandConfig::default()),
            core,
            idle: Default::default(),
            windows: Windows::default(),
            events: Vec::new(),
            spawner: Spawner::new(ChildEnv {
                wayland_display: display_name,
                xdg_cache_home: None,
                xdg_runtime_dir: None,
            }),
            reload: None,
            diag_log: Arc::default(),
            outputs,
            loop_state: LoopState::default(),
            dirty: true,
            headless: None,
            dead_clients: Arc::default(),
            log,
        };
        state.core.set_capabilities(state.driver.capabilities());
        state.sync_outputs();
        Ok(state)
    }

    pub(crate) fn present_headless(&mut self) -> Result<bool, Box<dyn Error>> {
        let Some(mut backend) = self.headless.take() else {
            return Ok(false);
        };
        let res = backend.present(self);
        self.headless = Some(backend);
        res
    }

    fn schedule_headless(&mut self, handle: &LoopHandle<'_, Self>) -> Result<bool, calloop::Error> {
        let Some(mut backend) = self.headless.take() else {
            return Ok(false);
        };
        let res = backend.schedule(handle, self.dirty, |state| state.loop_state.tick = true);
        if res.is_ok()
            && !self.dirty
            && let Some(delay) = self.seat.seat.get_pointer().and_then(|p| {
                self.cursor
                    .next_frame_delay(p.current_location(), &self.outputs)
            })
        {
            let anim =
                backend.schedule_after(handle, delay, |state| state.loop_state.anim_tick = true);
            self.headless = Some(backend);
            return anim;
        }
        self.headless = Some(backend);
        res
    }

    fn on_headless_tick(&mut self) -> Result<bool, Box<dyn Error>> {
        let Some(mut backend) = self.headless.take() else {
            return Ok(false);
        };
        let res = backend.on_tick(self);
        self.headless = Some(backend);
        res
    }

    fn on_headless_anim_tick(&mut self) -> Result<bool, Box<dyn Error>> {
        let Some(mut backend) = self.headless.take() else {
            return Ok(false);
        };
        let res = backend.on_anim_tick(self);
        self.headless = Some(backend);
        res
    }

    pub(crate) fn display_name(&self) -> &str {
        &self.display_name
    }

    pub(crate) fn sync_outputs(&mut self) {
        if !self.driver.session_active() {
            return;
        }
        let mut infos = self.outputs.infos();
        self.driver.apply_output_meta(&mut infos);
        let effects = self.core.handle(Event::SyncOutputs(infos));
        xdg::apply(self, &effects);
        self.sync_surface_outputs();
        self.sync_workspaces();
        crate::proto::session_lock::on_outputs_changed(self);
        input::apply_effects(self, &effects);
        crate::proto::pointer_constraints::sync_active(self);
        crate::proto::layer_shell::on_outputs_changed(self);
        crate::proto::output_management::sync(self);
        if !self.outputs.entries().iter().any(|e| e.is_enabled()) {
            crate::proto::surface_ext::discard_unpresented(self);
        }
        self.dirty = true;
    }

    pub(crate) fn sync_workspaces(&mut self) {
        self.proto.workspace.sync(&self.display, &self.core);
    }

    pub(crate) fn sync_surface_outputs(&mut self) {
        let visible: Vec<_> = self
            .windows
            .visible_top_down()
            .map(|w| (w.surface.id(), w.placement))
            .collect();
        for toplevel in self.xdg.toplevel_surfaces() {
            let surface = toplevel.wl_surface();
            let placement = visible
                .iter()
                .find(|(id, _)| *id == surface.id())
                .map(|(_, p)| *p);
            self.outputs.sync_surface_tree(surface, placement);
            for (popup, rel) in smithay::desktop::PopupManager::popups_for_surface(surface) {
                let geo = popup.geometry();
                let pop_place = placement.map(|p| {
                    let loc = crate::proto::popup::popup_origin(p, rel, geo.loc);
                    let size = OutputSize::new(geo.size.w, geo.size.h);
                    match (loc, size) {
                        (Some((x, y)), Some(size)) => qtile_core::layout::Placement {
                            x,
                            y,
                            border: 0,
                            size,
                        },
                        _ => p,
                    }
                });
                self.outputs
                    .sync_surface_tree(popup.wl_surface(), pop_place);
            }
        }
        #[cfg(feature = "xwayland")]
        for (surface, placement) in self.xwayland.windows.mapped_surfaces() {
            self.outputs.sync_surface_tree(surface, placement);
        }
        crate::proto::layer_shell::sync_preferred_state(self);
        let pointer = self.seat.seat.get_pointer().zip(OutputSize::new(1, 1));
        let pointer = pointer.map(|(p, size)| {
            let pos = p.current_location().to_i32_floor::<i32>();
            qtile_core::layout::Placement {
                x: pos.x,
                y: pos.y,
                border: 0,
                size,
            }
        });
        let drag_icon = self.proto.selection.drag_icon(false);
        for surface in self.cursor.live_surface().into_iter().chain(drag_icon) {
            self.outputs.sync_surface_tree(surface, pointer);
        }
        crate::proto::foreign_toplevel::sync_outputs(self);
    }

    #[cfg(test)]
    pub(crate) fn add_output(&mut self, spec: outputs::OutputSpec) -> qtile_core::OutputId {
        let id = self.outputs.add(&self.display, spec);
        self.sync_outputs();
        id
    }

    #[cfg(test)]
    pub(crate) fn remove_output(&mut self, id: qtile_core::OutputId) -> bool {
        let Some(removed) = self.outputs.remove(&self.display, id) else {
            return false;
        };
        self.proto.workspace.on_output_removed(id);
        for toplevel in self.xdg.toplevel_surfaces() {
            smithay::wayland::compositor::with_surface_tree_downward(
                toplevel.wl_surface(),
                (),
                |_, _, &()| smithay::wayland::compositor::TraversalAction::DoChildren(()),
                |surface, _, &()| removed.leave(surface),
                |_, _, &()| true,
            );
        }
        self.proto.on_output_removed(id);
        crate::proto::layer_shell::on_output_removed(self, id, &removed);
        self.sync_outputs();
        true
    }

    pub(crate) fn emit(
        &mut self,
        kind: EventKind,
        window_id: Option<u64>,
        group: Option<String>,
        layout: Option<String>,
    ) {
        self.events.push(ipc::LiveEvent {
            kind,
            window_id,
            group,
            layout,
        });
    }

    /// Run one command on `Core`, apply its effects, and emit resulting layout changes.
    ///
    /// Returns the command value and whether it requested an off-loop config reload.
    pub(crate) fn dispatch_command(
        &mut self,
        target: &Target,
        name: &str,
        args: &[Value],
        kwargs: &Map<String, Value>,
        lifted: bool,
    ) -> Result<(Value, bool), CommandError> {
        if matches!(target, Target::Core) {
            if let Some(res) = ipc::dispatch_core(self, name, args, kwargs, lifted) {
                return res.map(|v| (v, false));
            }
            match name {
                "get_cursor_shape_v1" | "hide_cursor" | "unhide_cursor" => {
                    self.core.check_locked(ObjectKind::Core, name)?;
                    if !args.is_empty() {
                        return Err(CommandError::exception(format!(
                            "{name} takes at most 0 positional arguments"
                        )));
                    }
                    if let Some((k, _)) = kwargs.iter().next() {
                        return Err(CommandError::exception(format!(
                            "unexpected keyword argument: {k}"
                        )));
                    }
                    let value = match name {
                        "get_cursor_shape_v1" => Value::String(self.cursor.shape_name().to_owned()),
                        "hide_cursor" => {
                            self.dirty |= self.cursor.set_hidden(true);
                            Value::Null
                        }
                        _ => {
                            self.dirty |= self.cursor.set_hidden(false);
                            Value::Null
                        }
                    };
                    return Ok((value, false));
                }
                "commands" => {
                    let mut output = self.core.dispatch(target, name, args, kwargs, lifted)?;
                    if let Value::Array(ref mut names) = output.value {
                        for extra in [
                            "get_cursor_shape_v1",
                            "get_inputs",
                            "hide_cursor",
                            "set_keymap",
                            "unhide_cursor",
                        ] {
                            if !names.iter().any(|v| v.as_str() == Some(extra)) {
                                names.push(Value::String(extra.to_owned()));
                            }
                        }
                        names.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                    }
                    return Ok((output.value, false));
                }
                _ => {}
            }
        }
        let read_only = matches!(
            name,
            "status" | "windows" | "get_groups" | "get_screens" | "info" | "commands" | "items"
        );
        let before = (!read_only).then(|| {
            let layouts: Vec<(GroupId, usize)> = self
                .core
                .group_entries()
                .map(|(id, g)| (id, g.layout_index))
                .collect();
            (self.core.active_group_id(), layouts)
        });
        let output = self.core.dispatch(target, name, args, kwargs, lifted)?;
        let reload = output.effects.contains(&Effect::ReloadConfig);
        let mut value = output.value;
        if !output.effects.is_empty() {
            xdg::apply(self, &output.effects);
            self.sync_surface_outputs();
            if output.effects.contains(&Effect::SyncWorkspaces) {
                self.sync_workspaces();
            }
            input::apply_effects(self, &output.effects);
            crate::proto::pointer_constraints::sync_active(self);
            for effect in &output.effects {
                if let Effect::ChangeVt(vt) = *effect
                    && let Err(err) = self.driver.change_vt(vt)
                {
                    eprintln!("qtile: could not change VT to {vt}: {err}");
                    value = Value::Bool(false);
                }
            }
        }
        if let Some((prev_active, prev_layouts)) = before {
            let active = self.core.active_group_id();
            let switched = active != prev_active;
            // Both group_entries passes are sorted by GroupId, so diff in lockstep in O(N).
            let mut prev = prev_layouts.into_iter().peekable();
            let mut changed = Vec::new();
            for (id, g) in self.core.group_entries() {
                while prev.next_if(|&(pid, _)| pid < id).is_some() {}
                // Skip no-op 0 -> 0 cycles on single-layout groups (unlike baseline use_layout).
                let idx_changed = prev
                    .next_if(|&(pid, _)| pid == id)
                    .is_some_and(|(_, idx)| idx != g.layout_index);
                if !(idx_changed || (switched && active == Some(id))) {
                    continue;
                }
                if let Some(layout) = g.layouts.get(g.layout_index) {
                    changed.push((g.name.clone(), layout_name(layout)));
                }
            }
            for (group, layout) in changed {
                self.emit(
                    EventKind::LayoutChange,
                    None,
                    Some(group),
                    Some(layout.into()),
                );
            }
        }
        Ok((value, reload))
    }

    pub(crate) fn configure_input(&mut self, keys: KeyMatcher<KeyAction>, child_env: ChildEnv) {
        self.seat.keys = keys;
        let display = self.spawner.display().map(str::to_owned);
        self.spawner = Spawner::new(child_env);
        self.spawner.set_display(display);
    }

    pub(crate) fn attach_reload<D: 'static>(
        &mut self,
        handle: &LoopHandle<'_, D>,
        path: PathBuf,
        mut on_ready: impl FnMut(&mut D) + 'static,
    ) -> Result<(), Box<dyn Error>> {
        let (worker, source) = ReloadWorker::new(Arc::clone(&self.diag_log))?;
        handle
            .insert_source(source, move |(), &mut (), data| on_ready(data))
            .map_err(|err| err.error)?;
        self.reload = Some(ReloadState { path, worker });
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn hold_next_reload(&mut self) -> Option<std::sync::mpsc::Sender<()>> {
        self.reload.as_mut().map(|r| r.worker.hold_next())
    }

    #[cfg(test)]
    pub(crate) fn set_reload_log_sink(&self, fd: std::os::fd::OwnedFd) {
        self.diag_log.set_sink(fd);
    }

    /// Queue a bounded reload diagnostic off the event loop without blocking.
    pub(crate) fn log_reload_error(&self, err: &str) {
        self.diag_log.log_reload_error(err, false);
    }

    /// Start an off-loop reload of the configured file, rejecting concurrent requests.
    pub(crate) fn request_reload(&mut self) -> Result<(), String> {
        let Some(reload) = self.reload.as_mut() else {
            return Err("reload unavailable: no config path".into());
        };
        reload
            .worker
            .start_reload(reload.path.clone())
            .map_err(str::to_owned)
    }

    /// Apply a finished background reload if one is ready.
    pub(crate) fn poll_reload(&mut self) -> Option<Result<(), String>> {
        let result = self.reload.as_mut()?.worker.poll()?;
        Some(self.apply_reload(result))
    }

    /// Atomically swap a prepared config into Core and the seat, or keep all state unchanged.
    pub(crate) fn apply_reload(&mut self, result: ReloadResult) -> Result<(), String> {
        // Worker errors are already truncated and logged off-loop by ReloadWorker.
        let prepared = result?;
        // shortcut: keep live output size on reload, apply screen size changes in phase 2.
        let _ = prepared.screen;
        let prev_active = self.core.active_group().map(|g| g.name.clone());
        let prev_layouts: BTreeMap<String, (usize, Option<&'static str>)> = self
            .core
            .group_entries()
            .map(|(_, g)| {
                let name = g.layouts.get(g.layout_index).map(layout_name);
                (g.name.clone(), (g.layout_index, name))
            })
            .collect();
        // Validate XKB rules before mutating Core so invalid configs leave live state intact.
        if let Err(err) =
            input::keyboard::validate_rules(&prepared.inputs, &self.seat.keyboard.devices)
        {
            let msg = match self.reload.as_ref() {
                Some(reload) => format!("{}: {err}", reload.path.display()),
                None => err,
            };
            let bounded = reload::truncate_diagnostic(&msg);
            self.log_reload_error(&bounded);
            return Err(bounded);
        }
        match self.core.reload_groups(prepared.groups) {
            Ok(effects) => {
                self.seat.keys.replace_from(prepared.keys);
                self.seat.gestures.replace_bindings(prepared.gestures);
                self.seat.general = prepared.general;
                input::keyboard::cancel_repeat(self);
                if let Err(err) = input::keyboard::apply_rules(self, prepared.inputs) {
                    self.log_reload_error(&err);
                }
                self.cursor.configure(&prepared.wayland);
                crate::proto::idle::configure(self, prepared.idle_timers);
                self.dirty = true;
                xdg::apply(self, &effects);
                self.sync_surface_outputs();
                self.sync_workspaces();
                input::apply_effects(self, &effects);
                crate::proto::pointer_constraints::sync_active(self);
                let active = self.core.active_group().map(|g| g.name.as_str());
                let switched = active != prev_active.as_deref();
                let mut changed = Vec::new();
                for (_, g) in self.core.group_entries() {
                    let Some(name) = g.layouts.get(g.layout_index).map(layout_name) else {
                        continue;
                    };
                    // Match by name because reload_groups reassigns GroupIds, and include
                    // layout name so replacing the layout at the same index still emits.
                    let layout_changed = prev_layouts
                        .get(g.name.as_str())
                        .is_some_and(|&prev| prev != (g.layout_index, Some(name)));
                    if layout_changed || (switched && active == Some(g.name.as_str())) {
                        changed.push((g.name.clone(), name));
                    }
                }
                for (group, layout) in changed {
                    self.emit(
                        EventKind::LayoutChange,
                        None,
                        Some(group),
                        Some(layout.into()),
                    );
                }
                Ok(())
            }
            Err(err) => {
                let msg = match self.reload.as_ref() {
                    Some(reload) => format!("{}: {err}", reload.path.display()),
                    None => err.to_owned(),
                };
                let bounded = reload::truncate_diagnostic(&msg);
                self.log_reload_error(&bounded);
                Err(bounded)
            }
        }
    }

    /// Feed a new primary output size through Core, reconfigure windows, and notify clients.
    pub(crate) fn resize_output(&mut self, size: OutputSize) {
        let Some(id) = self.outputs.primary_id() else {
            return;
        };
        if !self.outputs.resize(id, size, outputs::DEFAULT_REFRESH_MHZ) {
            return;
        }
        self.sync_outputs();
    }

    #[cfg(test)]
    pub(crate) fn insert_peer(
        &self,
        dh: &mut DisplayHandle,
        stream: UnixStream,
    ) -> io::Result<Client> {
        insert_peer(dh, stream, &self.dead_clients)
    }
}

pub(crate) struct Peer {
    compositor: CompositorClientState,
    dead: AtomicBool,
    dead_clients: DeadClients,
}

impl Peer {
    fn new(dead_clients: &DeadClients) -> Self {
        Self {
            compositor: CompositorClientState::default(),
            dead: AtomicBool::new(false),
            dead_clients: Arc::clone(dead_clients),
        }
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Relaxed)
    }
}

impl ClientData for Peer {
    fn disconnected(&self, id: ClientId, _: DisconnectReason) {
        if !self.dead.swap(true, Ordering::Relaxed)
            && let Ok(mut dead) = self.dead_clients.lock()
        {
            dead.push(id);
        }
    }
}

#[derive(Default)]
struct CommitSeq(u64);

impl Cacheable for CommitSeq {
    fn commit(&mut self, _: &DisplayHandle) -> Self {
        Self(self.0)
    }

    fn merge_into(self, into: &mut Self, _: &DisplayHandle) {
        into.0 = into.0.max(self.0);
    }
}

// Keep sync-subsurface buffer commits out of Smithay 0.7.1's private cache so
// role or surface teardown can discard and release them without later replay.
// Strong WlBuffer handles keep SHM backing data alive after wl_buffer.destroy.
#[derive(Default)]
struct SyncBuffers {
    committed: Vec<(u64, BufferAssignment)>,
    parked: Option<BufferAssignment>,
    parked_damage: Vec<Damage>,
    parked_frames: Vec<WlCallback>,
    committed_ext: Option<SurfaceExt>,
    parked_ext: Option<SurfaceExt>,
    parked_feedback: Vec<PresentationFeedbackCallback>,
}

/// Persistent extension state that a commit copies instead of taking.
type SurfaceExt = (ViewportCachedState, AlphaModifierSurfaceCachedState);

/// Replace the pending state with `ext`, or with the applied state if there is none.
fn replace_pending_ext(states: &SurfaceData, ext: Option<SurfaceExt>) -> SurfaceExt {
    let mut vp = states.cached_state.get::<ViewportCachedState>();
    let mut alpha = states.cached_state.get::<AlphaModifierSurfaceCachedState>();
    let (v, a) = ext.unwrap_or((*vp.current(), *alpha.current()));
    (
        mem::replace(vp.pending(), v),
        mem::replace(alpha.pending(), a),
    )
}

type CachedBuffers = Mutex<SyncBuffers>;

fn stash_pending_buffer(surface: &WlSurface, force: bool) {
    with_states(surface, |states| {
        let Some(cache) = states.data_map.get::<CachedBuffers>() else {
            return;
        };
        let Ok(mut cache) = cache.lock() else {
            return;
        };
        cache.committed_ext = Some((
            *states.cached_state.get::<ViewportCachedState>().pending(),
            *states
                .cached_state
                .get::<AlphaModifierSurfaceCachedState>()
                .pending(),
        ));
        if !force && cache.committed.is_empty() {
            return;
        }
        let Some(assignment) = states
            .cached_state
            .get::<SurfaceAttributes>()
            .pending()
            .buffer
            .take()
        else {
            return;
        };
        let seq = {
            let mut guard = states.cached_state.get::<CommitSeq>();
            let pending = guard.pending();
            pending.0 = pending.0.saturating_add(1);
            pending.0
        };
        cache.committed.push((seq, assignment));
    });
}

// Smithay 0.7.1 commits each sync descendant's pending cache on parent commit.
// Pending viewport and alpha persist, so the last committed values stand in for them.
// shortcut: parks only buffer, damage, frame callbacks, viewport, alpha and feedback across parent commit, isolate remaining sync-child SurfaceAttributes in Phase 2 protocol parity.
fn park_sync_children(surface: &WlSurface, parked: &mut Vec<WlSurface>) {
    for child in get_children(surface) {
        if !is_sync_subsurface(&child) {
            continue;
        }
        with_states(&child, |states| {
            if let Some(cache) = states.data_map.get::<CachedBuffers>()
                && let Ok(mut cache) = cache.lock()
            {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                let p = attrs.pending();
                cache.parked = p.buffer.take();
                cache.parked_damage = mem::take(&mut p.damage);
                cache.parked_frames = mem::take(&mut p.frame_callbacks);
                drop(attrs);
                cache.parked_ext = Some(replace_pending_ext(states, cache.committed_ext));
                let mut fb = states.cached_state.get::<PresentationFeedbackCachedState>();
                cache.parked_feedback = mem::take(&mut fb.pending().callbacks);
            }
        });
        parked.push(child.clone());
        park_sync_children(&child, parked);
    }
}

fn restore_parked(surface: &WlSurface) {
    with_states(surface, |states| {
        if let Some(cache) = states.data_map.get::<CachedBuffers>()
            && let Ok(mut cache) = cache.lock()
        {
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            let p = attrs.pending();
            let buf = cache.parked.take();
            p.buffer = p.buffer.take().or(buf);
            let frames = mem::take(&mut cache.parked_frames);
            p.damage.splice(0..0, mem::take(&mut cache.parked_damage));
            p.frame_callbacks.splice(0..0, frames);
            drop(attrs);
            if let Some(ext) = cache.parked_ext.take() {
                replace_pending_ext(states, Some(ext));
                let mut fb = states.cached_state.get::<PresentationFeedbackCachedState>();
                fb.pending().callbacks = mem::take(&mut cache.parked_feedback);
            }
        }
    });
}

fn drain_cached_buffers(surface: &WlSurface, apply: bool) {
    restore_parked(surface);
    let to_release = with_states(surface, |states| {
        let Some(cache) = states.data_map.get::<CachedBuffers>() else {
            return Vec::new();
        };
        let Ok(mut cache) = cache.lock() else {
            return Vec::new();
        };
        if cache.committed.is_empty() {
            return Vec::new();
        }
        let split = if apply {
            let applied = states.cached_state.get::<CommitSeq>().current().0;
            cache.committed.partition_point(|(seq, _)| *seq <= applied)
        } else {
            cache.committed.len()
        };
        if split == 0 {
            return Vec::new();
        }
        let mut drained: Vec<_> = cache.committed.drain(..split).collect();
        let mut held: Vec<_> = cache
            .committed
            .iter()
            .filter_map(|(_, entry)| match entry {
                BufferAssignment::NewBuffer(buf) => Some(buf.id()),
                BufferAssignment::Removed => None,
            })
            .collect();
        drop(cache);

        let mut candidates = Vec::new();
        {
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            if apply
                && let Some((_, last)) = drained.pop()
                && let Some(BufferAssignment::NewBuffer(prev)) =
                    attrs.current().buffer.replace(last)
            {
                candidates.push(prev);
            }
            if let Some(BufferAssignment::NewBuffer(buf)) = attrs.current().buffer.as_ref() {
                held.push(buf.id());
            }
            if let Some(BufferAssignment::NewBuffer(buf)) = attrs.pending().buffer.as_ref() {
                held.push(buf.id());
            }
        }
        if let Some(renderer) = states.data_map.get::<RendererSurfaceStateUserData>()
            && let Ok(renderer) = renderer.lock()
            && let Some(buf) = renderer.buffer()
        {
            held.push(buf.id());
        }
        candidates.extend(drained.into_iter().filter_map(|(_, entry)| match entry {
            BufferAssignment::NewBuffer(buf) => Some(buf),
            BufferAssignment::Removed => None,
        }));
        candidates
            .into_iter()
            .filter(|buf| {
                let id = buf.id();
                !held.contains(&id) && {
                    held.push(id);
                    true
                }
            })
            .collect()
    });
    for buf in to_release {
        if buf.is_alive() {
            buf.release();
        }
    }
}

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        static FALLBACK: OnceLock<CompositorClientState> = OnceLock::new();
        if let Some(peer) = client.get_data::<Peer>() {
            return &peer.compositor;
        }
        #[cfg(feature = "xwayland")]
        if let Some(xwl) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            return &xwl.compositor_state;
        }
        // Every client enters with Peer or XWaylandClientData; avoid panicking if a caller omits it.
        FALLBACK.get_or_init(CompositorClientState::default)
    }

    fn new_subsurface(&mut self, surface: &WlSurface, _: &WlSurface) {
        with_states(surface, |states| {
            states
                .data_map
                .insert_if_missing_threadsafe(CachedBuffers::default);
        });
    }

    fn commit(&mut self, surface: &WlSurface) {
        drain_cached_buffers(surface, true);
        on_commit_buffer_handler::<Self>(surface);
        xdg::commit(self, surface);
        crate::proto::on_commit(self, surface);
        let proto_dirty = self.proto.on_commit(surface);
        crate::proto::pointer_constraints::on_commit(self, surface);
        self.sync_surface_outputs();
        #[cfg(feature = "xwayland")]
        let x11_visible = crate::xwayland::is_visible_tree(self, surface);
        #[cfg(not(feature = "xwayland"))]
        let x11_visible = false;
        let root = crate::proto::popup::tree_root(self, surface);
        let visible_commit = proto_dirty
            || (!is_sync_subsurface(surface)
                && (self.windows.is_visible_tree(&root)
                    || crate::proto::layer_shell::is_visible(self, &root)
                    || x11_visible
                    || self.cursor.is_live_surface_tree(surface)));
        let blocked_by_lock = self.core.is_locked()
            && !self.proto.session_lock.is_lock_surface(surface)
            && !self.cursor.is_live_surface_tree(surface);
        if visible_commit && !blocked_by_lock {
            self.dirty = true;
        } else if !is_sync_subsurface(surface) {
            crate::proto::surface_ext::discard_tree(surface);
        }
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        drain_cached_buffers(surface, false);
        crate::proto::session_lock::on_surface_destroyed(self, surface);
        if self.cursor.on_surface_destroyed(surface)
            || self.proto.on_surface_destroyed(surface)
            || self.windows.has_visible()
        {
            self.dirty = true;
        }
    }
}

impl Dispatch<WlSurface, SurfaceUserData> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &WlSurface,
        request: wl_surface::Request,
        data: &SurfaceUserData,
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let mut parked = Vec::new();
        if matches!(request, wl_surface::Request::Commit) {
            let sync = is_sync_subsurface(resource);
            // Keep a desync commit ordered after any still-cached sync entries.
            stash_pending_buffer(resource, sync);
            if !sync {
                crate::proto::surface_ext::discard_superseded(resource);
                park_sync_children(resource, &mut parked);
            }
        }
        <CompositorState as Dispatch<WlSurface, SurfaceUserData, Self>>::request(
            state, client, resource, request, data, dh, init,
        );
        for child in &parked {
            restore_parked(child);
        }
    }

    fn destroyed(state: &mut Self, client: ClientId, resource: &WlSurface, data: &SurfaceUserData) {
        <CompositorState as Dispatch<WlSurface, SurfaceUserData, Self>>::destroyed(
            state, client, resource, data,
        );
    }
}

impl Dispatch<WlSubsurface, SubsurfaceUserData> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &WlSubsurface,
        request: wl_subsurface::Request,
        data: &SubsurfaceUserData,
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        <CompositorState as Dispatch<WlSubsurface, SubsurfaceUserData, Self>>::request(
            state, client, resource, request, data, dh, init,
        );
    }

    fn destroyed(
        state: &mut Self,
        client: ClientId,
        resource: &WlSubsurface,
        data: &SubsurfaceUserData,
    ) {
        let was_visible = state.windows.is_visible_tree(data.surface());
        <CompositorState as Dispatch<WlSubsurface, SubsurfaceUserData, Self>>::destroyed(
            state, client, resource, data,
        );
        drain_cached_buffers(data.surface(), false);
        state.dirty |= was_visible;
    }
}

delegate_global_dispatch!(State: [WlCompositor: ()] => CompositorState);
delegate_global_dispatch!(State: [WlSubcompositor: ()] => CompositorState);
delegate_dispatch!(State: [WlCompositor: ()] => CompositorState);
delegate_dispatch!(State: [WlRegion: RegionUserData] => CompositorState);
delegate_dispatch!(State: [WlCallback: ()] => CompositorState);
delegate_dispatch!(State: [WlSubcompositor: ()] => CompositorState);

impl OutputHandler for State {
    fn output_bound(
        &mut self,
        output: smithay::output::Output,
        wl_output: smithay::reexports::wayland_server::protocol::wl_output::WlOutput,
    ) {
        self.proto
            .workspace
            .on_output_bound(&output, &wl_output, &self.outputs);
    }
}

delegate_output!(State);

struct LockFile {
    file: Option<File>,
    path: PathBuf,
}

impl Drop for LockFile {
    fn drop(&mut self) {
        // Unlink while the lock fd is still open so another server cannot lock this inode.
        if self.file.is_some() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(crate) struct BoundSocket {
    listener: UnixListener,
    socket_path: PathBuf,
    _lock: LockFile,
    name: String,
}

impl BoundSocket {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
}

impl AsFd for BoundSocket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }
}

impl Drop for BoundSocket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
    }
}

pub(crate) fn runtime_dir() -> Result<PathBuf, Box<dyn Error>> {
    Ok(PathBuf::from(
        env::var_os("XDG_RUNTIME_DIR").ok_or("missing XDG_RUNTIME_DIR")?,
    ))
}

pub(crate) fn listen_in(
    runtime: &Path,
    skip: Option<&Path>,
) -> Result<BoundSocket, Box<dyn Error>> {
    let meta = fs::symlink_metadata(runtime)?;
    if !runtime.is_absolute()
        || !meta.is_dir()
        || meta.mode() & 0o777 != 0o700
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err("expected a private XDG_RUNTIME_DIR owned by the current user".into());
    }
    for i in 1..=32 {
        let name = format!("qtile-{i}");
        if skip.is_some_and(|parent| parent.file_name() == Some(name.as_ref())) {
            continue;
        }
        let socket_path = runtime.join(&name);
        let lock_path = socket_path.with_extension("lock");
        // Never reclaim an existing socket path.
        match socket_path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => continue,
            Err(e) => return Err(e.into()),
        }
        // Validate the socket path before creating the lock file.
        SocketAddr::from_pathname(&socket_path)?;
        // Create the lock file atomically with mode 0600 so another server's lock is untouched.
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        };
        let mut lock = LockFile {
            file: Some(file),
            path: lock_path,
        };
        if let Some(lock_fd) = lock.file.as_ref() {
            match flock(lock_fd, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => {}
                Err(rustix::io::Errno::WOULDBLOCK) => {
                    // Another process locked it before we could; leave its file alone.
                    lock.file = None;
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }
        match socket_path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => continue,
            Err(e) => return Err(e.into()),
        }
        // Restrict socket permissions atomically even under a permissive umask.
        let previous = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o177));
        let bound = UnixListener::bind(&socket_path);
        rustix::process::umask(previous);
        let listener = match bound {
            Ok(listener) => listener,
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
            Err(e) => return Err(e.into()),
        };
        let socket = BoundSocket {
            listener,
            socket_path,
            _lock: lock,
            name,
        };
        socket.listener.set_nonblocking(true)?;
        return Ok(socket);
    }
    Err("no free display socket".into())
}

fn insert_peer(dh: &mut DisplayHandle, s: UnixStream, dead: &DeadClients) -> io::Result<Client> {
    dh.insert_client(s, Arc::new(Peer::new(dead)))
}

fn drain_dead_clients(display: &mut Display<State>, state: &mut State) -> bool {
    let mut drained = false;
    loop {
        let ids = match state.dead_clients.lock() {
            Ok(mut dead) if !dead.is_empty() => mem::take(&mut *dead),
            _ => return drained,
        };
        drained = true;
        for id in ids {
            let _ = display.backend().dispatch_single_client(state, id);
        }
    }
}

pub(crate) fn child_env(name: &str, runtime: &Path) -> ChildEnv {
    ChildEnv {
        wayland_display: name.to_owned(),
        xdg_cache_home: env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        xdg_runtime_dir: Some(runtime.to_path_buf()),
    }
}

pub(crate) fn reap_children(state: &mut State) {
    for (pid, result) in state.spawner.reap() {
        match result {
            Ok(status) if status.success() => {}
            Ok(status) => eprintln!("qtile: child {pid} exited with {status}"),
            Err(err) => eprintln!("qtile: failed to reap child {pid}: {err}"),
        }
    }
}

pub(crate) fn step(display: &mut Display<State>, state: &mut State) -> io::Result<()> {
    display.dispatch_clients(state)?;
    drain_dead_clients(display, state);
    loop {
        xdg::reap_dead(state);
        crate::proto::layer_shell::cleanup(state);
        crate::proto::idle::sync(state);
        state.sync_surface_outputs();
        crate::proto::pointer_constraints::sync_active(state);
        seat::clear_dead_focus(state);
        if state.cursor.sync_pointer(&state.seat.seat) {
            state.dirty = true;
        }
        reap_children(state);
        state.outputs.cleanup(&display.handle());
        crate::proto::selection::flush_pending_focus(state);
        crate::proto::selection::evict_dead_devices(display, state);
        display.flush_clients()?;
        if !drain_dead_clients(display, state) {
            return Ok(());
        }
    }
}

pub(crate) fn debug_log() -> Option<Box<dyn Write>> {
    // shortcut: emit map/remove IDs and frame/present traces on stderr under WAYLAND_DEBUG=server|1, replace with IPC in S19/phase 2.
    matches!(env::var_os("WAYLAND_DEBUG"), Some(v) if v == "1" || v == "server")
        .then(|| Box::new(io::stderr()) as Box<dyn Write>)
}

/// Block and register termination and child signals before any backend spawns worker threads.
pub(crate) fn attach_signals<D: 'static>(
    handle: &LoopHandle<'_, D>,
    mut on_stop: impl FnMut(&mut D) + 'static,
) -> Result<(), Box<dyn Error>> {
    let signals = Signals::new(&[
        Signal::SIGTERM,
        Signal::SIGINT,
        Signal::SIGHUP,
        Signal::SIGCHLD,
    ])?;
    handle
        .insert_source(signals, move |event, _, data| {
            // SIGCHLD only wakes the loop so step() reaps exited children without blocking.
            if event.signal() != Signal::SIGCHLD {
                on_stop(data);
            }
        })
        .map_err(|err| err.error)?;
    Ok(())
}

pub(crate) fn attach_display<D: 'static>(
    handle: &LoopHandle<'_, D>,
    listener: BoundSocket,
    display: &Display<State>,
    state: &State,
) -> Result<(), Box<dyn Error>> {
    let mut clients = display.handle();
    let dead_clients = Arc::clone(&state.dead_clients);
    handle
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            move |_, socket, _| {
                loop {
                    match socket.listener.accept() {
                        Ok((stream, _)) => {
                            let _ = insert_peer(&mut clients, stream, &dead_clients);
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e),
                    }
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|err| err.error)?;
    // Watch a duplicate so the loop can poll the display without borrowing it during dispatch.
    let fd = display.as_fd().try_clone_to_owned()?;
    handle
        .insert_source(Generic::new(fd, Interest::READ, Mode::Level), |_, _, _| {
            Ok(PostAction::Continue)
        })
        .map_err(|err| err.error)?;
    Ok(())
}

#[cfg(feature = "test-input")]
fn attach_test_input(handle: &LoopHandle<'static, State>) -> Result<(), Box<dyn Error>> {
    use std::{
        io::{BufRead, BufReader, Read},
        thread,
        time::Instant,
    };
    let Some(mode) = env::var_os("QTILE_TEST_INPUT") else {
        return Ok(());
    };
    if mode != "stdin" {
        return Err("QTILE_TEST_INPUT must be `stdin`".into());
    }
    let (tx, rx) = calloop::channel::sync_channel::<Result<seat::SeatEvent, String>>(256);
    handle
        .insert_source(rx, |msg, _, state| {
            if let calloop::channel::Event::Msg(item) = msg {
                match item {
                    Ok(event) => state.loop_state.input.push(PendingInput::Seat(event)),
                    Err(err) => {
                        state.loop_state.input_error = Some(err);
                        state.loop_state.stop = true;
                    }
                }
            }
        })
        .map_err(|err| err.error)?;
    // Spawn after attach_signals and listen_in so the thread inherits the signal mask
    // and never races with the umask swap.
    thread::spawn(move || {
        let start = Instant::now();
        let mut reader = BufReader::new(io::stdin());
        let mut line = String::new();
        loop {
            line.clear();
            match (&mut reader).take(128).read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if !line.ends_with('\n') && line.len() >= 128 {
                        let _ = tx.send(Err("test-input line exceeds 128 bytes".into()));
                        break;
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let time = u32::try_from(start.elapsed().as_millis()).unwrap_or(u32::MAX);
                    let parsed = seat::parse_test_event(trimmed, time);
                    let failed = parsed.is_err();
                    if tx.send(parsed).is_err() || failed {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    let _ = tx.send(Err(format!("test-input read error: {err}")));
                    break;
                }
            }
        }
    });
    Ok(())
}

/// Announce the bound socket to the launcher on its dedicated pipe.
#[allow(clippy::too_many_arguments)]
pub fn run(
    sizes: &[OutputSize],
    core: Core,
    keys: KeyMatcher<KeyAction>,
    gestures: Vec<input::gesture::RuntimeGesture>,
    general: GeneralConfig,
    wayland: WaylandConfig,
    inputs: BTreeMap<String, InputConfig>,
    idle_timers: Vec<IdleTimerConfig>,
    config_path: PathBuf,
    mut ready: impl Write,
) -> Result<(), Box<dyn Error>> {
    if sizes.is_empty() {
        return Err("expected at least one output".into());
    }
    let mut events = EventLoop::<State>::try_new()?;
    let handle = events.handle();
    attach_signals(&handle, |state| state.loop_state.stop = true)?;
    let mut display = Display::<State>::new()?;
    let runtime = runtime_dir()?;
    let listener = listen_in(&runtime, None)?;
    let name = listener.name().to_owned();
    let mut ipc = ipc::IpcRuntime::bind_env(&name, &handle)?;
    let mut state =
        State::new_with_outputs(&display.handle(), name.clone(), sizes, core, debug_log())?;
    state.configure_input(keys, child_env(&name, &runtime));
    state.seat.gestures.replace_bindings(gestures);
    state.seat.general = general;
    input::keyboard::set_loop_handle(&mut state, handle.clone());
    crate::proto::idle::init(&mut state, &handle, idle_timers);
    if let Err(err) = input::keyboard::apply_rules(&mut state, inputs) {
        eprintln!("qtile: {err}");
    }
    state.cursor.configure(&wayland);
    state.attach_reload(&handle, config_path, |state| {
        state.loop_state.reload = true;
    })?;
    #[cfg(feature = "xwayland")]
    if wayland.xwayland {
        state.xwayland.start(&display.handle(), &handle);
    }
    #[cfg(not(feature = "xwayland"))]
    let _ = wayland;
    state.headless = Some(Headless::new_for(&state.outputs)?);
    attach_display(&handle, listener, &display, &state)?;
    #[cfg(feature = "test-input")]
    attach_test_input(&handle)?;
    // Clear and sample the initial frame before readiness so it precedes any client map.
    state.present_headless()?;
    writeln!(ready, "{name}")?;
    ready.flush()?;
    while !state.loop_state.stop {
        state.schedule_headless(&handle)?;
        events.dispatch(None, &mut state)?;
        step(&mut display, &mut state)?;
        if !state.loop_state.stop
            && mem::take(&mut state.loop_state.reload)
            && let Some(outcome) = state.poll_reload()
        {
            // Flush Wayland configures and focus before replying to a waiting IPC caller.
            display.flush_clients()?;
            ipc.finish_reload(outcome)?;
        }
        #[cfg(feature = "test-input")]
        if !state.loop_state.stop && !state.loop_state.input.is_empty() {
            for event in mem::take(&mut state.loop_state.input) {
                match event {
                    PendingInput::Seat(ev) => seat::handle_event(&mut state, ev),
                    PendingInput::Winit(ev) => input::handle_event(&mut state, ev),
                }
            }
            step(&mut display, &mut state)?;
        }
        let ipc_handled = if !state.loop_state.stop {
            ipc.service(&mut state)?
        } else {
            false
        };
        let tick = mem::take(&mut state.loop_state.tick);
        let anim_tick = mem::take(&mut state.loop_state.anim_tick);
        if !state.loop_state.stop && (tick || anim_tick) {
            if anim_tick {
                state.on_headless_anim_tick()?;
            }
            if tick {
                state.on_headless_tick()?;
            }
            // Flush frame callbacks and reap any client killed by a bad SHM map during render.
            step(&mut display, &mut state)?;
            ipc.publish(state.events.drain(..))?;
        } else if ipc_handled {
            // Flush configures and focus events without waiting for the next frame tick.
            display.flush_clients()?;
        }
        if !state.loop_state.stop && !state.events.is_empty() {
            ipc.publish(state.events.drain(..))?;
        }
    }
    #[cfg(feature = "xwayland")]
    crate::xwayland::shutdown_loop(&mut state, &mut display, &mut events);
    #[cfg(feature = "test-input")]
    if let Some(err) = state.loop_state.input_error.take() {
        return Err(err.into());
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
