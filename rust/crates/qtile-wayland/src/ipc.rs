//! Non-blocking calloop integration for `qtile_ipc::server` and live command routing.
use crate::{display::State, xdg};
use calloop::{
    Dispatcher, Interest, LoopHandle, Mode, PostAction, RegistrationToken,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use qtile_core::{
    WindowId,
    command::{CommandError, ErrorKind, LayoutKey, TargetStep},
};
use qtile_ipc::{
    Reply, Request, Status,
    selectors::{LayoutSelector, TargetSelector, parse_selectors},
    server::{self, IpcServer, PeerId, PeerInterest, ServerConfig},
};
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    env,
    error::Error,
    mem,
    os::fd::OwnedFd,
    path::PathBuf,
    rc::Rc,
    time::Instant,
};

const MAX_PEERS_PER_TICK: usize = 16;
const MAX_ECHO_NAME_LEN: usize = 64;

#[derive(Default)]
struct Pending {
    accept: bool,
    ready: BTreeSet<PeerId>,
    sweep: bool,
}

struct PeerWatch<'l, D> {
    token: RegistrationToken,
    dispatcher: Dispatcher<'l, Generic<OwnedFd>, D>,
    interest: PeerInterest,
}

/// Live IPC server registered on a `calloop` event loop, reusable across backends.
pub(crate) struct IpcRuntime<'l, D> {
    server: IpcServer,
    handle: LoopHandle<'l, D>,
    pending: Rc<RefCell<Pending>>,
    listener: RegistrationToken,
    peers: BTreeMap<PeerId, PeerWatch<'l, D>>,
    timer: Option<(RegistrationToken, Instant)>,
    tick_budget: usize,
    cursor: Option<PeerId>,
}

impl<D> Drop for IpcRuntime<'_, D> {
    fn drop(&mut self) {
        if let Some((token, _)) = self.timer.take() {
            self.handle.remove(token);
        }
        for (_, watch) in mem::take(&mut self.peers) {
            self.handle.remove(watch.token);
        }
        self.handle.remove(self.listener);
    }
}

impl<'l, D: 'l> IpcRuntime<'l, D> {
    /// Bind `$XDG_CACHE_HOME/qtile/qtilesocket.<display>` (with `$HOME/.cache` fallback).
    pub(crate) fn bind_env(
        display: &str,
        handle: &LoopHandle<'l, D>,
    ) -> Result<Self, Box<dyn Error>> {
        let path = server::socket_path(
            display,
            env::var_os("XDG_CACHE_HOME").as_deref(),
            env::var_os("HOME").as_deref(),
        )?;
        Self::bind(path, ServerConfig::default(), handle)
    }

    /// Bind an explicit socket path and register its listener without arming a timer.
    pub(crate) fn bind(
        path: PathBuf,
        config: ServerConfig,
        handle: &LoopHandle<'l, D>,
    ) -> Result<Self, Box<dyn Error>> {
        let server = IpcServer::bind(path, config)?;
        // Watch a duplicate so calloop owns the polled fd independently of IpcServer.
        let fd = server.listener_fd().try_clone_to_owned()?;
        let pending = Rc::new(RefCell::new(Pending::default()));
        let wake = Rc::clone(&pending);
        let listener = handle
            .insert_source(
                Generic::new(fd, Interest::READ, Mode::Level),
                move |_, _, _| {
                    wake.borrow_mut().accept = true;
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|err| err.error)?;
        Ok(Self {
            server,
            handle: handle.clone(),
            pending,
            listener,
            peers: BTreeMap::new(),
            timer: None,
            tick_budget: config.max_io_bytes_per_tick,
            cursor: None,
        })
    }

    /// Service IPC readiness recorded by `EventLoop::dispatch`. Call outside dispatch callbacks.
    pub(crate) fn poll(
        &mut self,
        mut on_request: impl FnMut(Request) -> Reply,
    ) -> Result<(), Box<dyn Error>> {
        let pending = mem::take(&mut *self.pending.borrow_mut());
        if !pending.accept && pending.ready.is_empty() && !pending.sweep {
            return Ok(());
        }
        if pending.sweep {
            self.timer = None;
        }
        let now = Instant::now();
        let mut budget = self.tick_budget;
        let mut peers_left = MAX_PEERS_PER_TICK;
        let mut order: Vec<PeerId> = pending.ready.into_iter().collect();
        if let Some(last) = self.cursor {
            let split = order.partition_point(|&id| id <= last);
            order.rotate_left(split);
        }
        // Service ready peers and sweep idle ones first so closing peers free slots and fds.
        // Unserviced peers stay registered in Mode::Level and wake the next dispatch.
        for id in order {
            if budget == 0 || peers_left == 0 {
                break;
            }
            let before = budget;
            peers_left -= 1;
            let next = self
                .server
                .service_peer_budgeted(id, now, &mut budget, &mut on_request);
            self.sync_peer(id, next)?;
            if budget == before && self.server.is_pending_decode(id) {
                // Keep a deferred decode at the front so it gets a full budget next tick.
                self.cursor = id.0.checked_sub(1).map(PeerId);
                budget = 0;
                break;
            }
            self.cursor = Some(id);
        }
        if pending.sweep {
            for id in self.server.sweep_idle(now) {
                self.remove_peer(id);
            }
        }
        if pending.accept {
            // shortcut: propagates accept/dup EMFILE like the Wayland listener, add backoff in phase 2.
            for id in self.server.accept_pending(now)? {
                let next = if budget > 0 && peers_left > 0 {
                    peers_left -= 1;
                    self.server
                        .service_peer_budgeted(id, now, &mut budget, &mut on_request)
                } else {
                    PeerInterest::Read
                };
                self.sync_peer(id, next)?;
            }
        }
        self.sync_timer()?;
        Ok(())
    }

    fn sync_peer(&mut self, id: PeerId, next: PeerInterest) -> Result<(), Box<dyn Error>> {
        let interest = match next {
            PeerInterest::Read => Interest::READ,
            PeerInterest::Write => Interest::WRITE,
            PeerInterest::Closed => {
                self.remove_peer(id);
                return Ok(());
            }
        };
        if let Some(watch) = self.peers.get_mut(&id) {
            if watch.interest != next {
                watch.dispatcher.as_source_mut().interest = interest;
                self.handle.update(&watch.token)?;
                watch.interest = next;
            }
            return Ok(());
        }
        let Some(fd) = self.server.peer_fd(id) else {
            return Ok(());
        };
        let fd = fd.try_clone_to_owned()?;
        let wake = Rc::clone(&self.pending);
        let dispatcher =
            Dispatcher::new(Generic::new(fd, interest, Mode::Level), move |_, _, _| {
                wake.borrow_mut().ready.insert(id);
                Ok(PostAction::Continue)
            });
        let token = self.handle.register_dispatcher(dispatcher.clone())?;
        self.peers.insert(
            id,
            PeerWatch {
                token,
                dispatcher,
                interest: next,
            },
        );
        Ok(())
    }

    fn remove_peer(&mut self, id: PeerId) {
        if let Some(watch) = self.peers.remove(&id) {
            self.handle.remove(watch.token);
        }
    }

    fn sync_timer(&mut self) -> Result<(), calloop::Error> {
        let Some(deadline) = self.server.next_deadline() else {
            if let Some((token, _)) = self.timer.take() {
                self.handle.remove(token);
            }
            return Ok(());
        };
        if let Some((token, armed)) = self.timer {
            if armed <= deadline {
                return Ok(());
            }
            self.handle.remove(token);
            self.timer = None;
        }
        let wake = Rc::clone(&self.pending);
        let token = self
            .handle
            .insert_source(Timer::from_deadline(deadline), move |_, _, _| {
                wake.borrow_mut().sweep = true;
                TimeoutAction::Drop
            })
            .map_err(|err| err.error)?;
        self.timer = Some((token, deadline));
        Ok(())
    }
}

fn to_target_step(selector: TargetSelector) -> TargetStep {
    match selector {
        TargetSelector::Group(name) => TargetStep::Group(name),
        TargetSelector::Layout(key) => TargetStep::Layout(key.map(|k| match k {
            LayoutSelector::Index(i) => LayoutKey::Index(i),
            LayoutSelector::Name(name) => LayoutKey::Name(name),
        })),
        TargetSelector::Window(id) => TargetStep::Window(id.map(WindowId)),
        TargetSelector::Screen(idx) => TargetStep::Screen(idx),
    }
}

fn error_reply(err: CommandError) -> Reply {
    let status = match err.kind {
        ErrorKind::CommandError => Status::CommandError,
        ErrorKind::Exception => Status::Exception,
    };
    // Avoid echoing oversized untrusted names back over IPC.
    let message = match err.message.split_once(": ") {
        Some((prefix, detail)) if detail.len() > MAX_ECHO_NAME_LEN => prefix.to_owned(),
        _ => err.message,
    };
    Reply(status, Value::String(message))
}

/// Route one IPC request through `Core::dispatch` and apply its effects outside the reducer.
pub(crate) fn dispatch(state: &mut State, request: Request) -> Reply {
    let Request(selectors, name, args, kwargs, lifted) = request;
    let parsed = match parse_selectors(&selectors) {
        Ok(parsed) => parsed,
        Err(message) => return error_reply(CommandError::command(message)),
    };
    let steps: Vec<TargetStep> = parsed.into_iter().map(to_target_step).collect();
    let output = match state
        .core
        .resolve_target(&steps)
        .and_then(|target| state.core.dispatch(&target, &name, &args, &kwargs, lifted))
    {
        Ok(output) => output,
        Err(err) => return error_reply(err),
    };
    if !output.effects.is_empty() {
        xdg::apply(state, &output.effects);
    }
    Reply(Status::Success, output.value)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{
        display::tests::{Harness, Log, setup_with},
        headless::{
            Headless,
            tests::{Buf, solid_buf},
        },
        nested::tests::UMASK_LOCK,
        render::{BACKGROUND_ARGB, BORDER_FOCUS_ARGB, BORDER_NORMAL_ARGB},
    };
    use calloop::EventLoop;
    use qtile_core::{Core, OutputSize, WindowId, layout::Layout};
    use qtile_ipc::call;
    use serde_json::json;
    use smithay::reexports::{
        wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel},
        wayland_server::Display,
    };
    use std::{
        fs::{self, DirBuilder},
        io::{self, Read, Write},
        net::Shutdown,
        num::NonZeroU32,
        os::unix::{
            fs::{DirBuilderExt, MetadataExt},
            net::UnixStream,
        },
        sync::atomic::{AtomicU64, Ordering},
        time::Duration,
    };
    use wayland_client::protocol::wl_surface;

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    const WAIT: Duration = Duration::from_secs(2);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> io::Result<Self> {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!("qwl-ipc-{}-{id}", std::process::id()));
            let _guard = UMASK_LOCK.lock().unwrap_or_else(|err| err.into_inner());
            DirBuilder::new().mode(0o700).create(&dir)?;
            Ok(Self(dir))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct Mapped {
        _wl: wl_surface::WlSurface,
        _xdg: xdg_surface::XdgSurface,
        top: xdg_toplevel::XdgToplevel,
        _buf: Buf,
    }

    fn map_window(
        h: &mut Harness,
        display: &mut Display<State>,
        state: &mut State,
        title: &str,
        (w, h_px): (i32, i32),
        argb: u32,
    ) -> Result<Mapped, Box<dyn Error>> {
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
        top.set_title(title.into());
        let buf = solid_buf(h, w, h_px, argb, 1);
        wl.commit();
        h.sync(display, state)?;
        xdg.ack_configure(*h.probe.serials.last().unwrap());
        wl.attach(Some(&buf.wl), 0, 0);
        wl.damage_buffer(0, 0, i32::MAX, i32::MAX);
        wl.commit();
        h.sync(display, state)?;
        Ok(Mapped {
            _wl: wl,
            _xdg: xdg,
            top,
            _buf: buf,
        })
    }

    fn bind_locked<'l, D: 'l>(
        path: PathBuf,
        config: ServerConfig,
        handle: &LoopHandle<'l, D>,
    ) -> Result<IpcRuntime<'l, D>, Box<dyn Error>> {
        let _guard = UMASK_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        IpcRuntime::bind(path, config, handle)
    }

    fn rpc(path: &std::path::Path, req: Request) -> io::Result<(Status, Value)> {
        let stream = UnixStream::connect(path)?;
        let Reply(status, value) = call(&stream, &req, WAIT)?;
        Ok((status, value))
    }

    fn root_req(name: &str, args: Vec<Value>) -> Request {
        Request(Vec::new(), name.into(), args, Default::default(), true)
    }

    #[test]
    fn live_loop_serves_clients_alongside_stalled_and_bad_peers() -> Result<(), Box<dyn Error>> {
        let (mut display, mut state) =
            setup_with(Core::new(OutputSize::new(800, 600).unwrap()), None);
        let mut a = Harness::connect(&mut display, &mut state)?;
        let wa = map_window(&mut a, &mut display, &mut state, "initial", (2, 2), 0)?;
        let mut b = Harness::connect(&mut display, &mut state)?;
        let _wb = map_window(&mut b, &mut display, &mut state, "two", (2, 2), 0)?;
        // Rename after hiding to verify live title updates reach Core and root.windows.
        wa.top.set_title("one".into());
        a.sync(&mut display, &mut state)?;

        let tmp = TempDir::new()?;
        let path = server::socket_path("qtile-1", Some(tmp.0.as_os_str()), None)?;
        let lock = tmp.0.join("qtile/qtilesocket.qtile-1.lock");
        let other = tmp.0.join("qtile/qtilesocket.other");
        let mut events = EventLoop::<usize>::try_new()?;
        let handle = events.handle();
        assert!(IpcRuntime::bind_env("../bad", &handle).is_err());

        let config = ServerConfig {
            max_io_bytes_per_tick: 16,
            ..ServerConfig::default()
        };
        let mut ipc = bind_locked(path.clone(), config, &handle)?;
        assert_eq!(
            fs::symlink_metadata(tmp.0.join("qtile"))?.mode() & 0o777,
            0o700
        );
        assert_eq!(fs::symlink_metadata(&path)?.mode() & 0o777, 0o600);
        assert!(bind_locked(path.clone(), config, &handle).is_err());
        assert!(fs::symlink_metadata(&path).is_ok());
        fs::write(&other, b"keep")?;

        let mut ticks = 0usize;
        let mut stalled = UnixStream::connect(&path)?;
        stalled.write_all(b"[[], \"stat")?;
        events.dispatch(Some(WAIT), &mut ticks)?;
        ipc.poll(|req| dispatch(&mut state, req))?;
        assert_eq!(ipc.peers.len(), 1);
        let stalled_id = *ipc.peers.keys().next().unwrap();
        assert!(ipc.timer.is_some());

        handle.insert_source(
            Timer::from_duration(Duration::from_millis(10)),
            |_, _, n| {
                *n += 1;
                TimeoutAction::ToDuration(Duration::from_millis(10))
            },
        )?;

        let mut bad = UnixStream::connect(&path)?;
        bad.write_all(b"{not json")?;
        bad.shutdown(Shutdown::Write)?;
        let mut gone = UnixStream::connect(&path)?;
        gone.write_all(br#"[[],"windows",[],{},true]"#)?;
        drop(gone);

        let mut saw_read = BTreeSet::new();
        let mut saw_read_to_write = false;
        let expected_windows = json!([
            {"id": 1, "name": "one", "group": "a", "x": 0, "y": 0, "width": 800, "height": 600, "visible": false},
            {"id": 2, "name": "two", "group": "a", "x": 0, "y": 0, "width": 800, "height": 600, "visible": true},
        ]);
        std::thread::scope(|scope| -> Result<(), Box<dyn Error>> {
            let job = scope.spawn(|| -> io::Result<()> {
                assert_eq!(
                    rpc(&path, root_req("status", vec![]))?,
                    (Status::Success, json!("OK"))
                );
                assert_eq!(
                    rpc(&path, root_req("windows", vec![]))?,
                    (Status::Success, expected_windows)
                );
                assert_eq!(
                    rpc(&path, root_req("eval", vec![json!("1+1")]))?,
                    (Status::CommandError, json!("no such command: eval"))
                );
                assert_eq!(
                    rpc(&path, root_req("bogus", vec![]))?,
                    (Status::CommandError, json!("no such command: bogus"))
                );
                assert_eq!(
                    rpc(&path, root_req(&"x".repeat(65), vec![]))?,
                    (Status::CommandError, json!("no such command"))
                );
                let scoped = Request(
                    vec![("group".into(), None)],
                    "status".into(),
                    vec![],
                    Default::default(),
                    true,
                );
                assert_eq!(
                    rpc(&path, scoped)?,
                    (Status::CommandError, json!("no such command: status"))
                );
                assert_eq!(
                    rpc(&path, root_req("status", vec![json!("x")]))?.0,
                    Status::Exception
                );
                Ok(())
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while !(job.is_finished() && ticks >= 2 && ipc.peers.len() == 1) {
                assert!(Instant::now() < deadline, "calloop IPC test timed out");
                events.dispatch(Some(Duration::from_millis(50)), &mut ticks)?;
                ipc.poll(|req| dispatch(&mut state, req))?;
                for (&id, watch) in &ipc.peers {
                    let armed = watch.dispatcher.as_source_ref().interest;
                    if watch.interest == PeerInterest::Read && armed.readable && !armed.writable {
                        saw_read.insert(id);
                    } else if watch.interest == PeerInterest::Write
                        && armed.writable
                        && !armed.readable
                        && saw_read.contains(&id)
                    {
                        saw_read_to_write = true;
                    }
                }
            }
            job.join().map_err(|_| "client thread panicked")??;
            Ok(())
        })?;

        assert!(saw_read_to_write, "expected READ -> WRITE interest update");
        bad.set_read_timeout(Some(WAIT))?;
        let mut raw = Vec::new();
        bad.read_to_end(&mut raw)?;
        let Reply(bad_status, bad_val) = serde_json::from_slice(&raw)?;
        assert_eq!(bad_status, Status::Exception);
        assert!(bad_val.is_string());
        assert_eq!(ipc.server.peer_count(), 1);
        assert!(ipc.peers.contains_key(&stalled_id));
        assert_eq!(state.core.members(), [WindowId(1), WindowId(2)]);
        assert_eq!(state.core.focus(), Some(WindowId(2)));

        drop(ipc);
        assert!(fs::symlink_metadata(&path).is_err());
        assert!(fs::symlink_metadata(&lock).is_err());
        assert_eq!(fs::read(&other)?, b"keep");
        stalled.set_read_timeout(Some(WAIT))?;
        assert_eq!(stalled.read(&mut [0u8; 1])?, 0);
        Ok(())
    }

    #[test]
    fn idle_sweep_closes_stalled_peer_and_disarms_timer() -> Result<(), Box<dyn Error>> {
        let tmp = TempDir::new()?;
        let path = server::socket_path("qtile-1", Some(tmp.0.as_os_str()), None)?;
        let mut events = EventLoop::<()>::try_new()?;
        let config = ServerConfig {
            idle_timeout: Duration::from_millis(40),
            ..ServerConfig::default()
        };
        let mut ipc = bind_locked(path.clone(), config, &events.handle())?;
        assert!(ipc.timer.is_none());
        events.dispatch(Some(Duration::ZERO), &mut ())?;
        assert!(!ipc.pending.borrow().accept && !ipc.pending.borrow().sweep);

        // A peer that closes before the timeout must disarm the timer right away.
        let quick = UnixStream::connect(&path)?;
        events.dispatch(Some(WAIT), &mut ())?;
        ipc.poll(|_| Reply(Status::Success, Value::Null))?;
        assert!(ipc.timer.is_some());
        drop(quick);
        events.dispatch(Some(WAIT), &mut ())?;
        ipc.poll(|_| Reply(Status::Success, Value::Null))?;
        assert!(ipc.peers.is_empty() && ipc.timer.is_none());

        let mut stalled = UnixStream::connect(&path)?;
        stalled.write_all(b"[")?;
        events.dispatch(Some(WAIT), &mut ())?;
        ipc.poll(|_| Reply(Status::Success, Value::Null))?;
        assert_eq!(ipc.peers.len(), 1);
        assert!(ipc.timer.is_some());

        let deadline = Instant::now() + WAIT;
        while !ipc.peers.is_empty() {
            assert!(Instant::now() < deadline, "idle sweep did not fire");
            events.dispatch(Some(Duration::from_millis(200)), &mut ())?;
            ipc.poll(|_| Reply(Status::Success, Value::Null))?;
        }
        assert_eq!(ipc.server.peer_count(), 0);
        assert!(ipc.timer.is_none());
        stalled.set_read_timeout(Some(WAIT))?;
        assert_eq!(stalled.read(&mut [0u8; 1])?, 0);
        Ok(())
    }

    #[test]
    fn shared_budget_rotates_ready_peers_round_robin() -> Result<(), Box<dyn Error>> {
        let tmp = TempDir::new()?;
        let path = server::socket_path("qtile-1", Some(tmp.0.as_os_str()), None)?;
        let mut events = EventLoop::<()>::try_new()?;
        // Each 20-byte request spends 20 read + 20 decode bytes, filling one 40-byte tick.
        let config = ServerConfig {
            max_io_bytes_per_tick: 40,
            ..ServerConfig::default()
        };
        let mut ipc = bind_locked(path.clone(), config, &events.handle())?;
        let mut clients = Vec::new();
        for _ in 0..3 {
            let stream = UnixStream::connect(&path)?;
            stream.set_read_timeout(Some(WAIT))?;
            events.dispatch(Some(WAIT), &mut ())?;
            ipc.poll(|_| Reply(Status::Success, Value::Null))?;
            clients.push(stream);
        }
        let send_cmd = |stream: &mut UnixStream, name: &str| -> io::Result<()> {
            let frame = format!(r#"[[],"{name}",[],{{}},true]"#);
            assert_eq!(frame.len(), 20);
            stream.write_all(frame.as_bytes())?;
            stream.shutdown(Shutdown::Write)
        };
        for (stream, name) in clients.iter_mut().zip(["c1", "c2", "c3"]) {
            send_cmd(stream, name)?;
        }
        let mut late = UnixStream::connect(&path)?;
        late.set_read_timeout(Some(WAIT))?;
        send_cmd(&mut late, "c4")?;
        clients.push(late);

        // Replies exceed 40 bytes so an unrotated loop would let c1 starve c2..c4 on tick 2.
        let payload = json!("r".repeat(40));
        let mut seen = Vec::new();
        for (step, expected) in [
            &["c1"][..],
            &["c1", "c2"][..],
            &["c1", "c2", "c3"][..],
            &["c1", "c2", "c3", "c4"][..],
        ]
        .into_iter()
        .enumerate()
        {
            events.dispatch(Some(WAIT), &mut ())?;
            ipc.poll(|req| {
                seen.push(req.1);
                Reply(Status::Success, payload.clone())
            })?;
            assert_eq!(seen, expected, "tick {step}");
            if step == 0 {
                assert_eq!(ipc.peers.len(), 4);
                let last = ipc.peers.values().next_back().unwrap();
                assert_eq!(last.interest, PeerInterest::Read);
            }
        }
        let deadline = Instant::now() + WAIT;
        while !ipc.peers.is_empty() {
            assert!(
                Instant::now() < deadline,
                "timed out draining budgeted peers"
            );
            events.dispatch(Some(WAIT), &mut ())?;
            ipc.poll(|_| Reply(Status::Success, Value::Null))?;
        }
        for mut stream in clients {
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw)?;
            let Reply(status, value) = serde_json::from_slice(&raw)?;
            assert_eq!((status, value), (Status::Success, payload.clone()));
        }
        Ok(())
    }

    #[test]
    fn large_frames_defer_decode_without_starving() -> Result<(), Box<dyn Error>> {
        let tmp = TempDir::new()?;
        let path = server::socket_path("qtile-1", Some(tmp.0.as_os_str()), None)?;
        let mut events = EventLoop::<()>::try_new()?;
        let config = ServerConfig {
            max_io_bytes_per_tick: 64,
            ..ServerConfig::default()
        };
        let mut ipc = bind_locked(path.clone(), config, &events.handle())?;
        let mut open = || -> Result<UnixStream, Box<dyn Error>> {
            let stream = UnixStream::connect(&path)?;
            stream.set_read_timeout(Some(WAIT))?;
            events.dispatch(Some(WAIT), &mut ())?;
            ipc.poll(|_| Reply(Status::Success, Value::Null))?;
            Ok(stream)
        };
        let mut large = [open()?, open()?, open()?];
        let mut drip = open()?;
        for (stream, name) in large.iter_mut().zip(["l1", "l2", "l3"]) {
            let frame = format!(r#"[[],"{name}",["{}"],{{}},true]"#, "a".repeat(128));
            assert_eq!(frame.len(), 150);
            stream.write_all(frame.as_bytes())?;
            stream.shutdown(Shutdown::Write)?;
        }

        let (mut seen, mut ticks, mut saw_deferred, mut saw_promoted) =
            (Vec::new(), 0usize, false, false);
        let deadline = Instant::now() + WAIT;
        while ipc.peers.len() > 1 {
            assert!(
                Instant::now() < deadline && ticks < 25,
                "stalled at tick {ticks}"
            );
            // Keep a small writer active so a deferred large peer cannot starve on partial budgets.
            drip.write_all(b"          ")?;
            events.dispatch(Some(WAIT), &mut ())?;
            let mut tick_seen = Vec::new();
            ipc.poll(|req| {
                tick_seen.push(req.1);
                Reply(Status::Success, json!("ok"))
            })?;
            assert!(
                tick_seen.len() <= 1,
                "tick {ticks} decoded multiple large frames: {tick_seen:?}"
            );
            saw_deferred |= tick_seen.is_empty()
                && ipc.peers.keys().any(|&id| ipc.server.is_pending_decode(id));
            saw_promoted |= ipc.cursor == Some(PeerId(0));
            seen.extend(tick_seen);
            ticks += 1;
        }
        assert!(saw_deferred, "expected at least one deferred decode tick");
        assert!(saw_promoted, "expected deferred peer promoted to front");
        seen.sort();
        assert_eq!(seen, ["l1", "l2", "l3"]);
        for mut stream in large {
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw)?;
            let Reply(status, value) = serde_json::from_slice(&raw)?;
            assert_eq!((status, value), (Status::Success, json!("ok")));
        }
        drop(drip);
        Ok(())
    }

    fn pump_rpc(
        path: &std::path::Path,
        wire: Value,
        events: &mut EventLoop<'_, ()>,
        ipc: &mut IpcRuntime<'_, ()>,
        display: &mut Display<State>,
        state: &mut State,
    ) -> Result<(Status, Value), Box<dyn Error>> {
        let request: Request = serde_json::from_value(wire)?;
        std::thread::scope(|scope| {
            let job = scope.spawn(|| rpc(path, request));
            let deadline = Instant::now() + WAIT;
            let mut served = false;
            while !(served && ipc.peers.is_empty()) && !job.is_finished() {
                assert!(Instant::now() < deadline, "IPC RPC timed out");
                events.dispatch(Some(Duration::from_millis(5)), &mut ())?;
                let mut handled = false;
                ipc.poll(|r| {
                    handled = true;
                    dispatch(state, r)
                })?;
                if handled {
                    served = true;
                    display.flush_clients()?;
                }
            }
            Ok(job.join().map_err(|_| "client thread panicked")??)
        })
    }

    fn read_flushed(h: &mut Harness) -> Result<(), Box<dyn Error>> {
        if let Some(guard) = h.queue.prepare_read() {
            guard.read()?;
        }
        h.queue.dispatch_pending(&mut h.probe)?;
        Ok(())
    }

    #[test]
    fn live_loop_routes_selectors_applies_effects_and_survives_errors() -> Result<(), Box<dyn Error>>
    {
        const RED: u32 = 0xffff_0000;
        const GREEN: u32 = 0xff00_ff00;
        let size = OutputSize::new(40, 20).unwrap();
        let cols = NonZeroU32::new(2).unwrap();
        let core = Core::with_groups(
            size,
            ["a", "b", "1"].map(|name| {
                (
                    name.into(),
                    vec![
                        Layout::max(true, 0, [0; 4]),
                        Layout::columns(cols, 2, 0, [0; 4], [0; 4]),
                    ],
                    0,
                )
            }),
        )
        .unwrap();
        let mut display = Display::<State>::new()?;
        let log = Log::default();
        let mut state = State::new(
            &display.handle(),
            "qtile-1".into(),
            size,
            core,
            Some(Box::new(log.clone())),
        )?;
        let mut backend = Headless::new(size)?;
        assert!(backend.present(&mut state)?);

        let tmp = TempDir::new()?;
        let path = server::socket_path("qtile-1", Some(tmp.0.as_os_str()), None)?;
        let mut events = EventLoop::<()>::try_new()?;
        let mut ipc = bind_locked(path.clone(), ServerConfig::default(), &events.handle())?;
        use Status::{CommandError, Exception, Success};
        macro_rules! send {
            ($sel:tt, $cmd:expr) => {
                send!($sel, $cmd, [], {}, true)
            };
            ($sel:tt, $cmd:expr, $args:tt, $kw:tt, $lift:expr) => {
                pump_rpc(
                    &path,
                    json!([$sel, $cmd, $args, $kw, $lift]),
                    &mut events,
                    &mut ipc,
                    &mut display,
                    &mut state,
                )?
            };
        }
        let pixels = |b: &mut Headless| -> Result<(u32, u32), Box<dyn Error>> {
            Ok((b.pixel(10, 5)?, b.pixel(30, 10)?))
        };

        // Missing focus fails cleanly before any client maps.
        assert_eq!(send!([["window", null]], "info").0, CommandError);
        assert!(!state.dirty);

        let mut a = Harness::connect(&mut display, &mut state)?;
        let _kb_a = a.probe.seat.as_ref().unwrap().get_keyboard(&a.qh, ());
        let _dd_a = a.probe.ddm.as_ref().unwrap().get_data_device(
            a.probe.seat.as_ref().unwrap(),
            &a.qh,
            (),
        );
        let wa = map_window(&mut a, &mut display, &mut state, "initial", (40, 20), RED)?;
        let mut b = Harness::connect(&mut display, &mut state)?;
        let _kb_b = b.probe.seat.as_ref().unwrap().get_keyboard(&b.qh, ());
        let dd_b = b.probe.ddm.as_ref().unwrap().get_data_device(
            b.probe.seat.as_ref().unwrap(),
            &b.qh,
            (),
        );
        let src_b = b.probe.ddm.as_ref().unwrap().create_data_source(&b.qh, ());
        src_b.offer("text/plain".into());
        let _wb = map_window(&mut b, &mut display, &mut state, "two", (40, 20), GREEN)?;
        wa.top.set_title("one".into());
        a.sync(&mut display, &mut state)?;
        b.sync(&mut display, &mut state)?;
        assert!(backend.present(&mut state)?);
        assert_eq!(pixels(&mut backend)?, (GREEN, GREEN));
        a.probe.trace.clear();
        b.probe.trace.clear();

        // Introspection and numeric group names vs window IDs keep state clean and show new title.
        let (st, cmds) = send!([], "commands");
        assert_eq!(st, Success);
        assert!(cmds.as_array().is_some_and(|c| {
            c.contains(&json!("restart"))
                && c.contains(&json!("next_layout"))
                && !c.contains(&json!("eval"))
        }));
        assert_eq!(
            send!([], "items", ["group"], {}, true),
            (Success, json!([true, ["a", "b", "1"]]))
        );
        assert_eq!(
            send!([], "items", ["window"], {}, true),
            (Success, json!([true, [1, 2]]))
        );
        let (st, groups) = send!([], "get_groups");
        assert_eq!(st, Success);
        assert_eq!(groups.pointer("/a/windows"), Some(&json!(["one", "two"])));
        assert_eq!(groups.pointer("/a/layout"), Some(&json!("max")));
        assert_eq!(groups.pointer("/1/screen"), Some(&Value::Null));
        assert_eq!(
            send!([], "get_screens"),
            (
                Success,
                json!([{"index": 0, "group": "a", "x": 0, "y": 0, "width": 40, "height": 20}])
            )
        );
        for (sel, ptr, want) in [
            (json!([["screen", 0]]), "/group", json!("a")),
            (
                json!([["screen", 0], ["group", "a"]]),
                "/windows",
                json!(["one", "two"]),
            ),
            (
                json!([["group", "a"], ["layout", 0]]),
                "/clients",
                json!(["one", "two"]),
            ),
            (json!([["layout", "columns"]]), "/name", json!("columns")),
            (json!([["group", "1"]]), "/name", json!("1")),
        ] {
            let (st, val) = send!(sel, "info");
            assert_eq!((st, val.pointer(ptr)), (Success, Some(&want)), "{sel}");
        }
        let (st, w1) = send!([["window", 1]], "info");
        assert_eq!(
            (st, w1.pointer("/name"), w1.pointer("/visible")),
            (Success, Some(&json!("one")), Some(&json!(false)))
        );
        assert_eq!(send!([["group", 1]], "info").0, CommandError);
        assert_eq!(send!([["window", "1"]], "info").0, CommandError);
        assert!(!state.dirty);

        // next_layout flushes configures immediately and renders both columns and borders.
        assert_eq!(send!([], "next_layout"), (Success, Value::Null));
        assert!(state.dirty);
        assert_eq!(state.windows.is_visible(WindowId(1)), Some(true));
        assert_eq!(state.windows.is_visible(WindowId(2)), Some(true));
        read_flushed(&mut a)?;
        read_flushed(&mut b)?;
        assert_eq!(a.probe.trace, ["top:16x16:false", "cfg"]);
        assert_eq!(b.probe.trace, ["top:16x16:true", "cfg"]);
        assert!(backend.present(&mut state)?);
        assert_eq!(pixels(&mut backend)?, (RED, GREEN));
        assert_eq!(
            (backend.pixel(0, 10)?, backend.pixel(20, 10)?),
            (BORDER_NORMAL_ARGB, BORDER_FOCUS_ARGB)
        );
        assert!(
            log.text().contains("0xffff0000 0xff00ff00\n"),
            "{}",
            log.text()
        );

        // prev_layout and Max up/down cycle visibility and focus, then return to Columns.
        assert_eq!(send!([], "prev_layout").0, Success);
        assert_eq!(state.windows.is_visible(WindowId(1)), Some(false));
        assert_eq!(send!([["layout", null]], "up").0, Success);
        assert_eq!(state.core.focus(), Some(WindowId(1)));
        assert_eq!(state.windows.is_visible(WindowId(2)), Some(false));
        assert_eq!(send!([["layout", null]], "down").0, Success);
        assert_eq!(state.core.focus(), Some(WindowId(2)));
        assert_eq!(send!([], "next_layout").0, Success);
        dd_b.set_selection(Some(&src_b), 1);
        a.sync(&mut display, &mut state)?;
        b.sync(&mut display, &mut state)?;
        let _ = backend.present(&mut state)?;
        a.probe.trace.clear();
        b.probe.trace.clear();
        a.probe.selections.clear();

        // Directional focus moves keyboard, activation, clipboard focus, and border color.
        assert_eq!(send!([["layout", null]], "left").0, Success);
        assert!(state.dirty);
        a.sync(&mut display, &mut state)?;
        b.sync(&mut display, &mut state)?;
        assert_eq!(a.probe.trace, ["top:16x16:true", "cfg", "enter"]);
        assert_eq!(b.probe.trace, ["top:16x16:false", "cfg", "leave"]);
        assert_eq!(a.probe.selections, [true]);
        assert!(backend.present(&mut state)?);
        assert_eq!(
            (backend.pixel(0, 10)?, backend.pixel(20, 10)?),
            (BORDER_FOCUS_ARGB, BORDER_NORMAL_ARGB)
        );
        assert_eq!(send!([["layout", null]], "right").0, Success);
        assert_eq!(state.core.focus(), Some(WindowId(2)));

        // Column swaps move rendered positions without changing focus.
        assert_eq!(send!([["layout", null]], "swap_column_left").0, Success);
        assert!(state.dirty);
        assert_eq!(state.core.focus(), Some(WindowId(2)));
        assert!(backend.present(&mut state)?);
        assert_eq!(pixels(&mut backend)?, (GREEN, RED));
        assert_eq!(send!([["layout", null]], "swap_column_right").0, Success);
        assert!(backend.present(&mut state)?);
        assert_eq!(pixels(&mut backend)?, (RED, GREEN));
        a.sync(&mut display, &mut state)?;
        b.sync(&mut display, &mut state)?;
        a.probe.trace.clear();
        b.probe.trace.clear();
        a.probe.selections.clear();

        // togroup and toscreen honor lifted vs unlifted args and clear clipboard on empty focus.
        assert_eq!(
            send!([["window", null]], "togroup", ["b", "True"], {}, false).0,
            Exception
        );
        assert!(!state.dirty);
        assert_eq!(
            send!([["window", null]], "togroup", ["b"], {}, true).0,
            Success
        );
        a.sync(&mut display, &mut state)?;
        b.sync(&mut display, &mut state)?;
        assert_eq!(a.probe.trace, ["top:40x20:true", "cfg", "enter"]);
        assert_eq!(b.probe.trace, ["top:16x16:false", "cfg", "leave"]);
        assert_eq!(a.probe.selections, [true]);
        assert!(backend.present(&mut state)?);
        assert_eq!(pixels(&mut backend)?, (RED, RED));

        a.probe.trace.clear();
        b.probe.trace.clear();
        a.probe.selections.clear();
        assert_eq!(
            send!([["group", "1"]], "toscreen", ["0"], {}, false).0,
            Exception
        );
        assert_eq!(
            send!([["group", "1"]], "toscreen", ["0", "False"], {}, true).0,
            Exception
        );
        assert!(!state.dirty);
        assert_eq!(
            send!([["group", "1"]], "toscreen", [0, false], {}, false).0,
            Success
        );
        assert_eq!(state.windows.is_visible(WindowId(1)), Some(false));
        assert_eq!(state.windows.is_visible(WindowId(2)), Some(false));
        let kb = state.seat.seat.get_keyboard().unwrap();
        assert!(kb.current_focus().is_none());
        a.sync(&mut display, &mut state)?;
        assert_eq!(a.probe.trace, ["top:40x20:false", "cfg", "leave"]);
        src_b.destroy();
        b.sync(&mut display, &mut state)?;
        a.sync(&mut display, &mut state)?;
        assert!(
            a.probe.selections.is_empty(),
            "clipboard focus must clear on empty group"
        );
        assert!(backend.present(&mut state)?);
        assert_eq!(pixels(&mut backend)?, (BACKGROUND_ARGB, BACKGROUND_ARGB));
        assert_eq!(send!([["window", null]], "info").0, CommandError);

        let kw_res = send!([["group", "b"]], "toscreen", [], {"screen": 0, "toggle": false}, false);
        assert_eq!(kw_res.0, Success);
        b.sync(&mut display, &mut state)?;
        assert_eq!(b.probe.trace, ["top:40x20:true", "cfg", "enter"]);
        assert!(backend.present(&mut state)?);
        assert_eq!(pixels(&mut backend)?, (GREEN, GREEN));

        // Lifted integer group name moves an off-screen window and switches to group "1".
        let moved = send!([["window", 1]], "togroup", [1, "True", "False"], {}, true);
        assert_eq!(moved.0, Success);
        assert_eq!(
            state.core.active_group().map(|g| g.name.as_str()),
            Some("1")
        );
        assert_eq!(state.core.focus(), Some(WindowId(1)));
        assert_eq!(send!([["group", "b"]], "toscreen").0, Success);
        a.sync(&mut display, &mut state)?;
        b.sync(&mut display, &mut state)?;
        let _ = backend.present(&mut state)?;
        a.probe.trace.clear();
        b.probe.trace.clear();

        // restart, eval, invalid selectors, and bad args leave Core and both clients untouched.
        let before = serde_json::to_value(&state.core)?;
        assert_eq!(
            send!([], "restart"),
            (
                CommandError,
                json!("Backend does not support restarting: wayland")
            )
        );
        assert_eq!(serde_json::to_value(&state.core)?, before);
        assert!(!state.dirty);
        let failures = [
            (json!([[], "eval", ["1+1"], {}, true]), CommandError),
            (json!([[], "nope", [], {}, true]), CommandError),
            (
                json!([[["group", "missing"]], "info", [], {}, true]),
                CommandError,
            ),
            (json!([[["layout", 9]], "info", [], {}, true]), CommandError),
            (
                json!([[["layout", -1]], "info", [], {}, true]),
                CommandError,
            ),
            (json!([[["screen", 2]], "info", [], {}, true]), CommandError),
            (
                json!([[["screen", 0], ["group", "a"]], "info", [], {}, true]),
                CommandError,
            ),
            (json!([[["window", 0]], "info", [], {}, true]), CommandError),
            (
                json!([[["window", 99]], "info", [], {}, true]),
                CommandError,
            ),
            (
                json!([[["bar", "top"]], "info", [], {}, true]),
                CommandError,
            ),
            (
                json!([[["group", "b"]], "toscreen", [], {"bogus": true}, true]),
                Exception,
            ),
            (
                json!([[["group", "b"]], "toscreen", [0], {"screen": 0}, false]),
                Exception,
            ),
            (json!([[], "items", [], {}, true]), Exception),
            (
                json!([[["window", null]], "togroup", ["a", "yes"], {}, true]),
                Exception,
            ),
        ];
        for (bad, want) in failures {
            let label = bad.to_string();
            let (got, msg) = pump_rpc(&path, bad, &mut events, &mut ipc, &mut display, &mut state)?;
            assert_eq!(got, want, "{label}: {msg}");
            assert!(msg.is_string(), "{label}: {msg}");
            assert_eq!(serde_json::to_value(&state.core)?, before, "{label}");
            assert!(!state.dirty, "{label}");
        }
        a.sync(&mut display, &mut state)?;
        b.sync(&mut display, &mut state)?;
        assert!(a.probe.trace.is_empty() && b.probe.trace.is_empty());
        assert_eq!(state.windows.len(), 2);
        assert_eq!(pixels(&mut backend)?, (GREEN, GREEN));
        Ok(())
    }
}
