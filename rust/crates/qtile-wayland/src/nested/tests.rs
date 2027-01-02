#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::{
    Backend, Presenter, Session, Sockets, WinitPump, WinitSource, record_winit, resolve_parent,
    run_loop,
};
use crate::{
    display::{
        self, LoopState, State, step,
        tests::{Harness, Probe},
    },
    ipc::IpcRuntime,
    render::Scene,
    seat::SeatEvent,
    shm,
    spawn::ChildEnv,
    windows::Windows,
};
use calloop::{
    EventLoop, EventSource, LoopHandle, Poll, PostAction, Readiness, Token, TokenFactory, channel,
    ping,
};
use qtile_core::{
    Core, OutputSize, WindowId,
    keys::KeyMatcher,
    layout::{Layout, Placement},
};
use qtile_ipc::{
    Reply, Request, Status, call,
    events::{EventKind, EventMessage, SubscriberHub, subscribe_stream},
    server::{self, ServerConfig},
};
use rustix::fs::{MemfdFlags, memfd_create};
use serde_json::{Value, json};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, ExportMem, Offscreen, element::RenderElementStates, pixman::PixmanRenderer,
        },
        winit::WinitEvent,
    },
    reexports::{
        pixman::Image,
        wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel},
        wayland_server::{Display, protocol::wl_shm as srv_shm},
        winit::platform::pump_events::PumpStatus,
    },
    utils::{Physical, Rectangle, Transform},
};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    env,
    error::Error,
    fs::{self, DirBuilder, File},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::{
            fs::{DirBuilderExt, MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum,
    backend::WaylandError,
    protocol::{wl_buffer, wl_callback, wl_output, wl_registry, wl_shm, wl_shm_pool, wl_surface},
};

const FORMAT: Fourcc = Fourcc::Argb8888;
const RED: u32 = 0xffff_0000;
const GREEN: u32 = 0xff00_ff00;

// Serialize process-global umask swaps in display::listen_in across parallel test threads.
pub(crate) static UMASK_LOCK: Mutex<()> = Mutex::new(());

fn listen_locked(
    runtime: &Path,
    skip: Option<&Path>,
) -> Result<display::BoundSocket, Box<dyn Error>> {
    let _guard = UMASK_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    display::listen_in(runtime, skip)
}

fn bind_ipc_locked(
    display: &str,
    cache: &Path,
    handle: &LoopHandle<'static, State>,
) -> Result<(IpcRuntime<'static, State>, PathBuf, PathBuf), Box<dyn Error>> {
    let path = server::socket_path(display, Some(cache.as_os_str()), None)?;
    let lock = cache
        .join("qtile")
        .join(format!("qtilesocket.{display}.lock"));
    let _guard = UMASK_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let ipc = IpcRuntime::bind(
        path.clone(),
        ServerConfig::default(),
        SubscriberHub::new(),
        handle,
    )?;
    Ok((ipc, path, lock))
}

fn ipc_wire(path: &Path, wire: Value) -> (Status, Value) {
    let stream = UnixStream::connect(path).unwrap();
    let req: Request = serde_json::from_value(wire).unwrap();
    let Reply(status, value) = call(&stream, &req, Duration::from_secs(2)).unwrap();
    (status, value)
}

fn ipc_call(path: &Path, name: &str) -> (Status, Value) {
    ipc_wire(path, json!([[], name, [], {}, true]))
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = env::temp_dir();
        let pid = std::process::id();
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("qn-{pid}-{id}"));
            match DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
                    return Ok(Self(path));
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Log {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

type Submit = ((i32, i32), Vec<Rectangle<i32, Physical>>);

struct Shared {
    size: (i32, i32),
    binds: usize,
    age_queries: usize,
    redraw_requests: usize,
    submits: Vec<Submit>,
    submit_tx: Option<mpsc::Sender<(i32, i32)>>,
    redraw_tx: Option<mpsc::Sender<()>>,
}

struct FakeBackend {
    renderer: PixmanRenderer,
    buffer: Image<'static, 'static>,
    buf_size: (i32, i32),
    formats: Vec<srv_shm::Format>,
    fail_bind: bool,
    shared: Arc<Mutex<Shared>>,
}

impl FakeBackend {
    fn new(size: (i32, i32), formats: Vec<srv_shm::Format>) -> (Self, Arc<Mutex<Shared>>) {
        let mut renderer = PixmanRenderer::new().unwrap();
        let buffer = renderer.create_buffer(FORMAT, size.into()).unwrap();
        let shared = Arc::new(Mutex::new(Shared {
            size,
            binds: 0,
            age_queries: 0,
            redraw_requests: 0,
            submits: Vec::new(),
            submit_tx: None,
            redraw_tx: None,
        }));
        let backend = Self {
            renderer,
            buffer,
            buf_size: size,
            formats,
            fail_bind: false,
            shared: Arc::clone(&shared),
        };
        (backend, shared)
    }

    fn pixel(&mut self, x: i32, y: i32) -> u32 {
        let target = self.renderer.bind(&mut self.buffer).unwrap();
        let point = Rectangle::new((x, y).into(), (1, 1).into());
        let mapping = self
            .renderer
            .copy_framebuffer(&target, point, FORMAT)
            .unwrap();
        let bytes = self.renderer.map_texture(&mapping).unwrap();
        u32::from_le_bytes(bytes.get(..4).unwrap().try_into().unwrap())
    }
}

impl Backend for FakeBackend {
    const TRANSFORM: Transform = Transform::Normal;

    fn window_size(&self) -> (i32, i32) {
        self.shared.lock().unwrap().size
    }

    fn shm_formats(&mut self) -> Vec<srv_shm::Format> {
        self.formats.clone()
    }

    fn buffer_age(&self) -> usize {
        self.shared.lock().unwrap().age_queries += 1;
        1
    }

    fn draw(
        &mut self,
        scene: &mut Scene,
        age: usize,
        windows: &Windows,
        cursor: Option<(
            &mut crate::cursor::CursorState,
            smithay::utils::Point<f64, smithay::utils::Logical>,
        )>,
        drag_icon: Option<(
            &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
            smithay::utils::Point<f64, smithay::utils::Logical>,
        )>,
        lock: Option<crate::render::LockView<'_>>,
    ) -> Result<(bool, RenderElementStates), Box<dyn Error>> {
        let size = {
            let mut s = self.shared.lock().unwrap();
            s.binds += 1;
            s.size
        };
        if self.fail_bind {
            return Err("simulated bind failure".into());
        }
        if self.buf_size != size {
            self.buffer = self.renderer.create_buffer(FORMAT, size.into())?;
            self.buf_size = size;
        }
        let mut target = self.renderer.bind(&mut self.buffer)?;
        Ok(scene.render_with_x11(
            &mut self.renderer,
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
        let mut s = self.shared.lock().unwrap();
        s.submits.push((self.buf_size, damage.to_vec()));
        if let Some(tx) = &s.submit_tx {
            let _ = tx.send(self.buf_size);
        }
        Ok(())
    }

    fn request_redraw(&self) {
        let mut s = self.shared.lock().unwrap();
        s.redraw_requests += 1;
        if let Some(tx) = &s.redraw_tx {
            let _ = tx.send(());
        }
    }
}

#[derive(Default)]
struct OutputProbe {
    output: Option<wl_output::WlOutput>,
    model: String,
    events: Vec<String>,
    formats: HashSet<wl_shm::Format>,
    syncs: usize,
}

impl Dispatch<wl_registry::WlRegistry, ()> for OutputProbe {
    fn event(
        state: &mut Self,
        reg: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_output" => state.output = Some(reg.bind(name, version.min(4), qh, ())),
                "wl_shm" => {
                    let _: wl_shm::WlShm = reg.bind(name, 1, qh, ());
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for OutputProbe {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Geometry { model, .. } => state.model = model,
            wl_output::Event::Mode { width, height, .. } => {
                state.events.push(format!("mode:{width}x{height}"));
            }
            wl_output::Event::Done => state.events.push("done".into()),
            _ => {}
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for OutputProbe {
    fn event(
        state: &mut Self,
        _: &wl_shm::WlShm,
        event: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_shm::Event::Format {
            format: WEnum::Value(fmt),
        } = event
        {
            state.formats.insert(fmt);
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for OutputProbe {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.syncs += 1;
        }
    }
}

struct OutputClient {
    conn: Connection,
    queue: EventQueue<OutputProbe>,
    qh: QueueHandle<OutputProbe>,
    probe: OutputProbe,
}

impl OutputClient {
    fn connect(display: &mut Display<State>, state: &mut State) -> Result<Self, Box<dyn Error>> {
        let (srv, cli) = UnixStream::pair()?;
        state.insert_peer(&mut display.handle(), srv)?;
        let conn = Connection::from_socket(cli)?;
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut client = Self {
            conn,
            queue,
            qh,
            probe: OutputProbe::default(),
        };
        client.sync(display, state)?;
        client.sync(display, state)?;
        Ok(client)
    }

    fn sync(
        &mut self,
        display: &mut Display<State>,
        state: &mut State,
    ) -> Result<(), Box<dyn Error>> {
        let before = self.probe.syncs;
        self.conn.display().sync(&self.qh, ());
        self.queue.flush()?;
        step(display, state)?;
        self.queue.dispatch_pending(&mut self.probe)?;
        if let Some(guard) = self.queue.prepare_read() {
            guard.read()?;
        }
        self.queue.dispatch_pending(&mut self.probe)?;
        assert_eq!(self.probe.syncs, before + 1);
        Ok(())
    }
}

fn make_buf(
    h: &Harness,
    w: i32,
    h_px: i32,
    pixels: &[u32],
    id: u32,
) -> (wl_shm_pool::WlShmPool, wl_buffer::WlBuffer) {
    let mut file = File::from(memfd_create(c"qtile-nested-shm", MemfdFlags::CLOEXEC).unwrap());
    let mut bytes = Vec::with_capacity(pixels.len() * 4);
    for &px in pixels {
        bytes.extend_from_slice(&px.to_le_bytes());
    }
    file.write_all(&bytes).unwrap();
    let len = i32::try_from(bytes.len()).unwrap();
    let pool = h
        .probe
        .shm
        .as_ref()
        .unwrap()
        .create_pool(file.as_fd(), len, &h.qh, ());
    let buf = pool.create_buffer(0, w, h_px, w * 4, wl_shm::Format::Argb8888, &h.qh, id);
    (pool, buf)
}

fn map_toplevel(
    h: &mut Harness,
    display: &mut Display<State>,
    state: &mut State,
    buf: &wl_buffer::WlBuffer,
) -> Result<
    (
        wl_surface::WlSurface,
        xdg_surface::XdgSurface,
        xdg_toplevel::XdgToplevel,
    ),
    Box<dyn Error>,
> {
    let wl = h
        .probe
        .compositor
        .as_ref()
        .unwrap()
        .create_surface(&h.qh, ());
    let xdg = h
        .probe
        .wm_base
        .as_ref()
        .unwrap()
        .get_xdg_surface(&wl, &h.qh, ());
    let top = xdg.get_toplevel(&h.qh, ());
    wl.commit();
    h.sync(display, state)?;
    xdg.ack_configure(*h.probe.serials.last().unwrap());
    wl.attach(Some(buf), 0, 0);
    wl.damage_buffer(0, 0, i32::MAX, i32::MAX);
    let _ = wl.frame(&h.qh, 1);
    wl.commit();
    h.sync(display, state)?;
    Ok((wl, xdg, top))
}

#[test]
fn resize_minimize_restore_and_damage_redraw() -> Result<(), Box<dyn Error>> {
    let size = OutputSize::new(16, 12).unwrap();
    let mut display = Display::<State>::new()?;
    let gles_formats = vec![
        srv_shm::Format::Abgr8888,
        srv_shm::Format::Abgr2101010,
        srv_shm::Format::Abgr16161616f,
    ];
    let shm_state = shm::init_with(&display.handle(), &gles_formats)?;
    let mut state = State::new_nested(
        &display.handle(),
        "qtile-1".into(),
        size,
        Core::new(size),
        shm_state,
        None,
    )?;
    let (mut backend, shared) = FakeBackend::new((16, 12), gles_formats);
    let mut presenter = Presenter::new(size, FakeBackend::TRANSFORM);

    // SHM formats reflect the Pixman and live GLES intersection plus mandatory formats.
    let mut out = OutputClient::connect(&mut display, &mut state)?;
    assert_eq!(out.probe.model, "Nested");
    assert_eq!(out.probe.events, ["mode:16x12", "done"]);
    let mut expected_formats = HashSet::from([
        wl_shm::Format::Argb8888,
        wl_shm::Format::Xrgb8888,
        wl_shm::Format::Abgr8888,
    ]);
    #[cfg(target_endian = "little")]
    expected_formats.insert(wl_shm::Format::Abgr2101010);
    assert_eq!(out.probe.formats, expected_formats);

    // Map a toplevel with a distinct top row (green) and red body.
    let mut client = Harness::connect(&mut display, &mut state)?;
    let mut pixels = vec![RED; 16 * 12];
    for px in pixels.iter_mut().take(16) {
        *px = GREEN;
    }
    let (_p1, b1) = make_buf(&client, 16, 12, &pixels, 1);
    let (wl, _xdg, _top) = map_toplevel(&mut client, &mut display, &mut state, &b1)?;
    let id = WindowId(1);

    assert!(presenter.present(&mut backend, &mut state, true)?);
    client.sync(&mut display, &mut state)?;
    assert_eq!(client.probe.frames, [1]);
    assert_eq!(backend.pixel(0, 0), GREEN);
    assert_eq!(backend.pixel(0, 11), RED);
    assert_eq!(shared.lock().unwrap().age_queries, 0);

    // Idle call skips bind; damage-less dirty commit skips submit and still fires callbacks.
    let binds = shared.lock().unwrap().binds;
    assert!(!presenter.present(&mut backend, &mut state, false)?);
    assert_eq!(shared.lock().unwrap().binds, binds);
    let _ = wl.frame(&client.qh, 2);
    wl.commit();
    client.sync(&mut display, &mut state)?;
    let submits = shared.lock().unwrap().submits.len();
    assert!(!presenter.present(&mut backend, &mut state, false)?);
    client.sync(&mut display, &mut state)?;
    assert_eq!(shared.lock().unwrap().submits.len(), submits);
    assert_eq!(shared.lock().unwrap().age_queries, 1);
    assert_eq!(client.probe.frames, [1, 2]);

    // Partial damage redraws and submits only the damaged region.
    *pixels.get_mut(16 * 5 + 4).unwrap() = GREEN;
    let (_p2, b2) = make_buf(&client, 16, 12, &pixels, 2);
    wl.attach(Some(&b2), 0, 0);
    wl.damage_buffer(4, 5, 1, 1);
    wl.commit();
    client.sync(&mut display, &mut state)?;
    assert!(presenter.present(&mut backend, &mut state, false)?);
    assert_eq!(backend.pixel(4, 5), GREEN);
    {
        let s = shared.lock().unwrap();
        let (sz, dmg) = s.submits.last().unwrap();
        assert_eq!(*sz, (16, 12));
        assert_eq!(
            dmg.as_slice(),
            [Rectangle::new((4, 5).into(), (1, 1).into())]
        );
    }

    // Repeated resize updates Core, XDG configure, wl_output, and redraws without querying age.
    client.probe.trace.clear();
    out.probe.events.clear();
    let age_before = shared.lock().unwrap().age_queries;
    for next in [(24, 18), (10, 8)] {
        shared.lock().unwrap().size = next;
        assert!(presenter.resize(next, &mut state));
        assert!(presenter.present(&mut backend, &mut state, false)?);
        let expected = Placement {
            x: 0,
            y: 0,
            border: 0,
            size: OutputSize::new(next.0, next.1).unwrap(),
        };
        assert_eq!(state.core.placement(id), Some((expected, true)));
        let s = shared.lock().unwrap();
        assert_eq!(s.age_queries, age_before);
        assert_eq!(
            s.submits.last().unwrap(),
            &(next, vec![Rectangle::from_size(next.into())])
        );
    }
    assert!(!presenter.resize((10, 8), &mut state));
    client.sync(&mut display, &mut state)?;
    out.sync(&mut display, &mut state)?;
    assert_eq!(
        client.probe.trace,
        ["top:24x18:true", "cfg", "top:10x8:true", "cfg"]
    );
    assert_eq!(
        out.probe.events,
        ["mode:24x18", "done", "mode:10x8", "done"]
    );

    // Late wl_output binds receive the resized mode; releasing stays clean for existing clients.
    let mut late = OutputClient::connect(&mut display, &mut state)?;
    assert_eq!(late.probe.events, ["mode:10x8", "done"]);
    assert_eq!(state.outputs.entries().len(), 1);
    late.probe.output.take().unwrap().release();
    late.sync(&mut display, &mut state)?;
    assert_eq!(state.outputs.entries().len(), 1);

    // Zero or invalid sizes pause rendering without touching Core, outputs, or queued frames.
    out.probe.events.clear();
    client.probe.trace.clear();
    let (binds_before, submits_before) = {
        let s = shared.lock().unwrap();
        (s.binds, s.submits.len())
    };
    let _ = wl.frame(&client.qh, 3);
    wl.commit();
    client.sync(&mut display, &mut state)?;
    for invalid in [(0, 0), (0, 8), (10, 0), (-1, 8), (i32::MAX, 1)] {
        assert!(!presenter.resize(invalid, &mut state));
        assert!(!presenter.present(&mut backend, &mut state, true)?);
    }
    assert!(state.dirty);
    let kept = Placement {
        x: 0,
        y: 0,
        border: 0,
        size: OutputSize::new(10, 8).unwrap(),
    };
    assert_eq!(state.core.placement(id), Some((kept, true)));
    {
        let s = shared.lock().unwrap();
        assert_eq!((s.binds, s.submits.len()), (binds_before, submits_before));
    }
    client.sync(&mut display, &mut state)?;
    out.sync(&mut display, &mut state)?;
    assert_eq!(client.probe.frames, [1, 2]);
    assert!(client.probe.trace.is_empty() && out.probe.events.is_empty());

    // Restoring to the same valid size resumes with a full redraw and delivers held callbacks.
    assert!(presenter.resize((10, 8), &mut state));
    assert!(presenter.present(&mut backend, &mut state, false)?);
    client.sync(&mut display, &mut state)?;
    out.sync(&mut display, &mut state)?;
    assert_eq!(client.probe.frames, [1, 2, 3]);
    assert!(out.probe.events.is_empty());
    assert_eq!(shared.lock().unwrap().submits.len(), submits_before + 1);

    // Flipped180 puts the top row (green) at the bottom row for bottom-left EGL surfaces.
    let mut flipped = Scene::with_transform(OutputSize::new(10, 8).unwrap(), Transform::Flipped180);
    {
        let mut target = backend.renderer.bind(&mut backend.buffer)?;
        let (damaged, shown) = flipped.render(
            &mut backend.renderer,
            &mut target,
            0,
            &state.windows,
            None,
            |_, _| true,
        )?;
        assert!(damaged);
        assert!(
            state
                .windows
                .visible_top_down()
                .all(|w| shown.element_was_presented(w.surface))
        );
    }
    assert_eq!(backend.pixel(0, 0), RED);
    assert_eq!(backend.pixel(0, 7), GREEN);
    Ok(())
}

#[test]
fn bind_failure_cleans_up_without_readiness_and_preserves_parent() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let rt = dir.path();
    assert!(resolve_parent(rt, None, None).is_err());
    assert!(resolve_parent(rt, Some(""), Some("")).is_err());
    assert!(resolve_parent(rt, Some("missing"), None).is_err());
    let regular_path = rt.join("regular");
    fs::write(&regular_path, "not a socket")?;
    assert!(resolve_parent(rt, Some("regular"), None).is_err());
    let regular = File::open(&regular_path)?;
    for bad in [
        "abc".to_owned(),
        "-1".to_owned(),
        i32::MAX.to_string(),
        regular.as_raw_fd().to_string(),
    ] {
        assert!(resolve_parent(rt, None, Some(&bad)).is_err(), "{bad}");
    }
    let (sock_a, _sock_b) = UnixStream::pair()?;
    let sock_fd = sock_a.as_raw_fd().to_string();
    assert_eq!(resolve_parent(rt, None, Some(&sock_fd))?, None);
    assert_eq!(
        resolve_parent(rt, Some("qtile-1"), Some(&sock_fd))?,
        Some(PathBuf::from("qtile-1"))
    );

    // Skip the parent display name even if it is not yet present on disk.
    let skipped = listen_locked(rt, Some(Path::new("qtile-1")))?;
    assert_eq!(skipped.name(), "qtile-2");
    drop(skipped);

    let parent_path = rt.join("wayland-1");
    let _parent = UnixListener::bind(&parent_path)?;
    assert_eq!(
        resolve_parent(rt, Some("wayland-1"), None)?,
        Some(PathBuf::from("wayland-1"))
    );

    // Bind failure or invalid initial size drops the owned child socket and lock without readiness.
    let size = OutputSize::new(12, 10).unwrap();
    let cache = TempDir::new()?;
    for (fail_bind, init_size, needle) in [
        (true, (12, 10), "simulated bind failure"),
        (false, (32768, 32768), "initial nested window size"),
    ] {
        let listener = listen_locked(rt, Some(Path::new("wayland-1")))?;
        assert_eq!(listener.name(), "qtile-1");
        let (mut backend, shared) = FakeBackend::new((12, 10), vec![]);
        backend.fail_bind = fail_bind;
        shared.lock().unwrap().size = init_size;
        let events = EventLoop::<State>::try_new()?;
        let (ipc, ipc_sock, ipc_lock) =
            bind_ipc_locked(listener.name(), cache.path(), &events.handle())?;
        let mut ready = Vec::new();
        let err = run_loop(
            events,
            Sockets { listener, ipc },
            backend,
            Session {
                size,
                core: Core::new(size),
                keys: KeyMatcher::default(),
                gestures: Vec::new(),
                general: qtile_config::GeneralConfig::default(),
                inputs: BTreeMap::new(),
                wayland: qtile_config::WaylandConfig::default(),
                idle_timers: Vec::new(),
                child_env: ChildEnv {
                    wayland_display: "qtile-1".into(),
                    xdg_cache_home: None,
                    xdg_runtime_dir: Some(rt.to_path_buf()),
                },
                config_path: None,
                log: None,
            },
            &mut ready,
        )
        .unwrap_err();
        assert!(err.to_string().contains(needle), "{err}");
        assert!(ready.is_empty());
        assert!(!rt.join("qtile-1").exists() && !rt.join("qtile-1.lock").exists());
        assert!(
            fs::symlink_metadata(&ipc_sock).is_err() && fs::symlink_metadata(&ipc_lock).is_err()
        );
        UnixStream::connect(&parent_path)?;
    }

    // Exhausted child slots leave the live qtile-1 parent socket and no lock files behind.
    let live = rt.join("qtile-1");
    let _live_owner = UnixListener::bind(&live)?;
    for i in 2..=32 {
        fs::write(rt.join(format!("qtile-{i}")), "occupied")?;
    }
    let err = match listen_locked(rt, Some(Path::new("qtile-1"))) {
        Ok(_) => return Err("expected socket exhaustion".into()),
        Err(err) => err,
    };
    assert!(err.to_string().contains("no free display"), "{err}");
    UnixStream::connect(&live)?;
    assert!(!rt.join("qtile-1.lock").exists());
    Ok(())
}

struct ReadyPipe {
    buf: Vec<u8>,
    tx: mpsc::Sender<String>,
}

impl Write for ReadyPipe {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        let _ = self
            .tx
            .send(String::from_utf8_lossy(&self.buf).into_owned());
        Ok(())
    }
}

struct CloseGuard(channel::Sender<(WinitEvent, Option<mpsc::Sender<()>>)>);

impl Drop for CloseGuard {
    fn drop(&mut self) {
        let _ = self.0.send((WinitEvent::CloseRequested, None));
    }
}

#[test]
fn event_loop_handles_resize_redraw_and_orderly_close() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let rt = dir.path().to_path_buf();
    let parent_path = rt.join("wayland-1");
    let _parent = UnixListener::bind(&parent_path)?;

    let size = OutputSize::new(12, 10).unwrap();
    let listener = listen_locked(&rt, Some(Path::new("wayland-1")))?;
    let (backend, shared) = FakeBackend::new((12, 10), vec![]);
    let (submit_tx, submit_rx) = mpsc::channel();
    let (redraw_tx, redraw_rx) = mpsc::channel();
    {
        let mut s = shared.lock().unwrap();
        s.submit_tx = Some(submit_tx);
        s.redraw_tx = Some(redraw_tx);
    }

    let events = EventLoop::<State>::try_new()?;
    let cache = TempDir::new()?;
    let (ipc, ipc_sock, ipc_lock) =
        bind_ipc_locked(listener.name(), cache.path(), &events.handle())?;
    let (ev_tx, ev_rx) = channel::channel::<(WinitEvent, Option<mpsc::Sender<()>>)>();
    events
        .handle()
        .insert_source(ev_rx, |msg, _, state| {
            if let channel::Event::Msg((event, ack)) = msg {
                record_winit(&mut state.loop_state, event);
                if let Some(ack) = ack {
                    let _ = ack.send(());
                }
            }
        })
        .map_err(|err| err.error)?;
    // A separate ping fires only on a later poll, after run_loop finishes the prior iteration.
    let (barrier, barrier_src) = ping::make_ping()?;
    let (barrier_tx, barrier_rx) = mpsc::channel();
    events
        .handle()
        .insert_source(barrier_src, move |(), &mut (), _| {
            let _ = barrier_tx.send(());
        })
        .map_err(|err| err.error)?;

    let (ready_tx, ready_rx) = mpsc::channel();
    let log = Log::default();
    let driver_shared = Arc::clone(&shared);
    let driver_rt = rt.clone();
    let driver_ipc = ipc_sock.clone();
    let driver_ipc_lock = ipc_lock.clone();
    let driver = thread::spawn(move || {
        let guard = CloseGuard(ev_tx);
        let timeout = Duration::from_secs(2);
        let send_step = |event: WinitEvent| {
            let (ack_tx, ack_rx) = mpsc::channel();
            guard.0.send((event, Some(ack_tx))).unwrap();
            ack_rx.recv_timeout(timeout).unwrap();
            barrier.ping();
            barrier_rx.recv_timeout(timeout).unwrap();
        };
        let resized = |w, h, scale_factor| WinitEvent::Resized {
            size: (w, h).into(),
            scale_factor,
        };

        assert_eq!(ready_rx.recv_timeout(timeout).unwrap(), "qtile-1\n");
        assert_eq!(submit_rx.recv_timeout(timeout).unwrap(), (12, 10));
        let sock = driver_rt.join("qtile-1");
        assert_eq!(fs::metadata(&sock).unwrap().mode() & 0o777, 0o600);
        assert!(driver_rt.join("qtile-1.lock").exists());
        assert_eq!(
            fs::symlink_metadata(&driver_ipc).unwrap().mode() & 0o777,
            0o600
        );
        assert!(fs::symlink_metadata(&driver_ipc_lock).is_ok());

        let sub_stream = UnixStream::connect(&driver_ipc).unwrap();
        sub_stream.set_read_timeout(Some(timeout)).unwrap();
        let mut sub = subscribe_stream(
            sub_stream,
            &[
                EventKind::ClientManaged,
                EventKind::ClientFocus,
                EventKind::ClientKilled,
                EventKind::LayoutChange,
            ],
            timeout,
        )
        .unwrap();

        // Map one real toplevel over the nested child socket and flush its initial redraw.
        let conn = Connection::from_socket(UnixStream::connect(&sock).unwrap()).unwrap();
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let mut probe = Probe::default();
        conn.display().get_registry(&qh, ());
        queue.roundtrip(&mut probe).unwrap();
        let mut shm_file =
            File::from(memfd_create(c"qtile-loop-shm", MemfdFlags::CLOEXEC).unwrap());
        shm_file.write_all(&RED.to_le_bytes()).unwrap();
        let pool = probe
            .shm
            .as_ref()
            .unwrap()
            .create_pool(shm_file.as_fd(), 4, &qh, ());
        let buf = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, &qh, 1);
        let _kb = probe.seat.as_ref().unwrap().get_keyboard(&qh, ());
        let wl = probe.compositor.as_ref().unwrap().create_surface(&qh, ());
        let xdg = probe
            .wm_base
            .as_ref()
            .unwrap()
            .get_xdg_surface(&wl, &qh, ());
        let top = xdg.get_toplevel(&qh, ());
        top.set_title("one".into());
        wl.commit();
        queue.roundtrip(&mut probe).unwrap();
        xdg.ack_configure(*probe.serials.last().unwrap());
        wl.attach(Some(&buf), 0, 0);
        wl.damage_buffer(0, 0, 1, 1);
        wl.commit();
        queue.roundtrip(&mut probe).unwrap();
        redraw_rx.recv_timeout(timeout).unwrap();
        guard.0.send((WinitEvent::Redraw, None)).unwrap();
        assert_eq!(submit_rx.recv_timeout(timeout).unwrap(), (12, 10));

        // Hold a partial IPC request open across queries, resize, redraw, minimize, and restore.
        let mut stalled = UnixStream::connect(&driver_ipc).unwrap();
        stalled.set_read_timeout(Some(timeout)).unwrap();
        stalled.write_all(b"[[], \"stat").unwrap();
        assert_eq!(
            ipc_call(&driver_ipc, "status"),
            (Status::Success, json!("OK"))
        );
        assert_eq!(
            ipc_call(&driver_ipc, "windows"),
            (
                Status::Success,
                json!([{"id": 1, "name": "one", "group": "a", "x": 0, "y": 0, "width": 12, "height": 10, "visible": true}]),
            )
        );
        assert_eq!(driver_shared.lock().unwrap().redraw_requests, 1);

        // Resized waits for Redraw and arms request_redraw only once across dirty ticks.
        driver_shared.lock().unwrap().size = (18, 12);
        send_step(resized(18, 12, 1.0));
        redraw_rx.recv_timeout(timeout).unwrap();
        driver_shared.lock().unwrap().size = (20, 14);
        send_step(resized(20, 14, 2.0));
        assert_eq!(driver_shared.lock().unwrap().redraw_requests, 2);
        assert_eq!(driver_shared.lock().unwrap().binds, 2);
        assert!(submit_rx.try_recv().is_err());
        guard.0.send((WinitEvent::Redraw, None)).unwrap();
        assert_eq!(submit_rx.recv_timeout(timeout).unwrap(), (20, 14));
        assert_eq!(
            ipc_call(&driver_ipc, "windows"),
            (
                Status::Success,
                json!([{"id": 1, "name": "one", "group": "a", "x": 0, "y": 0, "width": 20, "height": 14, "visible": true}]),
            )
        );

        // Parent-initiated redraw commits even when no child surface is dirty.
        guard.0.send((WinitEvent::Redraw, None)).unwrap();
        assert_eq!(submit_rx.recv_timeout(timeout).unwrap(), (20, 14));
        assert_eq!(driver_shared.lock().unwrap().redraw_requests, 2);

        // Minimize pauses binds across separate dispatches; restore re-arms and waits for Redraw.
        let binds = driver_shared.lock().unwrap().binds;
        driver_shared.lock().unwrap().size = (0, 0);
        send_step(resized(0, 0, 1.0));
        send_step(WinitEvent::Redraw);
        send_step(WinitEvent::Focus(false));
        assert_eq!(
            ipc_call(&driver_ipc, "status"),
            (Status::Success, json!("OK"))
        );
        assert_eq!(driver_shared.lock().unwrap().binds, binds);
        assert_eq!(driver_shared.lock().unwrap().redraw_requests, 2);
        assert!(submit_rx.try_recv().is_err());

        driver_shared.lock().unwrap().size = (20, 14);
        send_step(resized(20, 14, 1.0));
        redraw_rx.recv_timeout(timeout).unwrap();
        assert!(submit_rx.try_recv().is_err());
        guard.0.send((WinitEvent::Redraw, None)).unwrap();
        assert_eq!(submit_rx.recv_timeout(timeout).unwrap(), (20, 14));

        // A damage-less dirty commit still forces a commit on Redraw for coalesced configures.
        let binds_before = driver_shared.lock().unwrap().binds;
        let _ = wl.frame(&qh, 1);
        wl.commit();
        queue.roundtrip(&mut probe).unwrap();
        redraw_rx.recv_timeout(timeout).unwrap();
        guard.0.send((WinitEvent::Redraw, None)).unwrap();
        assert_eq!(submit_rx.recv_timeout(timeout).unwrap(), (20, 14));
        // Clean probe (age 1) plus forced full commit (age 0).
        assert_eq!(driver_shared.lock().unwrap().binds, binds_before + 2);
        assert_eq!(driver_shared.lock().unwrap().redraw_requests, 4);
        queue.roundtrip(&mut probe).unwrap();
        assert_eq!(probe.frames, [1]);
        // Mutating IPC flushes configure and focus loss immediately and arms a redraw
        // without waiting for a parent Redraw event or a client sync roundtrip.
        probe.trace.clear();
        let redraws_before = driver_shared.lock().unwrap().redraw_requests;
        assert_eq!(
            ipc_wire(
                &driver_ipc,
                json!([[["window", null]], "togroup", ["b"], {}, true])
            ),
            (Status::Success, Value::Null)
        );
        let deadline = Instant::now() + timeout;
        while probe.trace.len() < 3 {
            assert!(Instant::now() < deadline, "nested IPC did not flush events");
            if let Some(read_guard) = queue.prepare_read() {
                match read_guard.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(err) => return Err(err.to_string()),
                }
            }
            queue.dispatch_pending(&mut probe).unwrap();
        }
        assert_eq!(probe.trace, ["top:20x14:false", "cfg", "leave"]);
        assert_eq!(
            ipc_call(&driver_ipc, "restart"),
            (
                Status::CommandError,
                json!("Backend does not support restarting: wayland")
            )
        );
        assert_eq!(
            ipc_call(&driver_ipc, "windows"),
            (
                Status::Success,
                json!([{"id": 1, "name": "one", "group": "b", "x": 0, "y": 0, "width": 20, "height": 14, "visible": false}]),
            )
        );
        redraw_rx.recv_timeout(timeout).unwrap();
        assert!(driver_shared.lock().unwrap().redraw_requests > redraws_before);
        assert_eq!(
            ipc_wire(
                &driver_ipc,
                json!([[["group", "b"]], "toscreen", [], {}, true])
            ),
            (Status::Success, Value::Null)
        );
        top.destroy();
        queue.roundtrip(&mut probe).unwrap();
        let got: Vec<EventMessage> = (0..7).map(|_| sub.next_event().unwrap().unwrap()).collect();
        let ev = |seq, event, window_id, group: Option<&str>, layout: Option<&str>| EventMessage {
            seq,
            event,
            window_id,
            group: group.map(Into::into),
            layout: layout.map(Into::into),
        };
        assert_eq!(
            got,
            vec![
                ev(1, EventKind::ClientManaged, Some(1), Some("a"), None),
                ev(2, EventKind::ClientFocus, Some(1), None, None),
                ev(3, EventKind::ClientFocus, None, None, None),
                ev(4, EventKind::ClientFocus, Some(1), None, None),
                ev(5, EventKind::LayoutChange, None, Some("b"), Some("max")),
                ev(6, EventKind::ClientKilled, Some(1), None, None),
                ev(7, EventKind::ClientFocus, None, None, None),
            ]
        );

        let (ack_tx, ack_rx) = mpsc::channel();
        guard
            .0
            .send((WinitEvent::CloseRequested, Some(ack_tx)))
            .unwrap();
        ack_rx.recv_timeout(timeout).unwrap();
        drop(guard);
        Ok((stalled, sub, conn))
    });

    let core = Core::with_groups(
        size,
        ["a", "b"].map(|name| (name.into(), vec![Layout::max(true, 0, [0; 4])], 0)),
    )
    .unwrap();
    let result = run_loop(
        events,
        Sockets { listener, ipc },
        backend,
        Session {
            size,
            core,
            keys: KeyMatcher::default(),
            gestures: Vec::new(),
            general: qtile_config::GeneralConfig::default(),
            inputs: BTreeMap::new(),
            wayland: qtile_config::WaylandConfig::default(),
            idle_timers: Vec::new(),
            child_env: ChildEnv {
                wayland_display: "qtile-1".into(),
                xdg_cache_home: None,
                xdg_runtime_dir: Some(rt.clone()),
            },
            config_path: None,
            log: Some(Box::new(log.clone())),
        },
        ReadyPipe {
            buf: Vec::new(),
            tx: ready_tx,
        },
    );
    let joined = driver.join();
    result?;
    let (mut stalled, mut sub, _conn) = joined.expect("driver thread panicked")?;

    assert_eq!(shared.lock().unwrap().binds, 7);
    assert_eq!(
        log.text(),
        "qtile: present 1 12x10\n\
         qtile: map 1\n\
         qtile: present 2 12x10\n\
         qtile: present 3 20x14\n\
         qtile: present 4 20x14\n\
         qtile: present 5 20x14\n\
         qtile: present 6 20x14\n\
         qtile: remove 1\n"
    );
    assert!(!rt.join("qtile-1").exists() && !rt.join("qtile-1.lock").exists());
    assert!(fs::symlink_metadata(&ipc_sock).is_err() && fs::symlink_metadata(&ipc_lock).is_err());
    assert_eq!(stalled.read(&mut [0u8; 1])?, 0);
    assert_eq!(sub.next_event()?, None);
    UnixStream::connect(&parent_path)?;
    let mut loop_state = LoopState::default();
    record_winit(&mut loop_state, WinitEvent::Focus(true));
    record_winit(&mut loop_state, WinitEvent::Focus(false));
    assert!(matches!(
        loop_state.input.as_slice(),
        [display::PendingInput::Seat(SeatEvent::FocusLost)]
    ));
    Ok(())
}

struct FakePump {
    ping: ping::PingSource,
    statuses: VecDeque<PumpStatus>,
    calls: Arc<AtomicU64>,
}

impl EventSource for FakePump {
    type Event = ();
    type Metadata = ();
    type Ret = ();
    type Error = io::Error;

    fn process_events<F>(&mut self, _: Readiness, _: Token, _: F) -> io::Result<PostAction>
    where
        F: FnMut((), &mut ()),
    {
        Ok(PostAction::Continue)
    }

    fn register(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.ping.register(poll, factory)
    }

    fn reregister(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.ping.reregister(poll, factory)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.ping.unregister(poll)
    }
}

impl WinitPump for FakePump {
    fn pump(&mut self, _: &mut dyn FnMut(WinitEvent)) -> PumpStatus {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.statuses.pop_front().unwrap_or(PumpStatus::Continue)
    }
}

#[test]
fn winit_source_stops_on_exit_zero_and_errors_on_nonzero() -> Result<(), Box<dyn Error>> {
    for (code, in_process_events) in [(0, false), (0, true), (42, false), (42, true)] {
        let (pinger, ping) = ping::make_ping()?;
        let mut statuses = VecDeque::new();
        if in_process_events {
            statuses.push_back(PumpStatus::Continue);
            pinger.ping();
        }
        statuses.push_back(PumpStatus::Exit(code));
        let expected_calls = statuses.len() as u64;
        let calls = Arc::new(AtomicU64::new(0));
        let mut events = EventLoop::<LoopState>::try_new()?;
        let source = WinitSource::new(FakePump {
            ping,
            statuses,
            calls: Arc::clone(&calls),
        });
        events
            .handle()
            .insert_source(source, |event, _, state| record_winit(state, event))
            .map_err(|err| err.error)?;
        let mut pending = LoopState::default();
        let first = events.dispatch(Some(Duration::from_secs(1)), &mut pending);
        if code == 0 {
            first?;
            assert!(pending.stop, "in_process_events={in_process_events}");
            events.dispatch(Some(Duration::ZERO), &mut pending)?;
        } else {
            let err = first.unwrap_err();
            assert!(err.to_string().contains("42"), "{err}");
            assert!(!pending.stop);
            assert!(events.dispatch(Some(Duration::ZERO), &mut pending).is_err());
        }
        assert_eq!(calls.load(Ordering::Relaxed), expected_calls);
    }
    Ok(())
}

#[test]
fn run_loop_applies_startup_input_rules_and_arms_repeat_timer() -> Result<(), Box<dyn Error>> {
    use qtile_config::InputConfig;
    use qtile_core::{
        command::Target,
        keys::{KeyAction, KeyCombo, Modifiers},
    };
    use smithay::{backend::input::KeyState, input::keyboard::Keycode};
    use std::num::NonZeroU32;

    let dir = TempDir::new()?;
    let cache = TempDir::new()?;
    let rt = dir.path().to_path_buf();
    let _parent = UnixListener::bind(rt.join("wayland-1"))?;
    let size = OutputSize::new(12, 10).unwrap();
    let listener = listen_locked(&rt, Some(Path::new("wayland-1")))?;
    let (backend, _) = FakeBackend::new((12, 10), vec![]);
    let events = EventLoop::<State>::try_new()?;
    let (ipc, _, _) = bind_ipc_locked(listener.name(), cache.path(), &events.handle())?;

    let (ready_tx, ready_rx) = mpsc::channel();
    let (probe_tx, probe_rx) = mpsc::channel();
    let (cmd_tx, cmd_rx) = channel::channel::<Option<(u32, bool)>>();
    events
        .handle()
        .insert_source(cmd_rx, move |msg, _, state| {
            let channel::Event::Msg(ev) = msg else {
                return;
            };
            match ev {
                Some((code, pressed)) => {
                    let ks = if pressed {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    };
                    crate::seat::handle_key(state, Keycode::new(code + 8), ks, 1);
                }
                None => {
                    let layouts = state
                        .seat
                        .seat
                        .get_keyboard()
                        .map(|kb| {
                            kb.with_xkb_state(state, |ctx| {
                                ctx.xkb().lock().unwrap().layouts().count()
                            })
                        })
                        .unwrap_or(0);
                    let _ = probe_tx.send((
                        state.seat.keyboard.repeat_info(),
                        layouts,
                        state.core.layout_index(),
                    ));
                }
            }
        })
        .map_err(|err| err.error)?;
    let (stop_tx, stop_rx) = channel::channel::<()>();
    events
        .handle()
        .insert_source(stop_rx, |_, _, state| state.loop_state.stop = true)
        .map_err(|err| err.error)?;

    let mut inputs = BTreeMap::new();
    inputs.insert(
        "type:keyboard".into(),
        InputConfig {
            kb_layout: Some("us,de".into()),
            kb_repeat_rate: 50,
            kb_repeat_delay: NonZeroU32::new(20).unwrap(),
            ..InputConfig::default()
        },
    );
    let cols = NonZeroU32::new(2).unwrap();
    let core = Core::with_groups(
        size,
        [(
            "a".into(),
            vec![
                Layout::max(true, 0, [0; 4]),
                Layout::columns(cols, 2, 0, [0; 4], [0; 4]),
            ],
            0,
        )],
    )
    .unwrap();
    let keys = KeyMatcher::new([(
        KeyCombo::new(Modifiers::CONTROL | Modifiers::MOD1, "space"),
        vec![KeyAction::Command {
            target: Target::Root,
            name: "next_layout".into(),
            args: Vec::new(),
            when_layouts: Vec::new(),
        }],
    )]);

    let driver = thread::spawn(move || -> Result<(), Box<dyn Error + Send + Sync>> {
        let timeout = Duration::from_secs(5);
        ready_rx.recv_timeout(timeout)?;
        cmd_tx.send(None)?;
        let (repeat, layouts, initial_idx) = probe_rx.recv_timeout(timeout)?;
        assert_eq!(repeat, (50, 20));
        assert_eq!(layouts, 2);
        for code in [29, 56, 57] {
            cmd_tx.send(Some((code, true)))?;
        }
        let mut last = initial_idx;
        let mut changes = 0usize;
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline && changes < 3 {
            thread::sleep(Duration::from_millis(12));
            cmd_tx.send(None)?;
            let (_, _, idx) = probe_rx.recv_timeout(timeout)?;
            if idx != last {
                last = idx;
                changes += 1;
            }
        }
        assert!(changes >= 3, "expected repeat timer ticks, got {changes}");
        cmd_tx.send(Some((57, false)))?;
        stop_tx.send(())?;
        Ok(())
    });

    let result = run_loop(
        events,
        Sockets { listener, ipc },
        backend,
        Session {
            size,
            core,
            keys,
            gestures: Vec::new(),
            general: qtile_config::GeneralConfig::default(),
            inputs,
            wayland: qtile_config::WaylandConfig::default(),
            idle_timers: Vec::new(),
            child_env: ChildEnv {
                wayland_display: "qtile-1".into(),
                xdg_cache_home: None,
                xdg_runtime_dir: Some(rt),
            },
            config_path: None,
            log: None,
        },
        ReadyPipe {
            buf: Vec::new(),
            tx: ready_tx,
        },
    );
    let joined = driver.join();
    result?;
    joined.expect("driver thread panicked").unwrap();
    Ok(())
}
