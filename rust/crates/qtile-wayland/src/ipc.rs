//! Non-blocking calloop integration for `qtile_ipc::server` and initial root commands.
use crate::display::State;
use calloop::{
    Dispatcher, Interest, LoopHandle, Mode, PostAction, RegistrationToken,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use qtile_ipc::{
    Reply, Request, Status,
    server::{self, IpcServer, PeerId, PeerInterest, ServerConfig},
};
use serde_json::{Value, json};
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

fn cmd_error(message: String) -> Reply {
    Reply(Status::CommandError, Value::String(message))
}

fn unknown_command(name: &str) -> Reply {
    if name.len() > MAX_ECHO_NAME_LEN {
        cmd_error("unknown command".into())
    } else {
        cmd_error(format!("unknown command: {name}"))
    }
}

fn window_list(state: &State) -> Vec<Value> {
    let mut owned = BTreeMap::new();
    for group in state.core.groups() {
        for &id in &group.members {
            owned.insert(id, group.name.as_str());
        }
    }
    owned
        .into_iter()
        .map(|(id, group)| {
            let name = state
                .windows
                .title(id)
                .or_else(|| state.core.title(id))
                .unwrap_or_default();
            let (x, y, width, height, visible) =
                state
                    .core
                    .placement(id)
                    .map_or((0, 0, 0, 0, false), |(p, vis)| {
                        let (w, h) = p.size.dimensions();
                        (p.x, p.y, w, h, vis)
                    });
            json!({
                "id": id.0,
                "name": name,
                "group": group,
                "x": x,
                "y": y,
                "width": width,
                "height": height,
                "visible": visible,
            })
        })
        .collect()
}

/// Dispatch S13's read-only root commands without mutating compositor state.
// shortcut: serves only root.status and root.windows, replace with Core::dispatch in S14.
pub(crate) fn dispatch(state: &State, request: Request) -> Reply {
    let Request(selectors, name, args, kwargs, _lifted) = request;
    if name == "eval" || !selectors.is_empty() {
        return unknown_command(&name);
    }
    match name.as_str() {
        "status" | "windows" if !args.is_empty() || !kwargs.is_empty() => {
            cmd_error(format!("unexpected arguments for command: {name}"))
        }
        "status" => Reply(Status::Success, Value::String("OK".into())),
        "windows" => Reply(Status::Success, Value::Array(window_list(state))),
        _ => unknown_command(&name),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{
        display::tests::{Harness, setup_with},
        nested::tests::UMASK_LOCK,
    };
    use calloop::EventLoop;
    use qtile_core::{Core, OutputSize, WindowId};
    use qtile_ipc::call;
    use smithay::reexports::{
        wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel},
        wayland_server::Display,
    };
    use std::{
        fs::{self, DirBuilder},
        io::{self, Read, Write},
        net::Shutdown,
        os::unix::{
            fs::{DirBuilderExt, MetadataExt},
            net::UnixStream,
        },
        sync::atomic::{AtomicU64, Ordering},
        time::Duration,
    };
    use wayland_client::protocol::{wl_buffer, wl_shm, wl_shm_pool, wl_surface};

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
        _pool: wl_shm_pool::WlShmPool,
        _buf: wl_buffer::WlBuffer,
    }

    fn map_window(
        h: &mut Harness,
        display: &mut Display<State>,
        state: &mut State,
        title: &str,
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
        let pool = h.pool(16);
        let buf = pool.create_buffer(0, 2, 2, 8, wl_shm::Format::Argb8888, &h.qh, 1);
        wl.commit();
        h.sync(display, state)?;
        xdg.ack_configure(*h.probe.serials.last().unwrap());
        wl.attach(Some(&buf), 0, 0);
        wl.commit();
        h.sync(display, state)?;
        Ok(Mapped {
            _wl: wl,
            _xdg: xdg,
            top,
            _pool: pool,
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
        let wa = map_window(&mut a, &mut display, &mut state, "initial")?;
        let mut b = Harness::connect(&mut display, &mut state)?;
        let _wb = map_window(&mut b, &mut display, &mut state, "two")?;
        // Rename after hiding to verify root.windows reads the latest title from Windows.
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
        ipc.poll(|req| dispatch(&state, req))?;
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
                    (Status::CommandError, json!("unknown command: eval"))
                );
                assert_eq!(
                    rpc(&path, root_req("bogus", vec![]))?,
                    (Status::CommandError, json!("unknown command: bogus"))
                );
                assert_eq!(
                    rpc(&path, root_req(&"x".repeat(65), vec![]))?,
                    (Status::CommandError, json!("unknown command"))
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
                    (Status::CommandError, json!("unknown command: status"))
                );
                assert_eq!(
                    rpc(&path, root_req("status", vec![json!("x")]))?.0,
                    Status::CommandError
                );
                Ok(())
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while !(job.is_finished() && ticks >= 2 && ipc.peers.len() == 1) {
                assert!(Instant::now() < deadline, "calloop IPC test timed out");
                events.dispatch(Some(Duration::from_millis(50)), &mut ticks)?;
                ipc.poll(|req| dispatch(&state, req))?;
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
}
