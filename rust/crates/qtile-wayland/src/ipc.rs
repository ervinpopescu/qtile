//! Non-blocking calloop integration for `qtile_ipc::server` and live command routing.
use crate::display::State;
use calloop::{
    Dispatcher, Interest, LoopHandle, Mode, PostAction, RegistrationToken,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use qtile_core::{
    WindowId,
    command::{CommandError, ErrorKind, LayoutKey, Target, TargetStep},
};
use qtile_ipc::{
    Reply, Request, Status,
    envelope::{FramedMessage, decode_framed_message},
    events::{
        EventKind, SubscribeRequest, SubscriberHub, SubscriberId, SubscriberRead, SubscriberState,
    },
    selectors::{LayoutSelector, TargetSelector, parse_selectors},
    server::{self, IpcServer, PeerId, PeerInterest, PeerOutcome, RequestAction, ServerConfig},
};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
};
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    env,
    error::Error,
    mem,
    os::fd::{BorrowedFd, OwnedFd},
    path::PathBuf,
    rc::Rc,
    slice,
    time::Instant,
};

const MAX_PEERS_PER_TICK: usize = 16;
const MAX_ECHO_NAME_LEN: usize = 64;

type RequestCb<'a> = dyn FnMut(Request, &mut Vec<LiveEvent>) -> RequestAction + 'a;

pub(crate) struct LiveEvent {
    pub(crate) kind: EventKind,
    pub(crate) window_id: Option<u64>,
    pub(crate) group: Option<String>,
    pub(crate) layout: Option<String>,
}

#[derive(Default)]
struct Pending {
    accept: bool,
    ready: BTreeSet<PeerId>,
    subscribers: BTreeSet<SubscriberId>,
    sweep: bool,
}

struct Watch<'l, D, I> {
    token: RegistrationToken,
    dispatcher: Dispatcher<'l, Generic<OwnedFd>, D>,
    interest: I,
}

fn register_watch<'l, D: 'l, I>(
    handle: &LoopHandle<'l, D>,
    fd: BorrowedFd<'_>,
    state: I,
    interest: Interest,
    mut on_ready: impl FnMut() + 'l,
) -> Result<Watch<'l, D, I>, Box<dyn Error>> {
    let fd = fd.try_clone_to_owned()?;
    let dispatcher = Dispatcher::new(Generic::new(fd, interest, Mode::Level), move |_, _, _| {
        on_ready();
        Ok(PostAction::Continue)
    });
    let token = handle.register_dispatcher(dispatcher.clone())?;
    Ok(Watch {
        token,
        dispatcher,
        interest: state,
    })
}

fn update_watch<'l, D, I: Copy + Eq>(
    handle: &LoopHandle<'l, D>,
    watch: &mut Watch<'l, D, I>,
    next: I,
    interest: Interest,
) -> Result<(), calloop::Error> {
    if watch.interest != next {
        watch.dispatcher.as_source_mut().interest = interest;
        handle.update(&watch.token)?;
        watch.interest = next;
    }
    Ok(())
}

fn is_hung_up(fd: BorrowedFd<'_>) -> bool {
    let mut entry = PollFd::new(&fd, PollFlags::empty());
    loop {
        match poll(slice::from_mut(&mut entry), Some(&Timespec::default())) {
            Ok(0) => return false,
            Ok(_) => {
                return entry
                    .revents()
                    .intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL);
            }
            Err(Errno::INTR) => continue,
            Err(_) => return true,
        }
    }
}

/// Live IPC server registered on a `calloop` event loop, reusable across backends.
pub(crate) struct IpcRuntime<'l, D> {
    server: IpcServer,
    hub: SubscriberHub,
    handle: LoopHandle<'l, D>,
    pending: Rc<RefCell<Pending>>,
    listener: RegistrationToken,
    peers: BTreeMap<PeerId, Watch<'l, D, PeerInterest>>,
    reload_waiter: Option<PeerId>,
    subscribers: BTreeMap<SubscriberId, Watch<'l, D, (bool, bool)>>,
    turn_budgets: BTreeMap<SubscriberId, usize>,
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
        for (_, watch) in mem::take(&mut self.subscribers) {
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
        Self::bind(path, ServerConfig::default(), SubscriberHub::new(), handle)
    }

    /// Bind an explicit socket path and register its listener without arming a timer.
    pub(crate) fn bind(
        path: PathBuf,
        config: ServerConfig,
        hub: SubscriberHub,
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
            hub,
            handle: handle.clone(),
            pending,
            listener,
            peers: BTreeMap::new(),
            reload_waiter: None,
            subscribers: BTreeMap::new(),
            turn_budgets: BTreeMap::new(),
            timer: None,
            tick_budget: config.max_io_bytes_per_tick,
            cursor: None,
        })
    }

    /// Start a new turn: reset subscriber flush budgets, publish queued events, and service IPC.
    pub(crate) fn service(&mut self, state: &mut State) -> Result<bool, Box<dyn Error>> {
        self.turn_budgets.clear();
        self.publish(state.events.drain(..))?;
        let mut handled = false;
        self.poll_turn(|req, out| {
            handled = true;
            let reply = dispatch(state, req);
            out.append(&mut state.events);
            reply
        })?;
        Ok(handled)
    }

    /// Start a new turn and service IPC readiness recorded by `EventLoop::dispatch`.
    #[cfg(test)]
    fn poll(
        &mut self,
        on_request: impl FnMut(Request, &mut Vec<LiveEvent>) -> RequestAction,
    ) -> Result<(), Box<dyn Error>> {
        self.turn_budgets.clear();
        self.poll_turn(on_request)
    }

    /// Service IPC readiness within the current turn. Call outside dispatch callbacks.
    fn poll_turn(
        &mut self,
        mut on_request: impl FnMut(Request, &mut Vec<LiveEvent>) -> RequestAction,
    ) -> Result<(), Box<dyn Error>> {
        let pending = mem::take(&mut *self.pending.borrow_mut());
        if !pending.accept
            && pending.ready.is_empty()
            && pending.subscribers.is_empty()
            && !pending.sweep
        {
            return Ok(());
        }
        if pending.sweep {
            self.timer = None;
        }
        // Reap and flush ready subscribers and peers first so closed sockets free slots and fds.
        self.service_subscribers(pending.subscribers, Some(&mut on_request))?;
        let now = Instant::now();
        let mut budget = self.tick_budget;
        let mut peers_left = MAX_PEERS_PER_TICK;
        let mut order: Vec<PeerId> = pending.ready.into_iter().collect();
        if let Some(last) = self.cursor {
            let split = order.partition_point(|&id| id <= last);
            order.rotate_left(split);
        }
        // Unserviced peers stay registered in Mode::Level and wake the next dispatch.
        for id in order {
            if self.server.peer_interest(id) == PeerInterest::Wait {
                // Wait peers use Interest::EMPTY, so Linux epoll wakes only on HUP or ERR.
                self.server.close_peer(id);
                self.remove_peer(id);
                continue;
            }
            if budget == 0 || peers_left == 0 {
                break;
            }
            let before = budget;
            peers_left -= 1;
            self.step_peer(id, now, &mut budget, &mut on_request)?;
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
                if budget > 0 && peers_left > 0 {
                    peers_left -= 1;
                    self.step_peer(id, now, &mut budget, &mut on_request)?;
                } else {
                    self.sync_peer(id, PeerInterest::Read)?;
                }
            }
        }
        self.sync_timer()?;
        Ok(())
    }

    /// Deliver a finished background reload outcome to the waiting IPC peer, if any.
    pub(crate) fn finish_reload(
        &mut self,
        outcome: Result<(), String>,
    ) -> Result<(), Box<dyn Error>> {
        let Some(id) = self.reload_waiter.take() else {
            return Ok(());
        };
        let reply = match outcome {
            Ok(()) => Reply(Status::Success, Value::Null),
            Err(err) => Reply(Status::CommandError, Value::String(err)),
        };
        let next = self.server.complete_peer(id, &reply, Instant::now());
        self.sync_peer(id, next)?;
        // Leave timer cleanup to poll_turn() when the current timer just fired and dropped itself.
        if !self.pending.borrow().sweep {
            self.sync_timer()?;
        }
        Ok(())
    }

    /// Publish queued live events using the current turn's remaining per-subscriber flush budget.
    pub(crate) fn publish(
        &mut self,
        events: impl IntoIterator<Item = LiveEvent>,
    ) -> Result<(), Box<dyn Error>> {
        let mut iter = events.into_iter().peekable();
        if iter.peek().is_none() {
            return Ok(());
        }
        // Drain already-ready subscribers before queueing so newly drained peers keep headroom.
        let ready = mem::take(&mut self.pending.borrow_mut().subscribers);
        self.service_subscribers(ready, None)?;
        for ev in iter {
            for id in self.hub.publish(ev.kind, ev.window_id, ev.group, ev.layout) {
                self.remove_subscriber(id);
            }
            if self.subscribers.is_empty() {
                continue;
            }
            let idle_ready: Vec<SubscriberId> = self
                .subscribers
                .iter()
                .filter(|&(&id, watch)| !watch.interest.1 && self.hub.wants_write(id))
                .map(|(&id, _)| id)
                .collect();
            for id in idle_ready {
                self.flush_budgeted(id)?;
            }
        }
        Ok(())
    }

    fn step_peer(
        &mut self,
        id: PeerId,
        now: Instant,
        budget: &mut usize,
        on_request: &mut impl FnMut(Request, &mut Vec<LiveEvent>) -> RequestAction,
    ) -> Result<(), Box<dyn Error>> {
        let mut emitted = Vec::new();
        let has_room = self.hub.has_capacity();
        let outcome = self.server.service_peer_budgeted_with_capacity(
            id,
            now,
            budget,
            has_room,
            &mut |req| match SubscribeRequest::from_request(&req) {
                Ok(Some(sub)) if has_room => RequestAction::Subscribe(sub),
                Ok(Some(_)) => RequestAction::Reply(Reply(
                    Status::CommandError,
                    Value::String("subscriber limit reached".into()),
                )),
                Err(msg) => RequestAction::Reply(error_reply(CommandError::command(msg))),
                Ok(None) => on_request(req, &mut emitted),
            },
        );
        match outcome {
            PeerOutcome::Interest(mut next) => {
                if next == PeerInterest::Wait {
                    if self.reload_waiter.is_some_and(|cur| cur != id) {
                        let busy = Reply(
                            Status::CommandError,
                            Value::String("reload already in progress".into()),
                        );
                        next = self.server.complete_peer(id, &busy, now);
                    } else {
                        self.reload_waiter = Some(id);
                    }
                }
                self.sync_peer(id, next)?;
            }
            PeerOutcome::Subscribe(stream, sub) => {
                self.remove_peer(id);
                let added = if sub.is_framed() {
                    self.hub.add_framed_subscriber(stream, sub.events)
                } else {
                    self.hub.add_subscriber(stream, sub.events)
                };
                if let Ok(sub_id) = added {
                    self.flush_budgeted(sub_id)?;
                }
            }
        }
        if !emitted.is_empty() {
            self.publish(emitted)?;
        }
        Ok(())
    }

    fn flush_budgeted(&mut self, id: SubscriberId) -> Result<(), Box<dyn Error>> {
        let left = self.turn_budgets.entry(id).or_insert(self.tick_budget);
        let (state, sent) = self.hub.flush_subscriber(id, *left);
        *left = left.saturating_sub(sent);
        self.sync_subscriber(id, state)
    }

    fn service_subscribers(
        &mut self,
        ready: BTreeSet<SubscriberId>,
        mut on_request: Option<&mut RequestCb<'_>>,
    ) -> Result<(), Box<dyn Error>> {
        for id in ready {
            let Some(fd) = self.hub.subscriber_fd(id) else {
                self.remove_subscriber(id);
                continue;
            };
            if self.hub.is_framed(id) {
                if let Some(req_cb) = on_request.as_deref_mut() {
                    // Process at most one framed message per turn so pipelined commands publish
                    // events before a trailing unsubscribe and share turns fairly.
                    let left = self.turn_budgets.entry(id).or_insert(self.tick_budget);
                    if *left > 0 {
                        let mut emitted = Vec::new();
                        match self.hub.read_subscriber(id, left) {
                            SubscriberRead::Pending | SubscriberRead::Eof => {}
                            SubscriberRead::Error => {
                                self.remove_subscriber(id);
                                continue;
                            }
                            SubscriberRead::Frame(bytes) => {
                                let reply = handle_subscriber_frame(
                                    &mut self.hub,
                                    id,
                                    &bytes,
                                    req_cb,
                                    &mut emitted,
                                );
                                if !self.hub.enqueue_framed_reply(id, &reply) {
                                    self.remove_subscriber(id);
                                    continue;
                                }
                            }
                        }
                        if !emitted.is_empty() {
                            self.publish(emitted)?;
                        }
                    }
                }
                if self.hub.subscriber_fd(id).is_none() {
                    self.remove_subscriber(id);
                    continue;
                }
                if self.hub.wants_write(id) {
                    self.flush_budgeted(id)?;
                }
                if self.hub.is_read_closed(id) && !self.hub.wants_write(id) {
                    self.hub.remove_subscriber(id);
                    self.remove_subscriber(id);
                } else {
                    let state = if self.hub.wants_write(id) {
                        SubscriberState::Writable
                    } else {
                        SubscriberState::Idle
                    };
                    self.sync_subscriber(id, state)?;
                }
                continue;
            }
            if is_hung_up(fd) {
                self.hub.remove_subscriber(id);
                self.remove_subscriber(id);
                continue;
            }
            if self.hub.wants_write(id) {
                self.flush_budgeted(id)?;
            }
        }
        Ok(())
    }

    fn sync_peer(&mut self, id: PeerId, next: PeerInterest) -> Result<(), Box<dyn Error>> {
        let interest = match next {
            PeerInterest::Read => Interest::READ,
            PeerInterest::Write => Interest::WRITE,
            // Suppress EPOLLIN/EPOLLOUT so a half-closed peer never spins, while keeping EPOLLHUP.
            PeerInterest::Wait => Interest::EMPTY,
            PeerInterest::Closed => {
                self.remove_peer(id);
                return Ok(());
            }
        };
        if let Some(watch) = self.peers.get_mut(&id) {
            return Ok(update_watch(&self.handle, watch, next, interest)?);
        }
        let Some(fd) = self.server.peer_fd(id) else {
            return Ok(());
        };
        let wake = Rc::clone(&self.pending);
        let watch = register_watch(&self.handle, fd, next, interest, move || {
            wake.borrow_mut().ready.insert(id);
        })?;
        self.peers.insert(id, watch);
        Ok(())
    }

    fn sync_subscriber(
        &mut self,
        id: SubscriberId,
        next: SubscriberState,
    ) -> Result<(), Box<dyn Error>> {
        // Legacy peers half-closed write, so EPOLLIN would spin; framed peers keep READ armed.
        // shortcut: slow subscribers drop on queue overflow without a write-stall timer, add a deadline in phase 2.
        let want_read = self.hub.wants_read(id);
        let (state, interest) = match next {
            SubscriberState::Idle if want_read => ((true, false), Interest::READ),
            SubscriberState::Idle => ((false, false), Interest::EMPTY),
            SubscriberState::Writable if want_read => ((true, true), Interest::BOTH),
            SubscriberState::Writable => ((false, true), Interest::WRITE),
            SubscriberState::Dropped => {
                self.remove_subscriber(id);
                return Ok(());
            }
        };
        if let Some(watch) = self.subscribers.get_mut(&id) {
            return Ok(update_watch(&self.handle, watch, state, interest)?);
        }
        let Some(fd) = self.hub.subscriber_fd(id) else {
            return Ok(());
        };
        let wake = Rc::clone(&self.pending);
        let watch = match register_watch(&self.handle, fd, state, interest, move || {
            wake.borrow_mut().subscribers.insert(id);
        }) {
            Ok(watch) => watch,
            Err(err) => {
                self.hub.remove_subscriber(id);
                self.turn_budgets.remove(&id);
                return Err(err);
            }
        };
        self.subscribers.insert(id, watch);
        Ok(())
    }

    fn remove_peer(&mut self, id: PeerId) {
        if self.reload_waiter == Some(id) {
            self.reload_waiter = None;
        }
        if let Some(watch) = self.peers.remove(&id) {
            self.handle.remove(watch.token);
        }
    }

    fn remove_subscriber(&mut self, id: SubscriberId) {
        self.turn_budgets.remove(&id);
        if let Some(watch) = self.subscribers.remove(&id) {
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

fn resolve_ipc_target(state: &State, parsed: Vec<TargetSelector>) -> Result<Target, CommandError> {
    if parsed.as_slice() == [TargetSelector::Core] {
        return Ok(Target::Core);
    }
    let mut steps = Vec::with_capacity(parsed.len());
    for selector in parsed {
        match selector {
            TargetSelector::Core => {
                return Err(CommandError::command("invalid selector chain"));
            }
            other => steps.push(to_target_step(other)),
        }
    }
    state.core.resolve_target(&steps)
}

fn to_target_step(selector: TargetSelector) -> TargetStep {
    match selector {
        TargetSelector::Core => unreachable!("handled in resolve_ipc_target"),
        TargetSelector::Group(name) => TargetStep::Group(name),
        TargetSelector::Layout(key) => TargetStep::Layout(key.map(|k| match k {
            LayoutSelector::Index(i) => LayoutKey::Index(i),
            LayoutSelector::Name(name) => LayoutKey::Name(name),
        })),
        TargetSelector::Window(id) => TargetStep::Window(id.map(WindowId)),
        TargetSelector::Screen(idx) => TargetStep::Screen(idx),
    }
}

fn handle_subscriber_frame(
    hub: &mut SubscriberHub,
    id: SubscriberId,
    bytes: &[u8],
    on_request: &mut RequestCb<'_>,
    emitted: &mut Vec<LiveEvent>,
) -> Reply {
    let mut update = |filter, add| {
        let event_list = |events: Vec<EventKind>| {
            Value::Array(
                events
                    .into_iter()
                    .map(|e| Value::String(e.as_str().to_owned()))
                    .collect(),
            )
        };
        match hub.update_subscription(id, &filter, add) {
            Some(active) => Reply(Status::Success, event_list(active)),
            None => Reply(
                Status::CommandError,
                Value::String("subscriber closed".into()),
            ),
        }
    };
    match decode_framed_message(bytes) {
        Ok(FramedMessage::EventsSubscribe(filter)) => update(filter, true),
        Ok(FramedMessage::EventsUnsubscribe(filter)) => update(filter, false),
        Ok(FramedMessage::Command(req)) => match on_request(req, emitted) {
            RequestAction::Reply(reply) => reply,
            RequestAction::Subscribe(_) => Reply(
                Status::CommandError,
                Value::String("use events_subscribe on framed IPC connections".into()),
            ),
            RequestAction::Defer => Reply(
                Status::CommandError,
                Value::String("reload_config is not supported on an event stream".into()),
            ),
        },
        Err(reply) => reply,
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

fn opt_str_arg(
    name: &str,
    value: Option<Value>,
    lifted: bool,
) -> Result<Option<String>, CommandError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(Value::Number(n)) if lifted && (n.is_u64() || n.is_i64()) => Ok(Some(n.to_string())),
        Some(_) => Err(CommandError::exception(format!(
            "expected str or null for {name}"
        ))),
    }
}

/// Handle `core.set_keymap` and `core.get_inputs` with lock-gate and arg checks.
pub(crate) fn dispatch_core(
    state: &mut State,
    name: &str,
    args: &[Value],
    kwargs: &serde_json::Map<String, Value>,
    lifted: bool,
) -> Option<Result<Value, CommandError>> {
    if !matches!(name, "set_keymap" | "get_inputs") {
        return None;
    }
    if state.core.is_locked() {
        return Some(Err(CommandError::command(format!(
            "{name} cannot be called when session is locked."
        ))));
    }
    Some(match name {
        "get_inputs" => {
            if !args.is_empty() || !kwargs.is_empty() {
                Err(CommandError::exception(
                    "get_inputs takes no arguments".to_owned(),
                ))
            } else {
                Ok(crate::input::keyboard::inputs_json(state))
            }
        }
        "set_keymap" => {
            const NAMES: [&str; 3] = ["layout", "options", "variant"];
            if args.len() > NAMES.len() {
                return Some(Err(CommandError::exception(
                    "set_keymap takes at most 3 positional arguments",
                )));
            }
            let mut slots: [Option<Value>; 3] = [None, None, None];
            for (val, slot) in args.iter().zip(&mut slots) {
                *slot = Some(val.clone());
            }
            for (key, val) in kwargs {
                let Some(slot) = NAMES
                    .iter()
                    .position(|&n| n == key.as_str())
                    .and_then(|idx| slots.get_mut(idx))
                else {
                    return Some(Err(CommandError::exception(format!(
                        "unexpected keyword argument: {key}"
                    ))));
                };
                if slot.is_some() {
                    return Some(Err(CommandError::exception(format!(
                        "duplicate argument: {key}"
                    ))));
                }
                *slot = Some(val.clone());
            }
            let [layout, options, variant] = slots;
            (|| {
                let layout = opt_str_arg("layout", layout, lifted)?;
                let options = opt_str_arg("options", options, lifted)?;
                let variant = opt_str_arg("variant", variant, lifted)?;
                crate::input::keyboard::set_keymap(
                    state,
                    layout.as_deref(),
                    options.as_deref(),
                    variant.as_deref(),
                )
                .map_err(CommandError::command)?;
                Ok(Value::Null)
            })()
        }
        _ => return None,
    })
}

/// Route one IPC request through `State::dispatch_command` outside the reducer.
pub(crate) fn dispatch(state: &mut State, request: Request) -> RequestAction {
    let Request(selectors, name, args, kwargs, lifted) = request;
    if let [(obj, None)] = selectors.as_slice()
        && obj == "core"
        && let Some(res) = dispatch_core(state, &name, &args, &kwargs, lifted)
    {
        return match res {
            Ok(value) => RequestAction::Reply(Reply(Status::Success, value)),
            Err(err) => RequestAction::Reply(error_reply(err)),
        };
    }
    let parsed = match parse_selectors(&selectors) {
        Ok(parsed) => parsed,
        Err(message) => return RequestAction::Reply(error_reply(CommandError::command(message))),
    };
    match resolve_ipc_target(state, parsed)
        .and_then(|target| state.dispatch_command(&target, &name, &args, &kwargs, lifted))
    {
        Ok((_, true)) => match state.request_reload() {
            Ok(()) => RequestAction::Defer,
            Err(err) => {
                state.log_reload_error(&err);
                RequestAction::Reply(Reply(Status::CommandError, Value::String(err)))
            }
        },
        Ok((value, false)) => RequestAction::Reply(Reply(Status::Success, value)),
        Err(err) => RequestAction::Reply(error_reply(err)),
    }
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
    use qtile_ipc::{
        call,
        events::{EventMessage, subscribe_stream},
    };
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
        hub: SubscriberHub,
        handle: &LoopHandle<'l, D>,
    ) -> Result<IpcRuntime<'l, D>, Box<dyn Error>> {
        let _guard = UMASK_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        IpcRuntime::bind(path, config, hub, handle)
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
        let mut ipc = bind_locked(path.clone(), config, SubscriberHub::new(), &handle)?;
        assert_eq!(
            fs::symlink_metadata(tmp.0.join("qtile"))?.mode() & 0o777,
            0o700
        );
        assert_eq!(fs::symlink_metadata(&path)?.mode() & 0o777, 0o600);
        assert!(bind_locked(path.clone(), config, SubscriberHub::new(), &handle).is_err());
        assert!(fs::symlink_metadata(&path).is_ok());
        fs::write(&other, b"keep")?;

        let mut ticks = 0usize;
        let mut stalled = UnixStream::connect(&path)?;
        stalled.write_all(b"[[], \"stat")?;
        events.dispatch(Some(WAIT), &mut ticks)?;
        ipc.poll(|req, _| dispatch(&mut state, req))?;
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
                ipc.poll(|req, _| dispatch(&mut state, req))?;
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
        let mut ipc = bind_locked(path.clone(), config, SubscriberHub::new(), &events.handle())?;
        assert!(ipc.timer.is_none());
        events.dispatch(Some(Duration::ZERO), &mut ())?;
        assert!(!ipc.pending.borrow().accept && !ipc.pending.borrow().sweep);

        // A peer that closes before the timeout must disarm the timer right away.
        let quick = UnixStream::connect(&path)?;
        events.dispatch(Some(WAIT), &mut ())?;
        ipc.poll(|_, _| RequestAction::Reply(Reply(Status::Success, Value::Null)))?;
        assert!(ipc.timer.is_some());
        drop(quick);
        events.dispatch(Some(WAIT), &mut ())?;
        ipc.poll(|_, _| RequestAction::Reply(Reply(Status::Success, Value::Null)))?;
        assert!(ipc.peers.is_empty() && ipc.timer.is_none());

        let mut stalled = UnixStream::connect(&path)?;
        stalled.write_all(b"[")?;
        events.dispatch(Some(WAIT), &mut ())?;
        ipc.poll(|_, _| RequestAction::Reply(Reply(Status::Success, Value::Null)))?;
        assert_eq!(ipc.peers.len(), 1);
        assert!(ipc.timer.is_some());

        let deadline = Instant::now() + WAIT;
        while !ipc.peers.is_empty() {
            assert!(Instant::now() < deadline, "idle sweep did not fire");
            events.dispatch(Some(Duration::from_millis(200)), &mut ())?;
            ipc.poll(|_, _| RequestAction::Reply(Reply(Status::Success, Value::Null)))?;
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
        let mut ipc = bind_locked(path.clone(), config, SubscriberHub::new(), &events.handle())?;
        let mut clients = Vec::new();
        for _ in 0..3 {
            let stream = UnixStream::connect(&path)?;
            stream.set_read_timeout(Some(WAIT))?;
            events.dispatch(Some(WAIT), &mut ())?;
            ipc.poll(|_, _| RequestAction::Reply(Reply(Status::Success, Value::Null)))?;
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
            ipc.poll(|req, _| {
                seen.push(req.1);
                RequestAction::Reply(Reply(Status::Success, payload.clone()))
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
            ipc.poll(|_, _| RequestAction::Reply(Reply(Status::Success, Value::Null)))?;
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
        let mut ipc = bind_locked(path.clone(), config, SubscriberHub::new(), &events.handle())?;
        let mut open = || -> Result<UnixStream, Box<dyn Error>> {
            let stream = UnixStream::connect(&path)?;
            stream.set_read_timeout(Some(WAIT))?;
            events.dispatch(Some(WAIT), &mut ())?;
            ipc.poll(|_, _| RequestAction::Reply(Reply(Status::Success, Value::Null)))?;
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
            ipc.poll(|req, _| {
                tick_seen.push(req.1);
                RequestAction::Reply(Reply(Status::Success, json!("ok")))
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
                if ipc.service(state)? {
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
        let mut ipc = bind_locked(
            path.clone(),
            ServerConfig::default(),
            SubscriberHub::new(),
            &events.handle(),
        )?;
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

    fn two_group_core(size: OutputSize) -> Core {
        let cols = NonZeroU32::new(2).unwrap();
        Core::with_groups(
            size,
            ["a", "b"].map(|name| {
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
        .unwrap()
    }

    fn pump_state(
        events: &mut EventLoop<'_, ()>,
        ipc: &mut IpcRuntime<'_, ()>,
        state: &mut State,
        timeout: Duration,
    ) -> Result<(), Box<dyn Error>> {
        events.dispatch(Some(timeout), &mut ())?;
        ipc.service(state)?;
        Ok(())
    }

    fn read_line_raw(stream: &mut UnixStream) -> io::Result<String> {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            if stream.read(&mut byte)? == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
            }
            let [b] = byte;
            if b == b'\n' {
                return String::from_utf8(buf)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
            }
            buf.push(b);
        }
    }

    #[test]
    fn live_loop_streams_events_rejects_bad_and_cleans_disconnect() -> Result<(), Box<dyn Error>> {
        use EventKind::{ClientFocus, ClientKilled, ClientManaged, LayoutChange};
        let (mut display, mut state) =
            setup_with(two_group_core(OutputSize::new(800, 600).unwrap()), None);
        let tmp = TempDir::new()?;
        let path = server::socket_path("qtile-1", Some(tmp.0.as_os_str()), None)?;
        let mut events = EventLoop::<()>::try_new()?;
        let config = ServerConfig {
            max_io_bytes_per_tick: 16,
            ..ServerConfig::default()
        };
        let mut ipc = bind_locked(
            path.clone(),
            config,
            SubscriberHub::with_limits(2, 64 * 1024, 64),
            &events.handle(),
        )?;

        for bad in [
            json!([[], "subscribe", [], {}, true]),
            json!([[], "subscribe", ["bogus"], {}, true]),
            json!([[], "subscribe", [1], {}, true]),
            json!([[], "subscribe", ["client_focus"], {"x": 1}, true]),
            json!([[["group", "a"]], "subscribe", ["client_focus"], {}, true]),
        ] {
            let (st, msg) = pump_rpc(&path, bad, &mut events, &mut ipc, &mut display, &mut state)?;
            assert_eq!(st, Status::CommandError, "{msg}");
        }
        assert!(ipc.subscribers.is_empty() && ipc.hub.subscriber_count() == 0);

        // Fragmented subscribe request and ack must promote cleanly and return WRITE -> EMPTY.
        let all = [ClientManaged, ClientFocus, ClientKilled, LayoutChange];
        let mut saw_writable = false;
        let mut sub = std::thread::scope(|scope| -> Result<_, Box<dyn Error>> {
            let job = scope.spawn(|| subscribe_stream(UnixStream::connect(&path)?, &all, WAIT));
            let deadline = Instant::now() + WAIT;
            while !job.is_finished()
                || ipc.subscribers.len() != 1
                || ipc.subscribers.values().any(|w| w.interest.1)
            {
                assert!(Instant::now() < deadline, "subscribe timed out");
                pump_state(&mut events, &mut ipc, &mut state, Duration::from_millis(5))?;
                saw_writable |= ipc.subscribers.values().any(|w| {
                    let armed = w.dispatcher.as_source_ref().interest;
                    w.interest.1 && armed.writable && !armed.readable
                });
            }
            Ok(job.join().map_err(|_| "subscriber panicked")??)
        })?;
        assert!(saw_writable, "expected fragmented WRITE interest");

        // Second raw subscriber checks wire ack and hits the subscriber cap on a third peer.
        let mut raw = UnixStream::connect(&path)?;
        raw.set_read_timeout(Some(WAIT))?;
        raw.write_all(br#"[[],"subscribe",["client_focus"],{},true]"#)?;
        raw.shutdown(Shutdown::Write)?;
        let deadline = Instant::now() + WAIT;
        while ipc.subscribers.len() != 2 || ipc.subscribers.values().any(|w| w.interest.1) {
            assert!(Instant::now() < deadline, "raw subscribe timed out");
            pump_state(&mut events, &mut ipc, &mut state, Duration::from_millis(5))?;
        }
        assert_eq!(
            read_line_raw(&mut raw)?,
            r#"{"ok":true,"events":["client_focus"]}"#
        );
        assert_eq!(
            pump_rpc(
                &path,
                json!([[], "subscribe", ["client_focus"], {}, true]),
                &mut events,
                &mut ipc,
                &mut display,
                &mut state,
            )?,
            (Status::CommandError, json!("subscriber limit reached"))
        );

        // Idle half-closed subscribers must neither arm the idle timer nor spin epoll.
        assert!(ipc.peers.is_empty() && ipc.timer.is_none());
        assert!(
            ipc.server
                .sweep_idle(Instant::now() + Duration::from_secs(60))
                .is_empty()
        );
        events.dispatch(Some(Duration::ZERO), &mut ())?;
        assert!(ipc.pending.borrow().subscribers.is_empty());
        assert!(ipc.subscribers.values().all(|w| {
            let armed = w.dispatcher.as_source_ref().interest;
            !armed.readable && !armed.writable
        }));

        // Closing an idle subscriber triggers HUP cleanup without publishing any event.
        drop(raw);
        let deadline = Instant::now() + WAIT;
        while ipc.subscribers.len() != 1 {
            assert!(Instant::now() < deadline, "idle disconnect not reaped");
            pump_state(&mut events, &mut ipc, &mut state, Duration::from_millis(50))?;
        }
        assert_eq!(ipc.hub.subscriber_count(), 1);

        let mut a = Harness::connect(&mut display, &mut state)?;
        let wa = map_window(&mut a, &mut display, &mut state, "one", (2, 2), 0)?;
        let mut b = Harness::connect(&mut display, &mut state)?;
        let wb = map_window(&mut b, &mut display, &mut state, "two", (2, 2), 0)?;
        for (wire, want) in [
            (json!([[], "next_layout", [], {}, true]), Status::Success),
            (json!([[], "next_layout", ["b"], {}, true]), Status::Success),
            (
                json!([[["layout", null]], "left", [], {}, true]),
                Status::Success,
            ),
            (
                json!([[["window", null]], "togroup", ["b"], {}, true]),
                Status::Success,
            ),
            (
                json!([[["group", "b"]], "toscreen", [], {}, true]),
                Status::Success,
            ),
            (
                json!([[["group", "b"]], "toscreen", [], {}, true]),
                Status::Success,
            ),
            (json!([[], "restart", [], {}, true]), Status::CommandError),
            (
                json!([[["window", 1]], "togroup", ["a", true], {}, false]),
                Status::Success,
            ),
        ] {
            let (st, _) = pump_rpc(&path, wire, &mut events, &mut ipc, &mut display, &mut state)?;
            assert_eq!(st, want);
        }
        wa.top.destroy();
        a.sync(&mut display, &mut state)?;
        wb.top.destroy();
        b.sync(&mut display, &mut state)?;
        ipc.publish(state.events.drain(..))?;
        let deadline = Instant::now() + WAIT;
        while ipc.subscribers.values().any(|w| w.interest.1) {
            assert!(Instant::now() < deadline, "event flush timed out");
            pump_state(&mut events, &mut ipc, &mut state, Duration::from_millis(5))?;
        }
        assert_eq!(
            pump_rpc(
                &path,
                json!([[], "status", [], {}, true]),
                &mut events,
                &mut ipc,
                &mut display,
                &mut state,
            )?,
            (Status::Success, json!("OK"))
        );

        drop(ipc);
        let got: Vec<EventMessage> = sub.by_ref().collect::<io::Result<_>>()?;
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
                ev(1, ClientManaged, Some(1), Some("a"), None),
                ev(2, ClientFocus, Some(1), None, None),
                ev(3, ClientManaged, Some(2), Some("a"), None),
                ev(4, ClientFocus, Some(2), None, None),
                ev(5, LayoutChange, None, Some("a"), Some("columns")),
                ev(6, LayoutChange, None, Some("b"), Some("columns")),
                ev(7, ClientFocus, Some(1), None, None),
                ev(8, ClientFocus, Some(2), None, None),
                ev(9, ClientFocus, Some(1), None, None),
                ev(10, LayoutChange, None, Some("b"), Some("columns")),
                ev(11, LayoutChange, None, Some("a"), Some("columns")),
                ev(12, ClientKilled, Some(1), None, None),
                ev(13, ClientFocus, Some(2), None, None),
                ev(14, ClientKilled, Some(2), None, None),
                ev(15, ClientFocus, None, None, None),
            ]
        );
        Ok(())
    }

    #[test]
    fn live_loop_drops_slow_subscriber_keeps_healthy_and_reconnects() -> Result<(), Box<dyn Error>>
    {
        let size = OutputSize::new(40, 20).unwrap();
        let mut display = Display::<State>::new()?;
        let mut state = State::new(
            &display.handle(),
            "qtile-1".into(),
            size,
            two_group_core(size),
            None,
        )?;
        let mut backend = Headless::new(size)?;
        assert!(backend.present(&mut state)?);
        let mut a = Harness::connect(&mut display, &mut state)?;
        let _wa = map_window(
            &mut a,
            &mut display,
            &mut state,
            "one",
            (40, 20),
            0xffff_0000,
        )?;
        let mut b = Harness::connect(&mut display, &mut state)?;
        let _wb = map_window(
            &mut b,
            &mut display,
            &mut state,
            "two",
            (40, 20),
            0xff00_ff00,
        )?;
        assert!(backend.present(&mut state)?);
        let frame_before = backend.seq();

        let tmp = TempDir::new()?;
        let path = server::socket_path("qtile-1", Some(tmp.0.as_os_str()), None)?;
        let mut events = EventLoop::<()>::try_new()?;
        let mut ipc = bind_locked(
            path.clone(),
            ServerConfig::default(),
            SubscriberHub::with_limits(4, 2048, 8),
            &events.handle(),
        )?;
        // Drain pre-subscribe map events so seq advances and new subscribers never replay them.
        ipc.publish(state.events.drain(..))?;

        let mut slow = UnixStream::connect(&path)?;
        slow.set_read_timeout(Some(WAIT))?;
        rustix::net::sockopt::set_socket_recv_buffer_size(&slow, 4096)?;
        slow.write_all(br#"[[],"subscribe",["layout_change"],{},true]"#)?;
        slow.shutdown(Shutdown::Write)?;
        pump_state(&mut events, &mut ipc, &mut state, WAIT)?;
        assert_eq!(
            read_line_raw(&mut slow)?,
            r#"{"ok":true,"events":["layout_change"]}"#
        );
        let slow_id = *ipc.hub.subscriber_ids().first().unwrap();
        rustix::net::sockopt::set_socket_send_buffer_size(
            ipc.hub.subscriber_fd(slow_id).unwrap(),
            4096,
        )?;

        let fast_path = path.clone();
        let (acked_tx, acked_rx) = std::sync::mpsc::channel();
        let fast_reader = std::thread::spawn(move || -> io::Result<Vec<u64>> {
            let sub = subscribe_stream(
                UnixStream::connect(&fast_path)?,
                &[EventKind::LayoutChange],
                WAIT,
            )?;
            let _ = acked_tx.send(());
            sub.map(|r| r.map(|m| m.seq)).collect()
        });
        let deadline = Instant::now() + WAIT;
        while acked_rx.try_recv().is_err() {
            assert!(Instant::now() < deadline, "fast subscribe timed out");
            pump_state(&mut events, &mut ipc, &mut state, Duration::from_millis(5))?;
        }
        assert_eq!(ipc.subscribers.len(), 2);

        let mut sent = 0_u64;
        let mut saw_backpressure = false;
        while ipc.subscribers.contains_key(&slow_id) && sent < 200 {
            let (st, _) = pump_rpc(
                &path,
                json!([[], "next_layout", ["b"], {}, true]),
                &mut events,
                &mut ipc,
                &mut display,
                &mut state,
            )?;
            assert_eq!(st, Status::Success);
            sent += 1;
            if !saw_backpressure && ipc.subscribers.get(&slow_id).is_some_and(|w| w.interest.1) {
                saw_backpressure = true;
                // While slow is stalled with queued data, status and frames keep moving.
                assert_eq!(
                    pump_rpc(
                        &path,
                        json!([[], "status", [], {}, true]),
                        &mut events,
                        &mut ipc,
                        &mut display,
                        &mut state,
                    )?,
                    (Status::Success, json!("OK"))
                );
                assert_eq!(
                    pump_rpc(
                        &path,
                        json!([[], "next_layout", [], {}, true]),
                        &mut events,
                        &mut ipc,
                        &mut display,
                        &mut state,
                    )?
                    .0,
                    Status::Success
                );
                sent += 1;
                assert!(backend.present(&mut state)?);
                assert!(backend.seq() > frame_before);
                assert_eq!(
                    (backend.pixel(10, 5)?, backend.pixel(30, 10)?),
                    (0xffff_0000, 0xff00_ff00)
                );
            }
        }
        assert!(saw_backpressure, "slow subscriber never hit backpressure");
        assert!(!ipc.subscribers.contains_key(&slow_id), "slow not dropped");
        assert!(ipc.hub.subscriber_fd(slow_id).is_none());
        assert_eq!(ipc.subscribers.len(), 1);

        // Dropping the slow subscriber must also close its duped calloop fd immediately.
        let mut slow_buf = Vec::new();
        slow.read_to_end(&mut slow_buf)?;
        let slow_lines = slow_buf.iter().filter(|&&b| b == b'\n').count() as u64;
        assert!(slow_lines < sent, "expected loss: {slow_lines} vs {sent}");

        // Reconnect and query current state, then verify only subsequent events arrive.
        let (st, groups) = pump_rpc(
            &path,
            json!([[], "get_groups", [], {}, true]),
            &mut events,
            &mut ipc,
            &mut display,
            &mut state,
        )?;
        assert_eq!(st, Status::Success);
        assert_eq!(groups.pointer("/a/layout"), Some(&json!("columns")));
        let mut cmd_first = UnixStream::connect(&path)?;
        cmd_first.set_read_timeout(Some(WAIT))?;
        cmd_first.write_all(br#"[[],"next_layout",["b"],{},true]"#)?;
        cmd_first.shutdown(Shutdown::Write)?;
        let mut rejoined = UnixStream::connect(&path)?;
        rejoined.set_read_timeout(Some(WAIT))?;
        rejoined.write_all(br#"[[],"subscribe",["layout_change"],{},true]"#)?;
        rejoined.shutdown(Shutdown::Write)?;
        pump_state(&mut events, &mut ipc, &mut state, WAIT)?;
        sent += 1;
        let mut cmd_reply = Vec::new();
        cmd_first.read_to_end(&mut cmd_reply)?;
        assert_eq!(
            serde_json::from_slice::<Reply>(&cmd_reply)?.0,
            Status::Success
        );
        assert_eq!(
            read_line_raw(&mut rejoined)?,
            r#"{"ok":true,"events":["layout_change"]}"#
        );

        assert_eq!(
            pump_rpc(
                &path,
                json!([[], "next_layout", [], {}, true]),
                &mut events,
                &mut ipc,
                &mut display,
                &mut state,
            )?
            .0,
            Status::Success
        );
        sent += 1;
        let deadline = Instant::now() + WAIT;
        while ipc.subscribers.values().any(|w| w.interest.1) {
            assert!(Instant::now() < deadline, "final event flush timed out");
            pump_state(&mut events, &mut ipc, &mut state, Duration::from_millis(5))?;
        }
        drop(ipc);

        let mut rejoined_rest = String::new();
        rejoined.read_to_string(&mut rejoined_rest)?;
        let rejoined_msgs: Vec<EventMessage> = rejoined_rest
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        assert_eq!(
            rejoined_msgs,
            vec![EventMessage {
                seq: 4 + sent,
                event: EventKind::LayoutChange,
                window_id: None,
                group: Some("a".into()),
                layout: Some("max".into()),
            }]
        );
        let fast_seqs = fast_reader.join().map_err(|_| "fast reader panicked")??;
        assert_eq!(fast_seqs, (5..=4 + sent).collect::<Vec<_>>());
        Ok(())
    }

    #[test]
    fn publish_caps_bytes_per_subscriber_across_burst() -> Result<(), Box<dyn Error>> {
        let tmp = TempDir::new()?;
        let path = server::socket_path("qtile-1", Some(tmp.0.as_os_str()), None)?;
        let mut events = EventLoop::<()>::try_new()?;
        let config = ServerConfig {
            max_io_bytes_per_tick: 60,
            ..ServerConfig::default()
        };
        let mut ipc = bind_locked(path.clone(), config, SubscriberHub::new(), &events.handle())?;
        let mut client = UnixStream::connect(&path)?;
        client.set_read_timeout(Some(WAIT))?;
        client.write_all(br#"[[],"subscribe",["client_focus"],{},true]"#)?;
        client.shutdown(Shutdown::Write)?;
        let deadline = Instant::now() + WAIT;
        while ipc.subscribers.is_empty() || ipc.subscribers.values().any(|w| w.interest.1) {
            assert!(Instant::now() < deadline, "subscribe timed out");
            events.dispatch(Some(WAIT), &mut ())?;
            ipc.poll(|_, _| RequestAction::Reply(Reply(Status::Success, Value::Null)))?;
        }
        assert_eq!(
            read_line_raw(&mut client)?,
            r#"{"ok":true,"events":["client_focus"]}"#
        );
        // Start a fresh turn so the ack bytes do not reduce the burst budget below.
        ipc.poll(|_, _| RequestAction::Reply(Reply(Status::Success, Value::Null)))?;

        // Each focus line is 47 bytes (< 60), so two lines must stop at 60 bytes and arm WRITE.
        ipc.publish([1, 2].map(|id| LiveEvent {
            kind: EventKind::ClientFocus,
            window_id: Some(id),
            group: None,
            layout: None,
        }))?;
        assert!(ipc.subscribers.values().all(|w| w.interest.1));
        client.set_nonblocking(true)?;
        let mut buf = [0u8; 256];
        assert_eq!(client.read(&mut buf)?, 60);
        assert_eq!(
            client.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        Ok(())
    }

    #[test]
    fn turn_shares_subscriber_budget_across_commands_and_publish() -> Result<(), Box<dyn Error>> {
        let size = OutputSize::new(800, 600).unwrap();
        let cols = NonZeroU32::new(2).unwrap();
        let core = Core::with_groups(
            size,
            [(
                "g".repeat(30),
                vec![
                    Layout::max(true, 0, [0; 4]),
                    Layout::columns(cols, 2, 0, [0; 4], [0; 4]),
                ],
                0,
            )],
        )
        .unwrap();
        let (_display, mut state) = setup_with(core, None);
        let tmp = TempDir::new()?;
        let path = server::socket_path("qtile-1", Some(tmp.0.as_os_str()), None)?;
        let mut events = EventLoop::<()>::try_new()?;
        // Two 29-byte next_layout calls spend 2 * (29 read + 29 decode + 8 reply) = 132 <= 160.
        let config = ServerConfig {
            max_io_bytes_per_tick: 160,
            ..ServerConfig::default()
        };
        let mut ipc = bind_locked(path.clone(), config, SubscriberHub::new(), &events.handle())?;

        let mut sub = UnixStream::connect(&path)?;
        sub.set_read_timeout(Some(WAIT))?;
        sub.write_all(br#"[[],"subscribe",["layout_change"],{},true]"#)?;
        sub.shutdown(Shutdown::Write)?;
        pump_state(&mut events, &mut ipc, &mut state, WAIT)?;
        assert_eq!(
            read_line_raw(&mut sub)?,
            r#"{"ok":true,"events":["layout_change"]}"#
        );
        sub.set_nonblocking(true)?;

        let mut cmds = Vec::new();
        for _ in 0..2 {
            let stream = UnixStream::connect(&path)?;
            stream.set_read_timeout(Some(WAIT))?;
            pump_state(&mut events, &mut ipc, &mut state, WAIT)?;
            cmds.push(stream);
        }
        for stream in &mut cmds {
            stream.write_all(br#"[[],"next_layout",[],{},true]"#)?;
            stream.shutdown(Shutdown::Write)?;
        }

        let read_ready = |stream: &mut UnixStream, out: &mut Vec<u8>| -> io::Result<usize> {
            let start = out.len();
            let mut chunk = [0u8; 512];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => return Ok(out.len() - start),
                    Ok(n) => out.extend_from_slice(chunk.get(..n).unwrap_or_default()),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        return Ok(out.len() - start);
                    }
                    Err(e) => return Err(e),
                }
            }
        };

        // Both commands finish in one turn; their 94- and 90-byte events must cap at 160 bytes.
        events.dispatch(Some(WAIT), &mut ())?;
        assert!(ipc.service(&mut state)?);
        assert!(ipc.peers.is_empty());
        for mut stream in cmds {
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw)?;
            assert_eq!(serde_json::from_slice::<Reply>(&raw)?.0, Status::Success);
        }
        let mut received = Vec::new();
        assert_eq!(read_ready(&mut sub, &mut received)?, 160);
        assert!(ipc.subscribers.values().all(|w| w.interest.1));

        // Next turn drains the 24-byte tail and shares the remaining 136 bytes with publish.
        events.dispatch(Some(WAIT), &mut ())?;
        assert!(!ipc.service(&mut state)?);
        assert!(ipc.subscribers.values().all(|w| !w.interest.1));
        ipc.publish([LiveEvent {
            kind: EventKind::LayoutChange,
            window_id: None,
            group: Some("p".repeat(90)),
            layout: Some("max".into()),
        }])?;
        assert_eq!(read_ready(&mut sub, &mut received)?, 160);
        assert!(ipc.subscribers.values().all(|w| w.interest.1));

        // A third turn resets the budget again and drains the final 14 bytes cleanly.
        events.dispatch(Some(WAIT), &mut ())?;
        assert!(!ipc.service(&mut state)?);
        assert!(ipc.subscribers.values().all(|w| !w.interest.1));
        assert_eq!(read_ready(&mut sub, &mut received)?, 14);
        let seqs: Vec<u64> = std::str::from_utf8(&received)?
            .lines()
            .map(|line| serde_json::from_str::<EventMessage>(line).map(|m| m.seq))
            .collect::<serde_json::Result<_>>()?;
        assert_eq!(seqs, [1, 2, 3]);
        Ok(())
    }

    fn open_ipc_req(sock: &std::path::Path, body: &[u8]) -> io::Result<UnixStream> {
        let mut s = UnixStream::connect(sock)?;
        s.set_read_timeout(Some(WAIT))?;
        s.write_all(body)?;
        s.shutdown(Shutdown::Write)?;
        Ok(s)
    }

    fn read_ipc_reply(mut s: UnixStream) -> Result<Reply, Box<dyn Error>> {
        let mut buf = Vec::new();
        s.read_to_end(&mut buf)?;
        Ok(serde_json::from_slice(&buf)?)
    }

    #[test]
    fn deferred_reload_does_not_block_peers_or_frames_and_cleans_disconnect()
    -> Result<(), Box<dyn Error>> {
        use qtile_core::keys::{KeyDecision, Modifiers};
        use rustix::fs::{CWD, FileType, Mode as FsMode, mknodat};

        let tmp = TempDir::new()?;
        let sock = tmp.0.join("qtilesocket.reload");
        let cfg = tmp.0.join("config.toml");
        let keys = tmp.0.join("keys.toml");
        let valid_cfg = b"include=['keys.toml']\nscreen=[{width=40,height=20}]\n\
            group=[{name='a'},{name='b'}]\nlayout=[{type='max'},{type='columns'}]\n";
        let valid_keys = b"[[key]]\nbind='control+mod1+space'\nrun=[{cmd='root.next_layout'}]\n";
        fs::write(&cfg, valid_cfg)?;
        fs::write(&keys, valid_keys)?;

        let size = OutputSize::new(40, 20).unwrap();
        let core = Core::with_groups(
            size,
            ["a", "b"].map(|n| (n.into(), vec![Layout::max(true, 0, [0; 4])], 0)),
        )
        .unwrap();
        let (mut display, mut state) = setup_with(core, None);
        let mut backend = Headless::new(size)?;
        backend.present(&mut state)?;
        let mut events = EventLoop::<(bool, bool)>::try_new()?;
        let mut ipc = bind_locked(
            sock.clone(),
            ServerConfig::default(),
            SubscriberHub::new(),
            &events.handle(),
        )?;
        state.attach_reload(&events.handle(), cfg.clone(), |f| f.0 = true)?;

        let mut h = Harness::connect(&mut display, &mut state)?;
        let _win = map_window(
            &mut h,
            &mut display,
            &mut state,
            "one",
            (40, 20),
            0xffff_0000,
        )?;
        let seq_before = backend.seq();

        let open_req = |body: &[u8]| open_ipc_req(&sock, body);
        let read_reply = read_ipc_reply;
        let wait_flag = |events: &mut EventLoop<'_, (bool, bool)>,
                         flags: &mut (bool, bool),
                         label: &str|
         -> Result<(), Box<dyn Error>> {
            let deadline = Instant::now() + WAIT;
            while !flags.0 {
                assert!(Instant::now() < deadline, "{label}");
                events.dispatch(Some(Duration::from_millis(50)), flags)?;
            }
            flags.0 = false;
            Ok(())
        };
        let reload_wire = br#"[[],"reload_config",[],{},true]"#;

        // 1. Hold an in-flight reload and verify no busy-spin, live peers, and frames.
        let release = state.hold_next_reload().ok_or("missing reload worker")?;
        let p1 = open_req(reload_wire)?;
        let mut flags = (false, false);
        events.dispatch(Some(WAIT), &mut flags)?;
        ipc.service(&mut state)?;
        let waiter = ipc.reload_waiter.ok_or("missing reload waiter")?;
        assert_eq!(ipc.server.peer_interest(waiter), PeerInterest::Wait);
        assert_eq!(ipc.peers.get(&waiter).unwrap().interest, PeerInterest::Wait);

        events.dispatch(Some(Duration::from_millis(20)), &mut flags)?;
        assert!(!flags.0 && ipc.pending.borrow().ready.is_empty());

        let p_status = open_req(br#"[[],"status",[],{},true]"#)?;
        let p_dup = open_req(reload_wire)?;
        events.dispatch(Some(WAIT), &mut flags)?;
        ipc.service(&mut state)?;
        let Reply(st, val) = read_reply(p_status)?;
        assert_eq!((st, val), (Status::Success, json!("OK")));
        let Reply(st, val) = read_reply(p_dup)?;
        assert_eq!(
            (st, val),
            (Status::CommandError, json!("reload already in progress"))
        );
        assert_eq!(ipc.reload_waiter, Some(waiter));

        backend.schedule(&events.handle(), state.dirty, |f| f.1 = true)?;
        let deadline = Instant::now() + WAIT;
        while !flags.1 {
            assert!(
                Instant::now() < deadline,
                "frame tick stalled during reload"
            );
            events.dispatch(Some(Duration::from_millis(50)), &mut flags)?;
        }
        flags.1 = false;
        assert!(backend.on_tick(&mut state)?);
        assert!(backend.seq() > seq_before);

        // Release the worker; peer 1 gets Success(null) and all tracking clears.
        drop(release);
        wait_flag(&mut events, &mut flags, "reload did not finish")?;
        let outcome = state.poll_reload().ok_or("missing reload outcome")?;
        assert!(outcome.is_ok(), "{outcome:?}");
        display.flush_clients()?;
        ipc.finish_reload(outcome)?;
        let Reply(st, val) = read_reply(p1)?;
        assert_eq!((st, val), (Status::Success, Value::Null));
        assert!(ipc.peers.is_empty() && ipc.reload_waiter.is_none() && ipc.timer.is_none());
        assert_eq!(ipc.server.peer_count(), 0);

        // 2. Read -> Wait reregister stays quiet on half-close and drops at once on EPOLLHUP.
        let release = state.hold_next_reload().ok_or("missing reload worker")?;
        let mut p_drop = UnixStream::connect(&sock)?;
        let (head, tail) = reload_wire.split_at(4);
        p_drop.write_all(head)?;
        events.dispatch(Some(WAIT), &mut flags)?;
        ipc.service(&mut state)?;
        assert!(ipc.reload_waiter.is_none() && ipc.peers.len() == 1);
        p_drop.write_all(tail)?;
        p_drop.shutdown(Shutdown::Write)?;
        events.dispatch(Some(WAIT), &mut flags)?;
        ipc.service(&mut state)?;
        assert!(ipc.reload_waiter.is_some());
        events.dispatch(Some(Duration::from_millis(20)), &mut flags)?;
        assert!(!flags.0 && ipc.pending.borrow().ready.is_empty());
        drop(p_drop);
        events.dispatch(Some(WAIT), &mut flags)?;
        ipc.service(&mut state)?;
        assert!(!flags.0);
        assert!(ipc.peers.is_empty() && ipc.reload_waiter.is_none() && ipc.timer.is_none());
        assert_eq!(ipc.server.peer_count(), 0);

        drop(release);
        wait_flag(&mut events, &mut flags, "second reload did not finish")?;
        let outcome = state.poll_reload().ok_or("missing second reload outcome")?;
        ipc.finish_reload(outcome)?;
        assert_eq!(ipc.server.peer_count(), 0);

        // 2b. Simultaneous disconnect and reload completion tear down cleanly before poll().
        let release = state.hold_next_reload().ok_or("missing reload worker")?;
        let p_race = open_req(reload_wire)?;
        events.dispatch(Some(WAIT), &mut flags)?;
        ipc.service(&mut state)?;
        drop(p_race);
        drop(release);
        wait_flag(&mut events, &mut flags, "raced reload did not finish")?;
        let outcome = state.poll_reload().ok_or("missing raced reload outcome")?;
        ipc.finish_reload(outcome)?;
        ipc.service(&mut state)?;
        assert!(ipc.peers.is_empty() && ipc.reload_waiter.is_none() && ipc.timer.is_none());
        assert_eq!(ipc.server.peer_count(), 0);

        // 3. Rejected reloads return CommandError and keep core state, bindings, and watches clean.
        enum Keys<'a> {
            File(&'a [u8]),
            Missing,
            Fifo,
        }
        let b_only = b"include=['keys.toml']\nscreen=[{width=40,height=20}]\n\
            group=[{name='b'}]\nlayout=[{type='max'},{type='columns'}]\n";
        let huge_var = "x".repeat(1 << 19);
        let bomb = format!(
            "[vars]\na='{huge_var}'\n\
            [[key]]\nbind='control+mod1+n'\ndesc='$a$a$a'\nrun=[{{cmd='root.next_layout'}}]\n"
        );
        let before = serde_json::to_value(&state.core)?;
        let mods = Modifiers::CONTROL | Modifiers::MOD1;
        let cases: [(&[u8], Keys<'_>, &[&str]); 7] = [
            (
                b"group=[{name='a'}]\nlayout=[\n",
                Keys::File(b""),
                &["config.toml", "line 2"],
            ),
            (valid_cfg, Keys::Missing, &["keys.toml"]),
            (valid_cfg, Keys::Fifo, &["keys.toml", "regular file"]),
            (valid_cfg, Keys::File(bomb.as_bytes()), &["exceeds"]),
            (
                valid_cfg,
                Keys::File(b"[[key]]\nbind='$missing+h'\nrun=[{cmd='root.next_layout'}]\n"),
                &["keys.toml", "line 2", "$missing"],
            ),
            (
                valid_cfg,
                Keys::File(
                    b"[[key]]\nbind='control+mod1+n'\nrun=[{cmd='root.next_layout'}]\n\
                    [[key]]\nbind='mod4+NotARealKey'\nrun=[{cmd='root.next_layout'}]\n",
                ),
                &["keys.toml", "line 5", "unknown key name", "NotARealKey"],
            ),
            (
                b_only,
                Keys::File(b"[[key]]\nbind='control+mod1+n'\nrun=[{cmd='root.next_layout'}]\n"),
                &["cannot remove occupied group"],
            ),
        ];
        for (main_body, keys_kind, needles) in cases {
            fs::write(&cfg, main_body)?;
            let _ = fs::remove_file(&keys);
            match keys_kind {
                Keys::File(body) => fs::write(&keys, body)?,
                Keys::Missing => {}
                Keys::Fifo => mknodat(CWD, &keys, FileType::Fifo, FsMode::from_raw_mode(0o600), 0)?,
            }
            let peer = open_req(reload_wire)?;
            let deadline = Instant::now() + WAIT;
            let mut done = false;
            while !done {
                assert!(Instant::now() < deadline, "error reload timed out");
                events.dispatch(Some(Duration::from_millis(50)), &mut flags)?;
                if mem::take(&mut flags.0)
                    && let Some(outcome) = state.poll_reload()
                {
                    let expected = outcome.clone().err().ok_or("expected reload error")?;
                    ipc.finish_reload(outcome)?;
                    let Reply(st, val) = read_reply(peer.try_clone()?)?;
                    assert_eq!(st, Status::CommandError);
                    assert_eq!(val, Value::String(expected.clone()));
                    for needle in needles {
                        assert!(expected.contains(needle), "missing {needle:?}: {expected}");
                    }
                    done = true;
                }
                ipc.service(&mut state)?;
            }
            assert_eq!(serde_json::to_value(&state.core)?, before);
            assert!(matches!(
                state.seat.keys.on_press(65, mods, "space", false),
                KeyDecision::Consume(_)
            ));
            assert!(state.seat.keys.on_release(65));
            assert_eq!(
                state.seat.keys.on_press(57, mods, "n", false),
                KeyDecision::Forward
            );
            assert!(ipc.peers.is_empty() && ipc.reload_waiter.is_none() && ipc.timer.is_none());
            assert_eq!(ipc.server.peer_count(), 0);
        }
        Ok(())
    }

    #[test]
    fn rejected_reload_with_full_stderr_pipe_does_not_block_ipc() -> Result<(), Box<dyn Error>> {
        use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
        use std::os::fd::AsFd;

        let (mut pipe_r, pipe_w) = io::pipe()?;
        let orig = fcntl_getfl(&pipe_w)?;
        fcntl_setfl(&pipe_w, orig | OFlags::NONBLOCK)?;
        let mut filled = 0usize;
        while let Ok(n @ 1..) =
            rustix::io::retry_on_intr(|| rustix::io::write(&pipe_w, &[b'z'; 4096]))
        {
            filled += n;
        }
        assert!(filled > 0);
        fcntl_setfl(&pipe_w, orig)?;
        // Startup diagnostic skips a full blocking pipe instead of stalling before readiness.
        crate::reload::write_if_ready(pipe_w.as_fd(), b"should-skip\n");

        let tmp = TempDir::new()?;
        let sock = tmp.0.join("qtilesocket.stall");
        let cfg = tmp.0.join("config.toml");
        let keys = tmp.0.join("keys.toml");
        fs::write(
            &cfg,
            b"include=['keys.toml']\nscreen=[{width=40,height=20}]\n\
            group=[{name='a'},{name='b'}]\nlayout=[{type='max'}]\n",
        )?;
        let huge = "\u{00e9}".repeat(100_000);
        fs::write(
            &keys,
            format!("[[key]]\nbind='mod4+{huge}'\nrun=[{{cmd='root.next_layout'}}]\n"),
        )?;

        let size = OutputSize::new(40, 20).unwrap();
        let mut core = Core::with_groups(
            size,
            ["a", "b"].map(|n| (n.into(), vec![Layout::max(true, 0, [0; 4])], 0)),
        )
        .unwrap();
        core.handle(qtile_core::Event::Map("one".into()));
        let (_display, mut state) = setup_with(core, None);
        state.set_reload_log_sink(pipe_w.into());
        let mut events = EventLoop::<bool>::try_new()?;
        let mut ipc = bind_locked(
            sock.clone(),
            ServerConfig::default(),
            SubscriberHub::new(),
            &events.handle(),
        )?;
        state.attach_reload(&events.handle(), cfg.clone(), |ready| *ready = true)?;

        let open_req = |body: &[u8]| open_ipc_req(&sock, body);
        let read_reply = read_ipc_reply;
        let reload_wire = br#"[[],"reload_config",[],{},true]"#;
        let status_wire = br#"[[],"status",[],{},true]"#;

        let mut ready = false;
        let p_reload = open_req(reload_wire)?;
        events.dispatch(Some(WAIT), &mut ready)?;
        ipc.service(&mut state)?;

        // Concurrent status and duplicate reload both reply while the pipe stays full.
        let p_status = open_req(status_wire)?;
        let p_dup = open_req(reload_wire)?;
        events.dispatch(Some(WAIT), &mut ready)?;
        ipc.service(&mut state)?;
        let Reply(st, val) = read_reply(p_status)?;
        assert_eq!((st, val), (Status::Success, json!("OK")));
        let Reply(st, val) = read_reply(p_dup)?;
        assert_eq!(
            (st, val),
            (Status::CommandError, json!("reload already in progress"))
        );

        let deadline = Instant::now() + WAIT;
        while !ready {
            assert!(Instant::now() < deadline, "stalled reload did not reply");
            events.dispatch(Some(Duration::from_millis(50)), &mut ready)?;
        }
        ready = false;
        ipc.finish_reload(state.poll_reload().ok_or("missing reload outcome")?)?;
        let Reply(st, val) = read_reply(p_reload)?;
        assert_eq!(st, Status::CommandError);
        let err = val.as_str().ok_or("expected error string")?.to_owned();
        assert!(err.len() <= crate::reload::MAX_DIAGNOSTIC_BYTES && err.ends_with("..."));
        assert!(err.contains("keys.toml: line 2: unknown key name"), "{err}");

        // Main-thread apply_reload rejection and status also stay non-blocking on a full pipe.
        fs::write(
            &cfg,
            b"screen=[{width=40,height=20}]\ngroup=[{name='b'}]\nlayout=[{type='max'}]\n",
        )?;
        let p_occ = open_req(reload_wire)?;
        let p_status2 = open_req(status_wire)?;
        let deadline = Instant::now() + WAIT;
        while !ready {
            assert!(Instant::now() < deadline, "occupied reload did not reply");
            events.dispatch(Some(Duration::from_millis(50)), &mut ready)?;
            ipc.service(&mut state)?;
        }
        ipc.finish_reload(state.poll_reload().ok_or("missing occupied outcome")?)?;
        let Reply(st, val) = read_reply(p_status2)?;
        assert_eq!((st, val), (Status::Success, json!("OK")));
        let Reply(st, val) = read_reply(p_occ)?;
        assert_eq!(st, Status::CommandError);
        assert!(
            val.as_str()
                .is_some_and(|s| s.contains("cannot remove occupied group"))
        );

        drop(state);
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = tx.send(pipe_r.read_to_end(&mut buf).map(|_| buf));
        });
        let buf = rx.recv_timeout(WAIT)??;
        let _ = reader.join();
        let logged = std::str::from_utf8(buf.get(filled..).unwrap_or_default())?;
        let expected_line = format!("qtile: reload error: {err}\n");
        assert!(expected_line.len() <= 4096);
        assert!(!logged.contains("should-skip"));
        assert!(logged.contains(&expected_line));
        assert!(logged.contains("reload already in progress"));
        assert!(logged.contains("cannot remove occupied group"));
        Ok(())
    }

    #[test]
    fn reload_streams_events_on_success_and_stays_silent_on_failure() -> Result<(), Box<dyn Error>>
    {
        let tmp = TempDir::new()?;
        let sock = tmp.0.join("qtilesocket.reload-ev");
        let cfg = tmp.0.join("config.toml");
        let size = OutputSize::new(40, 20).unwrap();
        let (mut display, mut state) = setup_with(two_group_core(size), None);
        let mut events = EventLoop::<bool>::try_new()?;
        let mut ipc = bind_locked(
            sock.clone(),
            ServerConfig::default(),
            SubscriberHub::new(),
            &events.handle(),
        )?;
        state.attach_reload(&events.handle(), cfg.clone(), |ready| *ready = true)?;

        let mut h = Harness::connect(&mut display, &mut state)?;
        let _win = map_window(&mut h, &mut display, &mut state, "one", (40, 20), 0)?;

        let mut sub = open_ipc_req(
            &sock,
            br#"[[],"subscribe",["client_managed","client_focus","client_killed","layout_change"],{},true]"#,
        )?;
        let mut ready = false;
        events.dispatch(Some(WAIT), &mut ready)?;
        ipc.service(&mut state)?;
        assert_eq!(
            read_line_raw(&mut sub)?,
            r#"{"ok":true,"events":["client_managed","client_focus","client_killed","layout_change"]}"#
        );
        sub.set_nonblocking(true)?;

        let drain_events = |stream: &mut UnixStream| -> Result<Vec<EventMessage>, Box<dyn Error>> {
            let mut raw = Vec::new();
            let mut chunk = [0u8; 512];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => return Err("subscriber closed unexpectedly".into()),
                    Ok(n) => raw.extend_from_slice(chunk.get(..n).unwrap_or_default()),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e.into()),
                }
            }
            assert!(raw.is_empty() || raw.ends_with(b"\n"));
            Ok(std::str::from_utf8(&raw)?
                .lines()
                .map(serde_json::from_str)
                .collect::<serde_json::Result<_>>()?)
        };
        let ev = |seq, event, window_id, group: Option<&str>, layout: Option<&str>| EventMessage {
            seq,
            event,
            window_id,
            group: group.map(Into::into),
            layout: layout.map(Into::into),
        };
        let reload_wire = br#"[[],"reload_config",[],{},true]"#;
        let run_reload = |body: &[u8],
                          events: &mut EventLoop<'_, bool>,
                          ready: &mut bool,
                          display: &mut Display<State>,
                          state: &mut State,
                          ipc: &mut IpcRuntime<'_, bool>|
         -> Result<Status, Box<dyn Error>> {
            fs::write(&cfg, body)?;
            let peer = open_ipc_req(&sock, reload_wire)?;
            let deadline = Instant::now() + WAIT;
            let mut done = false;
            while !done {
                assert!(Instant::now() < deadline, "reload timed out");
                events.dispatch(Some(Duration::from_millis(50)), ready)?;
                if mem::take(ready)
                    && let Some(outcome) = state.poll_reload()
                {
                    display.flush_clients()?;
                    ipc.finish_reload(outcome)?;
                    done = true;
                }
                ipc.service(state)?;
            }
            Ok(read_ipc_reply(peer)?.0)
        };

        // Failed reloads (parse error and occupied-group removal) and reorder-only stay silent.
        for (body, want) in [
            (
                b"group=[{name='a'}]\nlayout=[\n".as_slice(),
                Status::CommandError,
            ),
            (
                b"screen=[{width=40,height=20}]\ngroup=[{name='b'}]\nlayout=[{type='columns'}]\n"
                    .as_slice(),
                Status::CommandError,
            ),
            (
                b"screen=[{width=40,height=20}]\ngroup=[{name='b'},{name='a'}]\n\
                layout=[{type='max'},{type='columns'}]\n"
                    .as_slice(),
                Status::Success,
            ),
        ] {
            let st = run_reload(
                body,
                &mut events,
                &mut ready,
                &mut display,
                &mut state,
                &mut ipc,
            )?;
            assert_eq!(st, want);
            assert!(drain_events(&mut sub)?.is_empty());
        }

        // Replacing layout at index 0 emits for surviving groups only, in new GroupId order.
        let st = run_reload(
            b"screen=[{width=40,height=20}]\ngroup=[{name='b'},{name='a'},{name='c'}]\n\
            layout=[{type='columns'}]\n",
            &mut events,
            &mut ready,
            &mut display,
            &mut state,
            &mut ipc,
        )?;
        assert_eq!(st, Status::Success);
        assert_eq!(
            drain_events(&mut sub)?,
            vec![
                ev(3, EventKind::LayoutChange, None, Some("b"), Some("columns")),
                ev(4, EventKind::LayoutChange, None, Some("a"), Some("columns")),
            ]
        );

        // Removing the active empty group switches to occupied `a`, emitting focus then layout.
        let to_b = open_ipc_req(&sock, br#"[[["group","b"]],"toscreen",[],{},true]"#)?;
        events.dispatch(Some(WAIT), &mut ready)?;
        ipc.service(&mut state)?;
        assert_eq!(read_ipc_reply(to_b)?.0, Status::Success);
        assert_eq!(
            drain_events(&mut sub)?,
            vec![
                ev(5, EventKind::ClientFocus, None, None, None),
                ev(6, EventKind::LayoutChange, None, Some("b"), Some("columns")),
            ]
        );
        let st = run_reload(
            b"screen=[{width=40,height=20}]\ngroup=[{name='a'}]\nlayout=[{type='columns'}]\n",
            &mut events,
            &mut ready,
            &mut display,
            &mut state,
            &mut ipc,
        )?;
        assert_eq!(st, Status::Success);
        assert_eq!(
            drain_events(&mut sub)?,
            vec![
                ev(7, EventKind::ClientFocus, Some(1), None, None),
                ev(8, EventKind::LayoutChange, None, Some("a"), Some("columns")),
            ]
        );
        assert!(ipc.peers.is_empty() && ipc.reload_waiter.is_none());
        assert_eq!(ipc.subscribers.len(), 1);
        Ok(())
    }

    #[test]
    fn framed_6080_enforces_lock_gate_and_live_unsubscribe() -> Result<(), Box<dyn Error>> {
        use qtile_core::{Event, LockState};
        use qtile_ipc::{
            client::{call_envelope, call_framed, subscribe_events},
            envelope::{REPL_UNSUPPORTED, RawEnvelope, ReplyContent},
            frame,
        };

        let size = OutputSize::new(40, 20).unwrap();
        let (mut display, mut state) = setup_with(two_group_core(size), None);
        let tmp = TempDir::new()?;
        let sock = tmp.0.join("qtilesocket.r31");
        let mut events = EventLoop::<()>::try_new()?;
        let mut ipc = bind_locked(
            sock.clone(),
            ServerConfig::default(),
            SubscriberHub::new(),
            &events.handle(),
        )?;

        let framed_cmd = |sel: Vec<(String, Option<qtile_ipc::Selector>)>,
                          name: &str,
                          events: &mut EventLoop<'_, ()>,
                          ipc: &mut IpcRuntime<'_, ()>,
                          state: &mut State|
         -> Result<Reply, Box<dyn Error>> {
            let req = Request(sel, name.into(), vec![], Default::default(), true);
            std::thread::scope(|s| {
                let job = s.spawn(|| -> io::Result<Reply> {
                    call_framed(&UnixStream::connect(&sock)?, &req, WAIT)
                });
                let deadline = Instant::now() + WAIT;
                while !job.is_finished() {
                    assert!(Instant::now() < deadline, "framed RPC timed out");
                    pump_state(events, ipc, state, Duration::from_millis(5))?;
                }
                Ok(job.join().map_err(|_| "client panicked")??)
            })
        };

        // Unlocked command and REPL rejection over framed IPC.
        let r = framed_cmd(vec![], "status", &mut events, &mut ipc, &mut state)?;
        assert_eq!((r.0, r.1), (Status::Success, json!("OK")));
        let repl_reply = std::thread::scope(|s| -> Result<ReplyContent, Box<dyn Error>> {
            let job = s.spawn(|| -> io::Result<RawEnvelope> {
                let env = RawEnvelope {
                    message_type: "repl_start".into(),
                    content: Value::Null,
                };
                call_envelope(&UnixStream::connect(&sock)?, &env, WAIT)
            });
            let deadline = Instant::now() + WAIT;
            while !job.is_finished() {
                assert!(Instant::now() < deadline);
                pump_state(&mut events, &mut ipc, &mut state, Duration::from_millis(5))?;
            }
            Ok(serde_json::from_value(
                job.join().map_err(|_| "client panicked")??.content,
            )?)
        })?;
        assert_eq!(repl_reply.status, Status::CommandError);
        assert_eq!(repl_reply.data, json!(REPL_UNSUPPORTED));

        // Lock session: blocked commands return status 1; allow_when_locked commands succeed.
        state.core.handle(Event::SessionLock(LockState::Locked));
        let blocked = framed_cmd(vec![], "status", &mut events, &mut ipc, &mut state)?;
        assert_eq!(blocked.0, Status::CommandError);
        assert!(
            blocked
                .1
                .as_str()
                .is_some_and(|m| m.contains("session is locked")),
            "{:?}",
            blocked.1
        );
        let cmds = framed_cmd(vec![], "commands", &mut events, &mut ipc, &mut state)?;
        assert_eq!(cmds.0, Status::Success);
        state.core.handle(Event::SessionLock(LockState::Unlocked));

        // Subscribe to all hooks, emit layout_change, unsubscribe, and confirm silence.
        let mut sub = std::thread::scope(|s| -> Result<_, Box<dyn Error>> {
            let job = s.spawn(|| subscribe_events(UnixStream::connect(&sock)?, &[], WAIT));
            let deadline = Instant::now() + WAIT;
            while !job.is_finished() {
                assert!(Instant::now() < deadline);
                pump_state(&mut events, &mut ipc, &mut state, Duration::from_millis(5))?;
            }
            Ok(job.join().map_err(|_| "sub panicked")??)
        })?;
        assert_eq!(sub.events().len(), EventKind::ALL.len());
        let next = framed_cmd(vec![], "next_layout", &mut events, &mut ipc, &mut state)?;
        assert_eq!(next.0, Status::Success);
        let deadline = Instant::now() + WAIT;
        while ipc.subscribers.values().any(|w| w.interest.1) {
            assert!(Instant::now() < deadline);
            pump_state(&mut events, &mut ipc, &mut state, Duration::from_millis(5))?;
        }
        let ev = sub.next_event()?.ok_or("missing events_notify")?;
        assert_eq!(ev.event_name, "layout_change");
        let unsub = std::thread::scope(|s| -> Result<ReplyContent, Box<dyn Error>> {
            let job = s.spawn(|| sub.unsubscribe(&[], WAIT));
            let deadline = Instant::now() + WAIT;
            while !job.is_finished() {
                assert!(Instant::now() < deadline);
                pump_state(&mut events, &mut ipc, &mut state, Duration::from_millis(5))?;
            }
            Ok(job.join().map_err(|_| "unsub panicked")??)
        })?;
        assert_eq!((unsub.status, unsub.data), (Status::Success, json!([])));
        assert!(sub.events().is_empty());

        // Pipelined command + unsubscribe([]) must deliver the emitted event before replying [].
        let res = std::thread::scope(|s| -> Result<_, Box<dyn Error>> {
            let job = s.spawn(|| -> io::Result<Vec<RawEnvelope>> {
                let mut stream = UnixStream::connect(&sock)?;
                stream.set_read_timeout(Some(WAIT))?;
                stream.write_all(&RawEnvelope::events_subscribe(&[]).encode_frame()?)?;
                let ack = frame::read_frame(&stream, Some(Instant::now() + WAIT))?
                    .ok_or_else(|| io::Error::other("missing pipeline ack"))?;
                assert_eq!(
                    RawEnvelope::decode_frame(&ack)
                        .map_err(io::Error::other)?
                        .message_type,
                    "reply"
                );
                let mut both = RawEnvelope::command(&Request(
                    vec![],
                    "next_layout".into(),
                    vec![],
                    Default::default(),
                    true,
                ))?
                .encode_frame()?;
                both.extend_from_slice(&RawEnvelope::events_unsubscribe(&[]).encode_frame()?);
                stream.write_all(&both)?;
                stream.shutdown(Shutdown::Write)?;
                let mut got = Vec::new();
                while let Some(raw) = frame::read_frame(&stream, Some(Instant::now() + WAIT))? {
                    got.push(RawEnvelope::decode_frame(&raw).map_err(io::Error::other)?);
                }
                Ok(got)
            });
            let deadline = Instant::now() + WAIT;
            while !job.is_finished() {
                assert!(Instant::now() < deadline, "pipeline test timed out");
                pump_state(&mut events, &mut ipc, &mut state, Duration::from_millis(5))?;
            }
            Ok(job.join().map_err(|_| "pipeline client panicked")??)
        })?;
        let types: Vec<&str> = res.iter().map(|e| e.message_type.as_str()).collect();
        assert_eq!(types, ["reply", "events_notify", "reply"]);
        assert_eq!(
            res.get(1).and_then(|e| e.content.get("event_name")),
            Some(&json!("layout_change"))
        );
        assert_eq!(
            res.get(2).and_then(|e| e.content.get("data")),
            Some(&json!([]))
        );
        let _ = framed_cmd(vec![], "next_layout", &mut events, &mut ipc, &mut state)?;
        assert_eq!(
            pump_rpc(
                &sock,
                json!([[], "status", [], {}, true]),
                &mut events,
                &mut ipc,
                &mut display,
                &mut state,
            )?,
            (Status::Success, json!("OK"))
        );
        // Oversized !L frame length is rejected with a framed error.
        let mut big = UnixStream::connect(&sock)?;
        big.write_all(&((frame::MAX_FRAME_BYTES as u32) + 1).to_be_bytes())?;
        let raw = std::thread::scope(|s| -> Result<Vec<u8>, Box<dyn Error>> {
            let job = s.spawn(move || -> io::Result<Option<Vec<u8>>> {
                frame::read_frame(&big, Some(Instant::now() + WAIT))
            });
            let deadline = Instant::now() + WAIT;
            while !job.is_finished() {
                assert!(Instant::now() < deadline);
                pump_state(&mut events, &mut ipc, &mut state, Duration::from_millis(5))?;
            }
            Ok(job
                .join()
                .map_err(|_| "oversized reader panicked")??
                .ok_or("missing error")?)
        })?;
        let env = RawEnvelope::decode_frame(&raw)?;
        assert_eq!(env.message_type, "reply");
        let rc: ReplyContent = serde_json::from_value(env.content)?;
        assert_eq!(rc.status, Status::Exception);
        Ok(())
    }

    #[test]
    fn core_cursor_commands_validate_selectors_and_respect_lock() -> Result<(), Box<dyn Error>> {
        use qtile_ipc::Selector;
        use serde_json::Map;
        let size = OutputSize::new(800, 600).ok_or("bad size")?;
        let (_display, mut state) = setup_with(Core::new(size), None);
        let run = |st: &mut State, req: Request| match dispatch(st, req) {
            RequestAction::Reply(reply) => reply,
            RequestAction::Defer | RequestAction::Subscribe(_) => {
                Reply(Status::Exception, Value::Null)
            }
        };
        let req = |sels: Vec<(&str, Option<Selector>)>, cmd: &str| {
            Request(
                sels.into_iter().map(|(o, s)| (o.into(), s)).collect(),
                cmd.into(),
                vec![],
                Map::new(),
                false,
            )
        };
        let Reply(st, cmds) = run(&mut state, req(vec![("core", None)], "commands"));
        assert_eq!(st, Status::Success);
        let list = cmds.as_array().ok_or("commands not array")?;
        for name in ["get_cursor_shape_v1", "hide_cursor", "unhide_cursor"] {
            assert!(list.iter().any(|v| v.as_str() == Some(name)), "{name}");
        }
        assert_eq!(
            run(&mut state, req(vec![("core", None)], "get_cursor_shape_v1")).1,
            json!("default")
        );
        assert!(
            state
                .cursor
                .set_status(smithay::input::pointer::CursorImageStatus::Named(
                    smithay::input::pointer::CursorIcon::Crosshair
                ))
        );
        assert_eq!(
            run(&mut state, req(vec![("core", None)], "get_cursor_shape_v1")).1,
            json!("crosshair")
        );
        state.dirty = false;
        assert_eq!(
            run(&mut state, req(vec![("core", None)], "hide_cursor")).0,
            Status::Success
        );
        assert!(state.cursor.is_hidden() && state.dirty);
        state.dirty = false;
        assert_eq!(
            run(&mut state, req(vec![("core", None)], "unhide_cursor")).0,
            Status::Success
        );
        assert!(!state.cursor.is_hidden() && state.dirty);
        assert_eq!(
            run(
                &mut state,
                req(
                    vec![("core", Some(Selector::Name("x".into())))],
                    "get_cursor_shape_v1"
                )
            )
            .0,
            Status::CommandError
        );
        assert_eq!(
            run(
                &mut state,
                req(vec![("core", None), ("group", None)], "commands")
            )
            .0,
            Status::CommandError
        );
        assert_eq!(
            run(
                &mut state,
                Request(
                    vec![("core".into(), None)],
                    "hide_cursor".into(),
                    vec![json!(1)],
                    Map::new(),
                    false
                )
            )
            .0,
            Status::Exception
        );
        state.core.handle(qtile_core::Event::SessionLock(
            qtile_core::LockState::Locked,
        ));
        for cmd in ["get_cursor_shape_v1", "hide_cursor", "unhide_cursor"] {
            assert_eq!(
                run(&mut state, req(vec![("core", None)], cmd)).0,
                Status::CommandError,
                "{cmd}"
            );
        }
        assert_eq!(
            run(&mut state, req(vec![("core", None)], "commands")).0,
            Status::Success
        );
        Ok(())
    }
}
