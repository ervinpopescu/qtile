//! Nested winit + GLES backend presenting the shared scene on a parent Wayland display.
use crate::{
    cursor::CursorState,
    display::{self, BoundSocket, LoopState, PendingInput, State},
    input, ipc, proto,
    render::{self, LockView, Scene},
    seat::{self, SeatEvent},
    shm,
    spawn::ChildEnv,
    windows::Windows,
};
use calloop::{
    EventLoop, EventSource, Poll, PostAction, Readiness, RegistrationToken, Token, TokenFactory,
    timer::{TimeoutAction, Timer},
};
use qtile_config::{GeneralConfig, IdleTimerConfig, InputConfig, WaylandConfig};
use qtile_core::{
    Core, OutputSize,
    keys::{KeyAction, KeyMatcher},
};
use smithay::{
    backend::{
        input::InputEvent,
        renderer::{ImportMemWl, element::RenderElementStates, gles::GlesRenderer},
        winit::{self, WinitEvent, WinitEventLoop, WinitGraphicsBackend},
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    reexports::{
        wayland_server::{Display, protocol::wl_shm},
        winit::{dpi::LogicalSize, platform::pump_events::PumpStatus, window::Window},
    },
    utils::{Logical, Physical, Point, Rectangle, Transform},
};
use std::{
    collections::BTreeMap,
    env,
    error::Error,
    fs,
    io::{self, Write},
    mem,
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    time::Instant,
};

trait Backend {
    const TRANSFORM: Transform;
    fn window_size(&self) -> (i32, i32);
    fn shm_formats(&mut self) -> Vec<wl_shm::Format>;
    fn buffer_age(&self) -> usize;
    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        scene: &mut Scene,
        age: usize,
        windows: &Windows,
        cursor: Option<(&mut CursorState, Point<f64, Logical>)>,
        drag_icon: Option<(&WlSurface, Point<f64, Logical>)>,
        lock: Option<LockView<'_>>,
    ) -> Result<(bool, RenderElementStates), Box<dyn Error>>;
    fn submit(&mut self, damage: &[Rectangle<i32, Physical>]) -> Result<(), Box<dyn Error>>;
    fn request_redraw(&self);
}

impl Backend for WinitGraphicsBackend<GlesRenderer> {
    // GlesRenderer flips Y for top-down FBOs; undo that for a bottom-left EGL window surface.
    const TRANSFORM: Transform = Transform::Flipped180;

    fn window_size(&self) -> (i32, i32) {
        let size = Self::window_size(self);
        (size.w, size.h)
    }

    fn shm_formats(&mut self) -> Vec<wl_shm::Format> {
        self.renderer().shm_formats().collect()
    }

    fn buffer_age(&self) -> usize {
        Self::buffer_age(self).unwrap_or(0)
    }

    fn draw(
        &mut self,
        scene: &mut Scene,
        age: usize,
        windows: &Windows,
        cursor: Option<(&mut CursorState, Point<f64, Logical>)>,
        drag_icon: Option<(&WlSurface, Point<f64, Logical>)>,
        lock: Option<LockView<'_>>,
    ) -> Result<(bool, RenderElementStates), Box<dyn Error>> {
        let (renderer, mut target) = self.bind()?;
        Ok(scene.render_with_x11(
            renderer,
            &mut target,
            age,
            windows,
            &[],
            cursor,
            drag_icon,
            lock,
            |_, _| true,
        )?)
    }

    fn submit(&mut self, damage: &[Rectangle<i32, Physical>]) -> Result<(), Box<dyn Error>> {
        Self::submit(self, Some(damage))?;
        Ok(())
    }

    fn request_redraw(&self) {
        self.window().request_redraw();
    }
}

trait WinitPump: EventSource {
    fn pump(&mut self, callback: &mut dyn FnMut(WinitEvent)) -> PumpStatus;
}

impl WinitPump for WinitEventLoop {
    fn pump(&mut self, callback: &mut dyn FnMut(WinitEvent)) -> PumpStatus {
        self.dispatch_new_events(callback)
    }
}

/// Wrap `WinitEventLoop` so `PumpStatus::Exit` stops or fails instead of dropping the source.
struct WinitSource<P> {
    inner: P,
    wake_token: Option<Token>,
    pending: Vec<WinitEvent>,
    exit: Option<i32>,
}

impl<P> WinitSource<P> {
    fn new(inner: P) -> Self {
        Self {
            inner,
            wake_token: None,
            pending: Vec::new(),
            exit: None,
        }
    }
}

impl<P: WinitPump> EventSource for WinitSource<P> {
    type Event = WinitEvent;
    type Metadata = ();
    type Ret = ();
    type Error = io::Error;

    const NEEDS_EXTRA_LIFECYCLE_EVENTS: bool = true;

    fn before_sleep(&mut self) -> calloop::Result<Option<(Readiness, Token)>> {
        if self.exit.is_none() {
            let mut pending = mem::take(&mut self.pending);
            let status = self.inner.pump(&mut |event| pending.push(event));
            self.pending = pending;
            if let PumpStatus::Exit(code) = status {
                self.exit = Some(code);
            }
        }
        if self.pending.is_empty() && self.exit.is_none() {
            return Ok(None);
        }
        let token = self
            .wake_token
            .ok_or_else(|| io::Error::other("winit source is not registered"))?;
        Ok(Some((Readiness::EMPTY, token)))
    }

    fn process_events<F>(
        &mut self,
        _readiness: Readiness,
        _token: Token,
        mut callback: F,
    ) -> Result<PostAction, Self::Error>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        for event in self.pending.drain(..) {
            callback(event, &mut ());
        }
        if self.exit.is_none()
            && let PumpStatus::Exit(code) = self.inner.pump(&mut |event| callback(event, &mut ()))
        {
            self.exit = Some(code);
        }
        match self.exit {
            None => Ok(PostAction::Continue),
            Some(0) => {
                callback(WinitEvent::CloseRequested, &mut ());
                Ok(PostAction::Remove)
            }
            Some(code) => Err(io::Error::other(format!(
                "parent Wayland event loop exited with code {code}"
            ))),
        }
    }

    fn register(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.wake_token = Some(factory.token());
        self.inner.register(poll, factory)
    }

    fn reregister(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.wake_token = Some(factory.token());
        self.inner.reregister(poll, factory)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.wake_token = None;
        self.inner.unregister(poll)
    }
}

fn record_winit(loop_state: &mut LoopState, event: WinitEvent) {
    match event {
        WinitEvent::CloseRequested => loop_state.stop = true,
        WinitEvent::Redraw => loop_state.redraw = true,
        // shortcut: ignore winit scale_factor at fixed scale 1, wire output scale in phase 2.
        // Wait for winit's frame-paced Redraw so EGL swap interval 1 cannot block on resize.
        WinitEvent::Resized { size, .. } => loop_state.resize = Some((size.w, size.h)),
        WinitEvent::Focus(false) => loop_state
            .input
            .push(PendingInput::Seat(SeatEvent::FocusLost)),
        WinitEvent::Focus(true) => {}
        // WinitVirtualDevice always reports Touch capability even without a touchscreen;
        // add wl_touch lazily only if a real TouchDown event arrives.
        WinitEvent::Input(InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }) => {}
        WinitEvent::Input(event) => loop_state.input.push(PendingInput::Winit(event)),
    }
}

struct Presenter {
    size: OutputSize,
    scene: Scene,
    start: Instant,
    paused: bool,
    has_frame: bool,
    redraw_armed: bool,
    cursor_timer: Option<RegistrationToken>,
    seq: u64,
}

impl Presenter {
    fn new(size: OutputSize, transform: Transform) -> Self {
        Self {
            size,
            scene: Scene::with_transform(size, transform),
            start: Instant::now(),
            paused: false,
            has_frame: false,
            redraw_armed: false,
            cursor_timer: None,
            seq: 0,
        }
    }

    /// Pause on zero or invalid sizes; otherwise resume and feed size changes through Core.
    fn resize(&mut self, (w, h): (i32, i32), state: &mut State) -> bool {
        let Some(next) = OutputSize::new(w, h) else {
            self.paused = true;
            return false;
        };
        let resumed = mem::replace(&mut self.paused, false);
        let changed = self.size != next;
        if changed {
            self.size = next;
            self.scene.resize(next);
            state.resize_output(next);
        }
        if resumed || changed {
            self.has_frame = false;
            state.dirty = true;
        }
        resumed || changed
    }

    /// Bind, render pending damage, submit when drawn, and deliver surface frame callbacks.
    fn present<B: Backend>(
        &mut self,
        backend: &mut B,
        state: &mut State,
        force: bool,
    ) -> Result<bool, Box<dyn Error>> {
        if self.paused {
            proto::surface_ext::discard_unpresented(state);
            return Ok(false);
        }
        // Align scene bounds with the size bind() will latch before querying buffer age.
        self.resize(backend.window_size(), state);
        if self.paused {
            proto::surface_ext::discard_unpresented(state);
            return Ok(false);
        }
        let pointer_pos = state.seat.seat.get_pointer().map(|p| p.current_location());
        let anim_dirty =
            pointer_pos.is_some_and(|pos| state.cursor.advance_animation(pos, &state.outputs));
        let was_dirty = mem::take(&mut state.dirty) || anim_dirty;
        if !was_dirty && !force {
            return Ok(false);
        }
        // Skip buffer_age() after resize or restore so EGL cannot latch a stale back buffer.
        let age = if self.has_frame && !force {
            backend.buffer_age()
        } else {
            0
        };
        let primary_id = state.outputs.primary_id();
        if let Some(id) = primary_id {
            let layers = crate::proto::layer_shell::render_items(state, id);
            self.scene.set_layers(layers);
        }
        let drag_icon = state
            .proto
            .selection
            .drag_icon(state.core.is_locked())
            .zip(pointer_pos);
        let cursor = pointer_pos.map(|pos| (&mut state.cursor, pos));
        let lock = primary_id.and_then(|id| {
            proto::session_lock::lock_view(state.core.lock_state(), &state.proto.session_lock, id)
        });
        let is_locked = lock.is_some();
        let lock_surface = match lock {
            Some(LockView::Locked(s)) => s.cloned(),
            _ => None,
        };
        let (damaged, shown) = backend.draw(
            &mut self.scene,
            age,
            &state.windows,
            cursor,
            drag_icon,
            lock,
        )?;
        // shortcut: a commit without damage gets `discarded`, send `presented` when a client needs feedback for an unchanged frame.
        if damaged {
            // Submit only after render() ran so the EGL window surface is current.
            backend.submit(self.scene.damage())?;
            self.seq = self.seq.saturating_add(1);
            if let Some(e) =
                primary_id.and_then(|id| state.outputs.entries().iter().find(|e| e.id == id))
            {
                let fb = proto::surface_ext::collect_feedback(
                    &e.output,
                    &state.windows,
                    self.scene.layers(),
                    state.cursor.live_surface(),
                    is_locked,
                    lock_surface.as_ref(),
                    &shown,
                );
                proto::surface_ext::finish_feedback(fb, self.seq);
            }
            if let Some(log) = state.log.as_mut() {
                let (w, h) = self.size.dimensions();
                let line = format!("qtile: present {} {w}x{h}\n", self.seq);
                let _ = log.write_all(line.as_bytes());
            }
        }
        self.has_frame = true;
        let elapsed = self.start.elapsed();
        if is_locked {
            if let Some(id) = primary_id {
                proto::session_lock::mark_presented(state, id);
            }
            if let Some(surface) = lock_surface {
                render::send_lock_frames(&surface, &shown, elapsed);
            }
            if let Some(root) = state.cursor.live_surface() {
                render::send_lock_frames(root, &shown, elapsed);
            }
        } else {
            render::send_frames(&state.windows, state.cursor.live_surface(), &shown, elapsed);
            render::send_layer_frames(self.scene.layers(), &shown, elapsed);
        }
        proto::surface_ext::discard_unpresented(state);
        Ok(damaged)
    }
}

/// Require a valid parent Wayland display or socket fd before opening compositor fds.
fn resolve_parent(
    runtime: &Path,
    wayland_display: Option<&str>,
    wayland_socket: Option<&str>,
) -> Result<Option<PathBuf>, Box<dyn Error>> {
    let display = wayland_display.filter(|value| !value.is_empty());
    if let Some(raw) = wayland_socket.filter(|value| !value.is_empty()) {
        let fd: u32 = raw
            .parse()
            .map_err(|_| format!("invalid WAYLAND_SOCKET: {raw}"))?;
        let meta = fs::metadata(format!("/proc/self/fd/{fd}"))
            .map_err(|err| format!("WAYLAND_SOCKET fd {fd}: {err}"))?;
        if !meta.file_type().is_socket() {
            return Err(format!("WAYLAND_SOCKET fd {fd} is not a socket").into());
        }
        return Ok(display.map(PathBuf::from));
    }
    let Some(display) = display else {
        return Err("missing WAYLAND_DISPLAY".into());
    };
    let path = runtime.join(display);
    let meta =
        fs::metadata(&path).map_err(|err| format!("parent Wayland display {display}: {err}"))?;
    if !meta.file_type().is_socket() {
        return Err(format!("parent Wayland display {display} is not a socket").into());
    }
    Ok(Some(PathBuf::from(display)))
}

struct Session {
    size: OutputSize,
    core: Core,
    keys: KeyMatcher<KeyAction>,
    gestures: Vec<input::gesture::RuntimeGesture>,
    general: GeneralConfig,
    inputs: BTreeMap<String, InputConfig>,
    wayland: WaylandConfig,
    idle_timers: Vec<IdleTimerConfig>,
    child_env: ChildEnv,
    config_path: Option<PathBuf>,
    log: Option<Box<dyn Write>>,
}

struct Sockets {
    listener: BoundSocket,
    ipc: ipc::IpcRuntime<'static, State>,
}

fn run_loop<B: Backend>(
    mut events: EventLoop<'static, State>,
    sockets: Sockets,
    mut backend: B,
    session: Session,
    mut ready: impl Write,
) -> Result<(), Box<dyn Error>> {
    let Sockets { listener, mut ipc } = sockets;
    let handle = events.handle();
    let name = listener.name().to_owned();
    let mut display = Display::<State>::new()?;
    let gles_formats = backend.shm_formats();
    let shm = shm::init_with(&display.handle(), &gles_formats)?;
    let mut state = State::new_nested(
        &display.handle(),
        name.clone(),
        session.size,
        session.core,
        shm,
        session.log,
    )?;
    state.configure_input(session.keys, session.child_env);
    state.seat.gestures.replace_bindings(session.gestures);
    state.seat.general = session.general;
    input::keyboard::set_loop_handle(&mut state, handle.clone());
    crate::proto::idle::init(&mut state, &handle, session.idle_timers);
    if let Err(err) = input::keyboard::apply_rules(&mut state, session.inputs) {
        eprintln!("qtile: {err}");
    }
    state.cursor.configure(&session.wayland);
    if let Some(path) = session.config_path {
        state.attach_reload(&handle, path, |state| state.loop_state.reload = true)?;
    }
    display::attach_display(&handle, listener, &display, &state)?;

    let mut presenter = Presenter::new(session.size, B::TRANSFORM);
    // Align to the initial window size, bind, and present before announcing readiness.
    if !presenter.present(&mut backend, &mut state, true)? {
        return Err("initial nested window size is invalid".into());
    }
    writeln!(ready, "{name}")?;
    ready.flush()?;

    while !state.loop_state.stop {
        if state.dirty && !presenter.paused && !presenter.redraw_armed {
            backend.request_redraw();
            presenter.redraw_armed = true;
        } else if !presenter.paused
            && !presenter.redraw_armed
            && presenter.cursor_timer.is_none()
            && let Some(delay) = state.seat.seat.get_pointer().and_then(|p| {
                state
                    .cursor
                    .next_frame_delay(p.current_location(), &state.outputs)
            })
        {
            let token = handle
                .insert_source(Timer::from_duration(delay), |_, _, state| {
                    state.loop_state.anim_tick = true;
                    TimeoutAction::Drop
                })
                .map_err(|err| err.error)?;
            presenter.cursor_timer = Some(token);
        }
        events.dispatch(None, &mut state)?;
        if mem::take(&mut state.loop_state.anim_tick) {
            presenter.cursor_timer = None;
            if state.seat.seat.get_pointer().is_some_and(|p| {
                state
                    .cursor
                    .next_frame_delay(p.current_location(), &state.outputs)
                    .is_some()
            }) {
                state.loop_state.redraw = true;
                state.dirty = true;
            }
        }
        if state.loop_state.stop {
            break;
        }
        let mut resized = false;
        if let Some(next) = state.loop_state.resize.take() {
            presenter.resize(next, &mut state);
            resized = true;
        }
        display::step(&mut display, &mut state)?;
        if mem::take(&mut state.loop_state.reload)
            && let Some(outcome) = state.poll_reload()
        {
            // Flush Wayland configures and focus before replying to a waiting IPC caller.
            display.flush_clients()?;
            ipc.finish_reload(outcome)?;
        }
        if !state.loop_state.input.is_empty() {
            for event in mem::take(&mut state.loop_state.input) {
                match event {
                    PendingInput::Seat(ev) => seat::handle_event(&mut state, ev),
                    PendingInput::Winit(ev) => input::handle_event(&mut state, ev),
                }
            }
            display::step(&mut display, &mut state)?;
        }
        let ipc_handled = ipc.service(&mut state)?;
        if mem::take(&mut state.loop_state.redraw) {
            if let Some(token) = presenter.cursor_timer.take() {
                handle.remove(token);
            }
            let was_armed = mem::take(&mut presenter.redraw_armed);
            let force = resized || !was_armed || !state.dirty;
            let damaged = presenter.present(&mut backend, &mut state, force)?;
            if !damaged && !presenter.paused {
                // Commit every RedrawRequested so coalesced configures finish and pace frames.
                presenter.present(&mut backend, &mut state, true)?;
            }
            // Flush frame callbacks and reap any client killed by a bad SHM map during render.
            display::step(&mut display, &mut state)?;
            ipc.publish(state.events.drain(..))?;
        } else if ipc_handled {
            // Flush configures and focus events without waiting for the next redraw.
            display.flush_clients()?;
        }
    }
    Ok(())
}

/// Open a nested Wayland window on the parent display and announce the child socket name.
#[allow(clippy::too_many_arguments)]
pub fn run(
    size: OutputSize,
    core: Core,
    keys: KeyMatcher<KeyAction>,
    gestures: Vec<input::gesture::RuntimeGesture>,
    general: GeneralConfig,
    inputs: BTreeMap<String, InputConfig>,
    wayland: WaylandConfig,
    idle_timers: Vec<IdleTimerConfig>,
    config_path: PathBuf,
    ready: impl Write,
) -> Result<(), Box<dyn Error>> {
    let runtime = display::runtime_dir()?;
    // Match winit 0.30's UTF-8 env check so it always selects the Wayland backend.
    let wayland_display = env::var("WAYLAND_DISPLAY").ok();
    let wayland_socket = match env::var("WAYLAND_SOCKET") {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => return Err("invalid WAYLAND_SOCKET".into()),
    };
    let parent = resolve_parent(
        &runtime,
        wayland_display.as_deref(),
        wayland_socket.as_deref(),
    )?;

    let events = EventLoop::<State>::try_new()?;
    let handle = events.handle();
    // Register signals and bind sockets while single-threaded, before EGL spawns workers.
    display::attach_signals(&handle, |state| state.loop_state.stop = true)?;
    let listener = display::listen_in(&runtime, parent.as_deref())?;
    let ipc = ipc::IpcRuntime::bind_env(listener.name(), &handle)?;

    let (width, height) = size.dimensions();
    let attrs = Window::default_attributes()
        .with_inner_size(LogicalSize::new(f64::from(width), f64::from(height)))
        .with_title(format!("Qtile ({})", listener.name()))
        .with_visible(true);
    let (backend, winit_events) = winit::init_from_attributes::<GlesRenderer>(attrs)
        .map_err(|err| format!("failed to open nested window: {err:?}"))?;
    handle
        .insert_source(WinitSource::new(winit_events), |event, _, state| {
            record_winit(&mut state.loop_state, event);
        })
        .map_err(|err| err.error)?;

    let child_env = display::child_env(listener.name(), &runtime);
    run_loop(
        events,
        Sockets { listener, ipc },
        backend,
        Session {
            size,
            core,
            keys,
            gestures,
            general,
            inputs,
            wayland,
            idle_timers,
            child_env,
            config_path: Some(config_path),
            log: display::debug_log(),
        },
        ready,
    )
}

#[cfg(test)]
pub(crate) mod tests;
