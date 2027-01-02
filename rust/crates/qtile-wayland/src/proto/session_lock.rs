//! `ext-session-lock-v1` handler with a custom `ExtSessionLockV1` wrapper.
//!
//! Smithay 0.7.1 `lock.rs:181-189` posts `InvalidUnlock` without returning,
//! letting a rejected client unlock an active session, and omits lock-owner
//! checks in `GetLockSurface` as well as a `destroyed` crash transition.

use crate::{display::State, outputs::ManagedOutput, seat, xdg};
use qtile_core::{Effect, Event, LockState, OutputId};
use qtile_ipc::events::EventKind;
use smithay::{
    backend::renderer::Color32F,
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols::ext::session_lock::v1::server::{
            ext_session_lock_manager_v1::ExtSessionLockManagerV1,
            ext_session_lock_surface_v1::{self, ExtSessionLockSurfaceV1},
            ext_session_lock_v1::{self, ExtSessionLockV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, Resource,
            backend::{ClientId, ObjectId},
            delegate_dispatch, delegate_global_dispatch,
            protocol::{wl_output::WlOutput, wl_surface::WlSurface},
        },
    },
    utils::SERIAL_COUNTER,
    wayland::{
        compositor,
        session_lock::{
            ExtLockSurfaceUserData, LockSurface, SessionLockHandler, SessionLockManagerGlobalData,
            SessionLockManagerState, SessionLockState, SessionLocker,
        },
    },
};
use std::collections::BTreeSet;

// Match baseline qw/session-lock.h:12-14 blanking rect colors.
pub(crate) const LOCKED_COLOR: Color32F = Color32F::new(0.0, 0.0, 0.1, 1.0);
pub(crate) const CRASHED_COLOR: Color32F = Color32F::new(0.1, 0.0, 0.0, 1.0);

struct InertLockSurface;

struct ActiveLock {
    id: ObjectId,
    pending: Option<SessionLocker>,
    confirmed: bool,
    unlocked: bool,
    presented: BTreeSet<OutputId>,
}

struct LockSurfaceEntry {
    surface: LockSurface,
    output_id: OutputId,
    output: WeakOutput,
}

impl Drop for LockSurfaceEntry {
    fn drop(&mut self) {
        crate::proto::surface_ext::on_surface_hidden(self.surface.wl_surface());
    }
}

pub(crate) struct SessionLock {
    manager: SessionLockManagerState,
    active: Option<ActiveLock>,
    surfaces: Vec<LockSurfaceEntry>,
}

impl SessionLock {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        Self {
            manager: SessionLockManagerState::new::<State, _>(display, |_| true),
            active: None,
            surfaces: Vec::new(),
        }
    }

    pub(crate) fn has_surfaces(&self) -> bool {
        self.surfaces.iter().any(|e| e.surface.alive())
    }

    pub(crate) fn is_lock_surface(&self, surface: &WlSurface) -> bool {
        if !surface.is_alive() {
            return false;
        }
        let mut root = surface.clone();
        while let Some(parent) = compositor::get_parent(&root) {
            root = parent;
        }
        self.surfaces
            .iter()
            .any(|e| e.surface.alive() && e.surface.wl_surface() == &root)
    }

    pub(crate) fn surface_for_output(&self, output_id: OutputId) -> Option<&WlSurface> {
        self.surfaces
            .iter()
            .find(|e| e.output_id == output_id && e.surface.alive())
            .map(|e| e.surface.wl_surface())
    }

    fn is_active(&self, lock: &ExtSessionLockV1) -> bool {
        self.active.as_ref().is_some_and(|a| a.id == lock.id())
    }

    fn is_active_confirmed(&self, lock: &ExtSessionLockV1) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.id == lock.id() && a.confirmed)
    }

    fn prune_dead(&mut self) -> bool {
        let before = self.surfaces.len();
        self.surfaces
            .retain(|e| e.surface.alive() && e.output.upgrade().is_some());
        self.surfaces.len() != before
    }
}

/// Active lock surface and lock state to render for `output_id`, or `None` when unlocked.
pub(crate) fn lock_view<'a>(
    lock_state: LockState,
    lock: &'a SessionLock,
    output_id: OutputId,
) -> Option<crate::render::LockView<'a>> {
    match lock_state {
        LockState::Unlocked => None,
        LockState::Locked => Some(crate::render::LockView::Locked(
            lock.surface_for_output(output_id),
        )),
        LockState::Crashed => Some(crate::render::LockView::Crashed),
    }
}

/// Confirm `SessionLocker::lock()` once every powered output presented a blanking frame.
pub(crate) fn try_confirm_lock(state: &mut State) {
    if state.core.lock_state() != LockState::Locked {
        return;
    }
    let Some(active) = state.proto.session_lock.active.as_mut() else {
        return;
    };
    if active.pending.is_none()
        || !state
            .outputs
            .entries()
            .iter()
            .all(|e| !e.is_powered() || active.presented.contains(&e.id))
    {
        return;
    }
    let locker = active.pending.take();
    active.confirmed = true;
    if let Some(locker) = locker {
        locker.lock();
        state.emit(EventKind::Locked, None, None, None);
    }
}

/// Require a fresh blanking frame when a powered-off output wakes while locked.
pub(crate) fn on_output_woke(state: &mut State, output_id: OutputId) {
    if state.core.lock_state() == LockState::Locked
        && let Some(active) = state.proto.session_lock.active.as_mut()
    {
        active.presented.remove(&output_id);
        state.dirty = true;
    }
}

/// Record a presented blanking frame for `output_id` and confirm the pending lock if ready.
pub(crate) fn mark_presented(state: &mut State, output_id: OutputId) {
    if state.core.lock_state() != LockState::Locked {
        return;
    }
    if let Some(active) = state.proto.session_lock.active.as_mut()
        && active.pending.is_some()
    {
        active.presented.insert(output_id);
    }
    try_confirm_lock(state);
}

/// Ensure keyboard focus targets only a live lock surface while locked, or `None` otherwise.
pub(crate) fn guard_keyboard_focus(state: &mut State) -> bool {
    if !state.core.is_locked() {
        return false;
    }
    let Some(kb) = state.seat.seat.get_keyboard() else {
        return false;
    };
    if state.core.lock_state() == LockState::Crashed {
        if kb.current_focus().is_some() {
            kb.set_focus(state, None, SERIAL_COUNTER.next_serial());
        }
        crate::proto::selection::clear_focus(&state.display, &state.seat.seat);
        state.seat.keyboard.cancel_repeat_if_idle();
        return false;
    }
    state.proto.session_lock.prune_dead();
    if kb
        .current_focus()
        .is_some_and(|t| state.proto.session_lock.is_lock_surface(t.surface()))
    {
        return true;
    }
    let ptr_output = state.seat.seat.get_pointer().and_then(|p| {
        let loc = p.current_location();
        state
            .outputs
            .entries()
            .iter()
            .find(|e| e.logical_rect().is_some_and(|r| contains_point(r, loc)))
            .map(|e| e.id)
    });
    let target = ptr_output
        .and_then(|id| state.proto.session_lock.surface_for_output(id))
        .or_else(|| {
            state
                .proto
                .session_lock
                .surfaces
                .iter()
                .find(|e| e.surface.alive())
                .map(|e| e.surface.wl_surface())
        })
        .cloned()
        .map(crate::input::FocusTarget::Wayland);
    let has_target = target.is_some();
    if kb.current_focus() != target {
        kb.set_focus(state, target, SERIAL_COUNTER.next_serial());
    }
    if !has_target {
        crate::proto::selection::clear_focus(&state.display, &state.seat.seat);
        state.seat.keyboard.cancel_repeat_if_idle();
    }
    has_target
}

fn contains_point(
    r: qtile_core::Rect,
    p: smithay::utils::Point<f64, smithay::utils::Logical>,
) -> bool {
    let (w, h) = r.size.dimensions();
    p.x >= f64::from(r.x)
        && p.x < f64::from(r.x) + f64::from(w)
        && p.y >= f64::from(r.y)
        && p.y < f64::from(r.y) + f64::from(h)
}

/// Drop lock surfaces on removed outputs, reconfigure survivors, and refresh focus on hotplug.
pub(crate) fn on_outputs_changed(state: &mut State) {
    if !state.core.is_locked() {
        return;
    }
    let mut changed = false;
    state.proto.session_lock.surfaces.retain(|entry| {
        let keep = entry.surface.alive()
            && state
                .outputs
                .entries()
                .iter()
                .any(|o| o.id == entry.output_id && o.is_enabled());
        changed |= !keep;
        keep
    });
    let updates: Vec<(LockSurface, ManagedOutputInfo)> = state
        .proto
        .session_lock
        .surfaces
        .iter()
        .filter_map(|entry| {
            let out = state
                .outputs
                .entries()
                .iter()
                .find(|o| o.id == entry.output_id)?;
            Some((entry.surface.clone(), ManagedOutputInfo::from_entry(out)?))
        })
        .collect();
    for (surface, info) in updates {
        surface.with_pending_state(|s| s.size = Some((info.w, info.h).into()));
        surface.send_configure();
        let placement = qtile_core::layout::Placement {
            x: info.x,
            y: info.y,
            border: 0,
            size: info.size,
        };
        state
            .outputs
            .sync_surface_tree(surface.wl_surface(), Some(placement));
    }
    if let Some(active) = state.proto.session_lock.active.as_mut() {
        active.presented.retain(|id| {
            state
                .outputs
                .entries()
                .iter()
                .any(|o| o.id == *id && o.is_powered())
        });
    }
    if changed {
        guard_keyboard_focus(state);
    }
    state.dirty = true;
    try_confirm_lock(state);
}

struct ManagedOutputInfo {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    size: qtile_core::OutputSize,
}

impl ManagedOutputInfo {
    fn from_entry(entry: &ManagedOutput) -> Option<Self> {
        let r = entry.logical_rect()?;
        let (w, h) = r.size.dimensions();
        Some(Self {
            x: r.x,
            y: r.y,
            w: w as u32,
            h: h as u32,
            size: r.size,
        })
    }
}

/// Remove a destroyed lock surface and shift focus to another live lock surface if needed.
pub(crate) fn on_surface_destroyed(state: &mut State, surface: &WlSurface) {
    let before = state.proto.session_lock.surfaces.len();
    state
        .proto
        .session_lock
        .surfaces
        .retain(|e| e.surface.wl_surface() != surface);
    if state.proto.session_lock.surfaces.len() != before {
        state.dirty = true;
        guard_keyboard_focus(state);
    }
}

/// Hit-test only active lock surfaces while locked; return `None` when crashed.
pub(crate) fn hit_test(
    state: &State,
    location: smithay::utils::Point<f64, smithay::utils::Logical>,
) -> Option<crate::input::Hit> {
    if state.core.lock_state() != LockState::Locked {
        return None;
    }
    let out = state.outputs.entries().iter().find(|e| {
        e.logical_rect()
            .is_some_and(|r| contains_point(r, location))
    })?;
    let rect = out.logical_rect()?;
    let surface = state.proto.session_lock.surface_for_output(out.id)?;
    let (hit, origin) = smithay::desktop::utils::under_from_surface_tree(
        surface,
        location,
        (rect.x, rect.y),
        smithay::desktop::WindowSurfaceType::ALL,
    )?;
    Some(crate::input::Hit {
        target: crate::input::FocusTarget::Wayland(hit),
        origin: origin.to_f64(),
    })
}

fn clear_seat_focus(state: &mut State) {
    crate::proto::popup::dismiss_all(state);
    crate::proto::pointer_constraints::deactivate_active(state, false);
    crate::proto::selection::cancel_drag(state);
    if let Some(kb) = state.seat.seat.get_keyboard() {
        kb.set_focus(state, None, SERIAL_COUNTER.next_serial());
    }
    if let Some(ptr) = state.seat.seat.get_pointer() {
        ptr.motion(
            state,
            None,
            &smithay::input::pointer::MotionEvent {
                location: ptr.current_location(),
                serial: SERIAL_COUNTER.next_serial(),
                time: state.seat.last_time,
            },
        );
        ptr.frame(state);
    }
    // Smithay 0.7.1 skips focus_changed when clearing focus to None.
    crate::proto::selection::clear_focus(&state.display, &state.seat.seat);
    state.seat.keyboard.cancel_repeat_if_idle();
    state
        .cursor
        .set_status(smithay::input::pointer::CursorImageStatus::default_named());
}

fn enter_crashed(state: &mut State) {
    state.proto.session_lock.active = None;
    state.proto.session_lock.surfaces.clear();
    let effects = state.core.handle(Event::SessionLock(LockState::Crashed));
    xdg::apply(state, &effects);
    seat::focus_lost(state);
    clear_seat_focus(state);
    state.dirty = true;
}

impl SessionLockHandler for State {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.proto.session_lock.manager
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        if self.core.is_locked() || self.proto.session_lock.active.is_some() {
            // Dropping SessionLocker sends ext_session_lock_v1.finished.
            return;
        }
        let id = confirmation.ext_session_lock().id();
        self.proto.session_lock.active = Some(ActiveLock {
            id,
            pending: Some(confirmation),
            confirmed: false,
            unlocked: false,
            presented: BTreeSet::new(),
        });
        self.proto.session_lock.surfaces.clear();
        let effects = self.core.handle(Event::SessionLock(LockState::Locked));
        xdg::apply(self, &effects);
        seat::focus_lost(self);
        clear_seat_focus(self);
        self.dirty = true;
        try_confirm_lock(self);
        if self
            .proto
            .session_lock
            .active
            .as_ref()
            .is_some_and(|a| a.pending.is_some())
            && let Err(err) = self.present_headless()
        {
            eprintln!("qtile: headless lock blanking failed: {err}");
        }
    }

    fn unlock(&mut self) {
        self.proto.session_lock.active = None;
        self.proto.session_lock.surfaces.clear();
        let effects = self.core.handle(Event::SessionLock(LockState::Unlocked));
        clear_seat_focus(self);
        xdg::apply(self, &effects);
        if !effects.iter().any(|e| matches!(e, Effect::Focus(_))) {
            let focus = self.core.focus();
            xdg::apply(self, &[Effect::Focus(focus)]);
        }
        crate::proto::pointer_constraints::sync_active(self);
        self.emit(EventKind::Unlocked, None, None, None);
        self.dirty = true;
    }

    fn new_surface(&mut self, surface: LockSurface, output: WlOutput) {
        let Some(out) = Output::from_resource(&output) else {
            return;
        };
        let Some((output_id, weak, info)) = self
            .outputs
            .entries()
            .iter()
            .find(|e| e.output == out)
            .and_then(|e| {
                Some((
                    e.id,
                    e.output.downgrade(),
                    ManagedOutputInfo::from_entry(e)?,
                ))
            })
        else {
            return;
        };
        surface.with_pending_state(|s| s.size = Some((info.w, info.h).into()));
        let placement = qtile_core::layout::Placement {
            x: info.x,
            y: info.y,
            border: 0,
            size: info.size,
        };
        self.outputs
            .sync_surface_tree(surface.wl_surface(), Some(placement));
        self.proto.session_lock.surfaces.push(LockSurfaceEntry {
            surface,
            output_id,
            output: weak,
        });
        guard_keyboard_focus(self);
        self.dirty = true;
    }
}

impl Dispatch<ExtSessionLockV1, SessionLockState> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        lock: &ExtSessionLockV1,
        request: ext_session_lock_v1::Request,
        data: &SessionLockState,
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            ext_session_lock_v1::Request::GetLockSurface { id, .. }
                if !state.proto.session_lock.is_active(lock) =>
            {
                // Keep a rejected lock's surface inert and out of Smithay's locked_outputs.
                init.init(id, InertLockSurface);
            }
            ext_session_lock_v1::Request::UnlockAndDestroy => {
                // Guard Smithay 0.7.1 lock.rs:181-189, which omits return after InvalidUnlock.
                if state.core.lock_state() != LockState::Locked
                    || !state.proto.session_lock.is_active_confirmed(lock)
                {
                    lock.post_error(
                        ext_session_lock_v1::Error::InvalidUnlock,
                        "session is not locked by this lock",
                    );
                    return;
                }
                if let Some(active) = state.proto.session_lock.active.as_mut() {
                    active.unlocked = true;
                }
                <SessionLockManagerState as Dispatch<ExtSessionLockV1, SessionLockState, Self>>::request(
                    state, client, lock, request, data, dh, init,
                );
            }
            _ => {
                <SessionLockManagerState as Dispatch<ExtSessionLockV1, SessionLockState, Self>>::request(
                    state, client, lock, request, data, dh, init,
                );
            }
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        lock: &ExtSessionLockV1,
        _data: &SessionLockState,
    ) {
        let should_crash = state
            .proto
            .session_lock
            .active
            .as_ref()
            .is_some_and(|a| a.id == lock.id() && !a.unlocked);
        if should_crash {
            enter_crashed(state);
        }
    }
}

impl Dispatch<ExtSessionLockSurfaceV1, InertLockSurface> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        lock_surface: &ExtSessionLockSurfaceV1,
        request: ext_session_lock_surface_v1::Request,
        _data: &InertLockSurface,
        _dh: &DisplayHandle,
        _init: &mut DataInit<'_, Self>,
    ) {
        if matches!(
            request,
            ext_session_lock_surface_v1::Request::AckConfigure { .. }
        ) {
            lock_surface.post_error(
                ext_session_lock_surface_v1::Error::InvalidSerial,
                "inactive lock surface",
            );
        }
    }
}

delegate_global_dispatch!(
    State: [ExtSessionLockManagerV1: SessionLockManagerGlobalData] => SessionLockManagerState
);
delegate_dispatch!(State: [ExtSessionLockManagerV1: ()] => SessionLockManagerState);
delegate_dispatch!(
    State: [ExtSessionLockSurfaceV1: ExtLockSurfaceUserData] => SessionLockManagerState
);

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::{
        display::{self, tests::Harness},
        headless::{Headless, tests::solid_buf},
        ipc,
        outputs::OutputSpec,
        render::BACKGROUND_ARGB,
    };
    use qtile_core::{Core, OutputSize, WindowId, layout::Layout};
    use qtile_ipc::{Request, Status};
    use serde_json::{Map, json};
    use smithay::{
        backend::input::{
            Device, DeviceCapability, InputBackend, InputEvent, KeyState, Keycode, UnusedEvent,
        },
        reexports::{
            wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel},
            wayland_server::Display,
        },
    };
    use std::{
        collections::HashMap,
        error::Error,
        io::{Read, Write},
        os::unix::net::UnixStream,
        path::PathBuf,
    };
    use wayland_client::protocol::wl_surface;

    type TestResult = Result<(), Box<dyn Error>>;
    const RED: u32 = 0xffff_0000;
    const CYAN: u32 = 0xff00_ffff;
    const YELLOW: u32 = 0xffff_ff00;

    fn is_dark_blue(px: u32) -> bool {
        px == 0xff00_0019 || px == 0xff00_001a
    }

    fn is_dark_red(px: u32) -> bool {
        px == 0xff19_0000 || px == 0xff1a_0000
    }

    struct RawLock {
        sock: UnixStream,
        buf: Vec<u8>,
        next_id: u32,
        globals: HashMap<String, u32>,
        outputs: Vec<u32>,
        lock_id: u32,
        events: Vec<(u32, u32, Vec<u8>)>,
    }

    impl RawLock {
        fn send(&mut self, oid: u32, op: u16, body: &[u8]) -> std::io::Result<()> {
            let mut msg = Vec::with_capacity(8 + body.len());
            msg.extend_from_slice(&oid.to_ne_bytes());
            let hdr = (((8 + body.len()) as u32) << 16) | u32::from(op);
            msg.extend_from_slice(&hdr.to_ne_bytes());
            msg.extend_from_slice(body);
            self.sock.write_all(&msg)
        }

        fn alloc(&mut self) -> u32 {
            let id = self.next_id;
            self.next_id += 1;
            id
        }

        fn bind(&mut self, name: u32, iface: &str, ver: u32) -> std::io::Result<u32> {
            let oid = self.alloc();
            let raw = iface.as_bytes();
            let mut p = Vec::new();
            p.extend_from_slice(&name.to_ne_bytes());
            p.extend_from_slice(&((raw.len() as u32) + 1).to_ne_bytes());
            p.extend_from_slice(raw);
            p.push(0);
            while p.len() % 4 != 0 {
                p.push(0);
            }
            p.extend_from_slice(&ver.to_ne_bytes());
            p.extend_from_slice(&oid.to_ne_bytes());
            self.send(2, 0, &p)?;
            Ok(oid)
        }

        fn connect(d: &mut Display<State>, st: &mut State) -> Result<Self, Box<dyn Error>> {
            let (srv, cli) = UnixStream::pair()?;
            st.insert_peer(&mut d.handle(), srv)?;
            let mut r = Self {
                sock: cli,
                buf: Vec::new(),
                next_id: 3,
                globals: HashMap::new(),
                outputs: Vec::new(),
                lock_id: 0,
                events: Vec::new(),
            };
            r.send(1, 1, &2u32.to_ne_bytes())?;
            r.sync(d, st)?;
            Ok(r)
        }

        fn lock(&mut self, d: &mut Display<State>, st: &mut State) -> Result<u32, Box<dyn Error>> {
            let mgr_name = *self
                .globals
                .get("ext_session_lock_manager_v1")
                .ok_or("no ext_session_lock_manager_v1")?;
            let mgr = self.bind(mgr_name, "ext_session_lock_manager_v1", 1)?;
            let lock = self.alloc();
            self.send(mgr, 1, &lock.to_ne_bytes())?;
            self.lock_id = lock;
            self.sync(d, st)?;
            Ok(lock)
        }

        fn lock_reply(&self, lock: u32) -> Option<&'static str> {
            self.events
                .iter()
                .find_map(|(oid, op, _)| match (*oid, *op) {
                    (id, 0) if id == lock => Some("locked"),
                    (id, 1) if id == lock => Some("finished"),
                    _ => None,
                })
        }

        fn sync(
            &mut self,
            d: &mut Display<State>,
            st: &mut State,
        ) -> Result<Option<u32>, Box<dyn Error>> {
            let cb = self.alloc();
            self.send(1, 0, &cb.to_ne_bytes())?;
            display::step(d, st)?;
            let read_u32 = |s: &[u8], off: usize| -> Result<u32, Box<dyn Error>> {
                Ok(u32::from_ne_bytes(
                    s.get(off..off + 4).ok_or("short")?.try_into()?,
                ))
            };
            let mut chunk = [0u8; 4096];
            loop {
                while self.buf.len() >= 8 {
                    let oid = read_u32(&self.buf, 0)?;
                    let hdr = read_u32(&self.buf, 4)?;
                    let (sz, op) = ((hdr >> 16) as usize, hdr & 0xffff);
                    if self.buf.len() < sz {
                        break;
                    }
                    let body: Vec<u8> = self.buf.drain(..sz).skip(8).collect();
                    if oid == 1 && op == 0 {
                        return Ok(Some(read_u32(&body, 4)?));
                    }
                    if oid == 2 && op == 0 {
                        let name = read_u32(&body, 0)?;
                        let len = read_u32(&body, 4)? as usize;
                        let iface = String::from_utf8(
                            body.get(8..8 + len.saturating_sub(1))
                                .ok_or("short global")?
                                .to_vec(),
                        )?;
                        if iface == "wl_output" {
                            self.outputs.push(name);
                        }
                        self.globals.insert(iface, name);
                    } else if oid == cb && op == 0 {
                        return Ok(None);
                    } else {
                        self.events.push((oid, op, body));
                    }
                }
                let n = self.sock.read(&mut chunk)?;
                if n == 0 {
                    return Err("EOF".into());
                }
                self.buf.extend_from_slice(chunk.get(..n).ok_or("short")?);
            }
        }

        fn make_surface(
            &mut self,
            d: &mut Display<State>,
            st: &mut State,
            lock: u32,
            out_name: u32,
            argb: u32,
            bind_kb: bool,
        ) -> Result<(u32, u32, Option<u32>), Box<dyn Error>> {
            let comp = self.bind(
                *self.globals.get("wl_compositor").ok_or("no compositor")?,
                "wl_compositor",
                4,
            )?;
            let out = self.bind(out_name, "wl_output", 4)?;
            let surf = self.alloc();
            self.send(comp, 0, &surf.to_ne_bytes())?;
            let ls = self.alloc();
            let args: Vec<u8> = [ls, surf, out]
                .into_iter()
                .flat_map(u32::to_ne_bytes)
                .collect();
            self.send(lock, 1, &args)?;
            let kb = if bind_kb {
                let seat =
                    self.bind(*self.globals.get("wl_seat").ok_or("no seat")?, "wl_seat", 5)?;
                let kb = self.alloc();
                self.send(seat, 1, &kb.to_ne_bytes())?;
                Some(kb)
            } else {
                None
            };
            assert_eq!(self.sync(d, st)?, None);
            let cfg = self
                .events
                .iter()
                .find(|(oid, op, _)| *oid == ls && *op == 0)
                .ok_or("missing configure")?;
            let u32_at = |b: &[u8], i: usize| -> Result<u32, Box<dyn Error>> {
                Ok(u32::from_ne_bytes(
                    b.get(i..i + 4).ok_or("short cfg")?.try_into()?,
                ))
            };
            let (serial, w, h) = (u32_at(&cfg.2, 0)?, u32_at(&cfg.2, 4)?, u32_at(&cfg.2, 8)?);
            let shm = self.bind(*self.globals.get("wl_shm").ok_or("no shm")?, "wl_shm", 1)?;
            let size = (w * h * 4) as usize;
            let mut file = std::fs::File::from(rustix::fs::memfd_create(
                c"qtile-lock-test",
                rustix::fs::MemfdFlags::CLOEXEC,
            )?);
            let bytes: Vec<u8> = (0..w * h).flat_map(|_| argb.to_le_bytes()).collect();
            file.write_all(&bytes)?;
            let pool = self.alloc();
            let mut msg = Vec::new();
            msg.extend_from_slice(&shm.to_ne_bytes());
            msg.extend_from_slice(&(((8 + 8) as u32) << 16).to_ne_bytes());
            msg.extend_from_slice(&pool.to_ne_bytes());
            msg.extend_from_slice(&(size as i32).to_ne_bytes());
            use std::mem::MaybeUninit;
            use std::os::fd::AsFd;
            let fds = [file.as_fd()];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut cmsg = rustix::net::SendAncillaryBuffer::new(&mut space);
            assert!(cmsg.push(rustix::net::SendAncillaryMessage::ScmRights(&fds)));
            rustix::net::sendmsg(
                &self.sock,
                &[std::io::IoSlice::new(&msg)],
                &mut cmsg,
                rustix::net::SendFlags::empty(),
            )?;
            let buf = self.alloc();
            let bargs: Vec<u8> = [buf, 0, w, h, w * 4, 0]
                .into_iter()
                .flat_map(u32::to_ne_bytes)
                .collect();
            self.send(pool, 0, &bargs)?;
            self.send(ls, 1, &serial.to_ne_bytes())?;
            let aargs: Vec<u8> = [buf, 0, 0].into_iter().flat_map(u32::to_ne_bytes).collect();
            self.send(surf, 1, &aargs)?;
            self.send(surf, 6, &[])?;
            assert_eq!(self.sync(d, st)?, None);
            Ok((ls, surf, kb))
        }
    }

    struct Win {
        h: Harness,
        _k: wayland_client::protocol::wl_keyboard::WlKeyboard,
        _buf: crate::headless::tests::Buf,
        _wl: wl_surface::WlSurface,
        _xdg: xdg_surface::XdgSurface,
        _top: xdg_toplevel::XdgToplevel,
    }

    fn map_win(d: &mut Display<State>, st: &mut State, argb: u32) -> Result<Win, Box<dyn Error>> {
        let mut h = Harness::connect(d, st)?;
        let _k = h.probe.seat.as_ref().unwrap().get_keyboard(&h.qh, ());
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
        let buf = solid_buf(&h, 8, 8, argb, 1);
        wl.commit();
        h.sync(d, st)?;
        xdg.ack_configure(*h.probe.serials.last().unwrap());
        wl.attach(Some(&buf.wl), 0, 0);
        wl.commit();
        h.sync(d, st)?;
        Ok(Win {
            h,
            _k,
            _buf: buf,
            _wl: wl,
            _xdg: xdg,
            _top: top,
        })
    }

    struct FakeKbInput;
    #[derive(PartialEq, Eq, Hash)]
    struct FakeKb;
    impl Device for FakeKb {
        fn id(&self) -> String {
            "kb2".into()
        }
        fn name(&self) -> String {
            "kb2".into()
        }
        fn has_capability(&self, cap: DeviceCapability) -> bool {
            cap == DeviceCapability::Keyboard
        }
        fn usb_id(&self) -> Option<(u32, u32)> {
            None
        }
        fn syspath(&self) -> Option<PathBuf> {
            None
        }
    }
    impl InputBackend for FakeKbInput {
        type Device = FakeKb;
        type KeyboardKeyEvent = UnusedEvent;
        type PointerAxisEvent = UnusedEvent;
        type PointerButtonEvent = UnusedEvent;
        type PointerMotionEvent = UnusedEvent;
        type PointerMotionAbsoluteEvent = UnusedEvent;
        type GestureSwipeBeginEvent = UnusedEvent;
        type GestureSwipeUpdateEvent = UnusedEvent;
        type GestureSwipeEndEvent = UnusedEvent;
        type GesturePinchBeginEvent = UnusedEvent;
        type GesturePinchUpdateEvent = UnusedEvent;
        type GesturePinchEndEvent = UnusedEvent;
        type GestureHoldBeginEvent = UnusedEvent;
        type GestureHoldEndEvent = UnusedEvent;
        type TouchDownEvent = UnusedEvent;
        type TouchUpEvent = UnusedEvent;
        type TouchMotionEvent = UnusedEvent;
        type TouchCancelEvent = UnusedEvent;
        type TouchFrameEvent = UnusedEvent;
        type TabletToolAxisEvent = UnusedEvent;
        type TabletToolProximityEvent = UnusedEvent;
        type TabletToolTipEvent = UnusedEvent;
        type TabletToolButtonEvent = UnusedEvent;
        type SwitchToggleEvent = UnusedEvent;
        type SpecialEvent = UnusedEvent;
    }

    fn ipc_status(
        st: &mut State,
        sel: &[(&str, ())],
        name: &str,
        args: Vec<serde_json::Value>,
    ) -> Result<Status, &'static str> {
        let req = Request(
            sel.iter().map(|(o, ())| ((*o).into(), None)).collect(),
            name.into(),
            args,
            Map::new(),
            true,
        );
        match ipc::dispatch(st, req) {
            qtile_ipc::server::RequestAction::Reply(qtile_ipc::Reply(s, _)) => Ok(s),
            _ => Err("unexpected non-reply"),
        }
    }

    #[test]
    fn lock_unlock_dual_output_hotplug_spoof_and_key_routing() -> TestResult {
        let s = OutputSize::new(8, 8).unwrap();
        let mut d = Display::<State>::new()?;
        let core = Core::with_groups(
            s,
            [(
                "a".into(),
                vec![Layout::max(true, 0, [0; 4]), Layout::max(false, 0, [0; 4])],
                0,
            )],
        )
        .unwrap();
        let mut st = State::new_with_outputs(&d.handle(), "qtile-1".into(), &[s, s], core, None)?;
        st.seat.keys = qtile_core::keys::KeyMatcher::new([(
            qtile_core::keys::KeyCombo::new(qtile_core::keys::Modifiers::EMPTY, "a"),
            vec![qtile_core::keys::KeyAction::Command {
                target: qtile_core::command::Target::Root,
                name: "next_layout".into(),
                args: vec![],
                when_layouts: vec![],
            }],
        )]);
        let mut backend = Headless::new_for(&st.outputs)?;
        let mut win = map_win(&mut d, &mut st, RED)?;
        xdg::apply(
            &mut st,
            &[Effect::Place(
                WindowId(1),
                qtile_core::layout::Placement {
                    x: 0,
                    y: 0,
                    border: 0,
                    size: s,
                },
            )],
        );
        assert!(backend.present(&mut st)?);
        assert_eq!(backend.output_pixel(0, 4, 4)?, RED);

        let mut c1 = RawLock::connect(&mut d, &mut st)?;
        let l1 = c1.lock(&mut d, &mut st)?;
        assert_eq!(st.core.lock_state(), LockState::Locked);
        // Confirmation and IPC Locked event must wait until ALL outputs (including hotplugged) present a blanking frame.
        assert_ne!(st.events.last().map(|e| e.kind), Some(EventKind::Locked));
        assert_eq!(c1.lock_reply(l1), None);
        let out1 = st.outputs.entries().first().ok_or("no out1")?.id;
        mark_presented(&mut st, out1);
        c1.sync(&mut d, &mut st)?;
        assert_eq!(c1.lock_reply(l1), None);
        let mut s3 = OutputSpec::new("qtile-1-3".into(), "Headless", s);
        s3.location = (16, 0);
        let _out3 = st.add_output(s3);
        let out2 = st.outputs.entries().get(1).ok_or("no out2")?.id;
        mark_presented(&mut st, out2);
        c1.sync(&mut d, &mut st)?;
        assert_eq!(c1.lock_reply(l1), None);
        assert!(backend.present(&mut st)?);
        for i in 0..3 {
            assert!(is_dark_blue(backend.output_pixel(i, 4, 4)?), "output {i}");
        }
        c1.sync(&mut d, &mut st)?;
        assert_eq!(c1.lock_reply(l1), Some("locked"));
        assert_eq!(st.events.last().map(|e| e.kind), Some(EventKind::Locked));

        // Spoofed second client is rejected; unlock_and_destroy posts InvalidUnlock and cannot unlock.
        let mut c2 = RawLock::connect(&mut d, &mut st)?;
        let l2 = c2.lock(&mut d, &mut st)?;
        assert_eq!(c2.lock_reply(l2), Some("finished"));
        c2.send(l2, 2, &[])?;
        assert_eq!(
            c2.sync(&mut d, &mut st)?,
            Some(u32::from(ext_session_lock_v1::Error::InvalidUnlock))
        );
        assert_eq!(st.core.lock_state(), LockState::Locked);

        // Spoofed get_lock_surface stays inert and out of locked_outputs; ack_configure posts InvalidSerial.
        let mut c3 = RawLock::connect(&mut d, &mut st)?;
        let l3 = c3.lock(&mut d, &mut st)?;
        assert_eq!(c3.lock_reply(l3), Some("finished"));
        let comp3 = c3.bind(
            *c3.globals.get("wl_compositor").ok_or("no comp")?,
            "wl_compositor",
            4,
        )?;
        let out3_res = c3.bind(*c3.outputs.first().ok_or("no out")?, "wl_output", 4)?;
        let surf3 = c3.alloc();
        c3.send(comp3, 0, &surf3.to_ne_bytes())?;
        let inert = c3.alloc();
        let args: Vec<u8> = [inert, surf3, out3_res]
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect();
        c3.send(l3, 1, &args)?;
        c3.send(inert, 1, &77u32.to_ne_bytes())?;
        assert_eq!(
            c3.sync(&mut d, &mut st)?,
            Some(u32::from(ext_session_lock_surface_v1::Error::InvalidSerial))
        );

        // Real locker attaches lock surfaces on outputs 0 and 1, suppresses keybindings, and receives keys.
        let out_a = *c1.outputs.first().ok_or("no out_a")?;
        let out_b = *c1.outputs.get(1).ok_or("no out_b")?;
        let (_, _, kb1) = c1.make_surface(&mut d, &mut st, l1, out_a, CYAN, true)?;
        let (_, _, _) = c1.make_surface(&mut d, &mut st, l1, out_b, YELLOW, false)?;
        assert!(backend.present(&mut st)?);
        assert_eq!(backend.output_pixel(0, 4, 4)?, CYAN);
        assert_eq!(backend.output_pixel(1, 4, 4)?, YELLOW);
        assert!(is_dark_blue(backend.output_pixel(2, 4, 4)?));
        let kb_id = kb1.unwrap();
        crate::input::handle_event(
            &mut st,
            InputEvent::<FakeKbInput>::DeviceAdded { device: FakeKb },
        );
        seat::handle_key(&mut st, Keycode::new(38), KeyState::Pressed, 10);
        seat::handle_key(&mut st, Keycode::new(38), KeyState::Released, 11);
        c1.sync(&mut d, &mut st)?;
        win.h.sync(&mut d, &mut st)?;
        assert_eq!(st.core.layout_index(), 0);
        assert!(c1.events.iter().any(|(o, op, _)| *o == kb_id && *op == 3));
        assert!(win.h.probe.keys.is_empty());

        // Removing output 0 shifts focus to output 1's lock surface without leaking.
        assert!(st.remove_output(out1));
        assert!(guard_keyboard_focus(&mut st));
        c1.send(l1, 2, &[])?;
        assert_eq!(c1.sync(&mut d, &mut st)?, None);
        assert_eq!(st.core.lock_state(), LockState::Unlocked);
        assert_eq!(st.events.last().map(|e| e.kind), Some(EventKind::Unlocked));
        assert!(backend.present(&mut st)?);
        assert_eq!(backend.output_pixel(0, 4, 4)?, BACKGROUND_ARGB);
        Ok(())
    }

    #[test]
    fn pending_unlock_rejected_crash_sticky_and_ipc_gated() -> TestResult {
        let s = OutputSize::new(8, 8).unwrap();
        let mut d = Display::<State>::new()?;
        let mut st =
            State::new_with_outputs(&d.handle(), "qtile-1".into(), &[s], Core::new(s), None)?;
        let mut backend = Headless::new_for(&st.outputs)?;
        let mut win = map_win(&mut d, &mut st, RED)?;
        assert!(backend.present(&mut st)?);

        // Unconfirmed active lock calling unlock_and_destroy posts InvalidUnlock and crashes on drop.
        let mut c1 = RawLock::connect(&mut d, &mut st)?;
        let l1 = c1.lock(&mut d, &mut st)?;
        assert_eq!(c1.lock_reply(l1), None);
        // New keyboard input with no lock surface does not leak to normal windows.
        seat::handle_key(&mut st, Keycode::new(38), KeyState::Pressed, 1);
        win.h.sync(&mut d, &mut st)?;
        assert!(win.h.probe.keys.is_empty());
        c1.send(l1, 2, &[])?;
        assert_eq!(
            c1.sync(&mut d, &mut st)?,
            Some(u32::from(ext_session_lock_v1::Error::InvalidUnlock))
        );
        drop(c1);
        display::step(&mut d, &mut st)?;
        assert_eq!(st.core.lock_state(), LockState::Crashed);
        assert!(backend.present(&mut st)?);
        assert!(is_dark_red(backend.output_pixel(0, 4, 4)?));

        // Only commands, core.flush, core.change_vt, and core.session_lock_status succeed.
        assert_eq!(
            ipc_status(&mut st, &[], "commands", vec![])?,
            Status::Success
        );
        assert_eq!(
            ipc_status(&mut st, &[("core", ())], "flush", vec![])?,
            Status::Success
        );
        assert_eq!(
            ipc_status(&mut st, &[("core", ())], "change_vt", vec![json!(2)])?,
            Status::Success
        );
        assert_eq!(
            ipc_status(&mut st, &[("core", ())], "session_lock_status", vec![])?,
            Status::Success
        );
        for name in ["status", "windows", "get_groups", "next_layout"] {
            assert_eq!(
                ipc_status(&mut st, &[], name, vec![])?,
                Status::CommandError,
                "{name}"
            );
        }

        // Crashed rejects new locks and never flips back to Unlocked.
        let mut c2 = RawLock::connect(&mut d, &mut st)?;
        let l2 = c2.lock(&mut d, &mut st)?;
        assert_eq!(c2.lock_reply(l2), Some("finished"));
        st.core.handle(Event::SessionLock(LockState::Unlocked));
        assert_eq!(st.core.lock_state(), LockState::Crashed);
        Ok(())
    }

    #[test]
    fn allowed_keybinding_runs_when_locked_and_crashed() -> TestResult {
        use qtile_core::command::Target;
        use qtile_core::keys::{KeyAction, KeyCombo, KeyMatcher, Modifiers};
        let s = OutputSize::new(8, 8).unwrap();
        let mut d = Display::<State>::new()?;
        let core = Core::with_groups(
            s,
            [(
                "a".into(),
                vec![Layout::max(true, 0, [0; 4]), Layout::max(false, 0, [0; 4])],
                0,
            )],
        )
        .unwrap();
        let mut st = State::new_with_outputs(&d.handle(), "qtile-1".into(), &[s], core, None)?;
        let vt_cmd = KeyAction::Command {
            target: Target::Core,
            name: "change_vt".into(),
            args: vec![json!(2)],
            when_layouts: vec![],
        };
        let spawn = KeyAction::Spawn {
            argv: vec!["/nonexistent/qtile-r19-blocked".into()],
            when_layouts: vec![],
        };
        st.seat.keys = KeyMatcher::new([
            (KeyCombo::new(Modifiers::EMPTY, "v"), vec![vt_cmd.clone()]),
            (
                KeyCombo::new(Modifiers::EMPTY, "a"),
                vec![KeyAction::Command {
                    target: Target::Root,
                    name: "next_layout".into(),
                    args: vec![],
                    when_layouts: vec![],
                }],
            ),
            (KeyCombo::new(Modifiers::EMPTY, "s"), vec![spawn.clone()]),
            (KeyCombo::new(Modifiers::EMPTY, "m"), vec![vt_cmd, spawn]),
        ]);
        let mut backend = Headless::new_for(&st.outputs)?;
        let mut c1 = RawLock::connect(&mut d, &mut st)?;
        let l1 = c1.lock(&mut d, &mut st)?;
        assert!(backend.present(&mut st)?);
        let out_a = *c1.outputs.first().ok_or("no out_a")?;
        let (_, _, kb1) = c1.make_surface(&mut d, &mut st, l1, out_a, CYAN, true)?;
        let kb_id = kb1.unwrap();
        // XKB keycodes (evdev + 8): a=38, s=39, v=55, m=58.
        for (raw, expect_cmd, expect_fwd) in [
            (55, Some("change_vt"), false),
            (38, None, true),
            (39, None, true),
            (58, None, true),
        ] {
            st.seat.last_ok_command = None;
            c1.events.clear();
            seat::handle_key(&mut st, Keycode::new(raw), KeyState::Pressed, 10);
            seat::handle_key(&mut st, Keycode::new(raw), KeyState::Released, 11);
            c1.sync(&mut d, &mut st)?;
            assert_eq!(
                st.seat.last_ok_command.as_deref(),
                expect_cmd,
                "locked raw={raw}"
            );
            assert_eq!(
                c1.events.iter().any(|(o, op, _)| *o == kb_id && *op == 3),
                expect_fwd,
                "locked fwd raw={raw}"
            );
            assert_eq!(st.core.layout_index(), 0);
        }
        // Under Crashed (no lock surface), change_vt still runs and other keys drop.
        drop(c1);
        display::step(&mut d, &mut st)?;
        assert_eq!(st.core.lock_state(), LockState::Crashed);
        for (raw, expect_cmd) in [(55, Some("change_vt")), (38, None), (39, None), (58, None)] {
            st.seat.last_ok_command = None;
            seat::handle_key(&mut st, Keycode::new(raw), KeyState::Pressed, 20);
            seat::handle_key(&mut st, Keycode::new(raw), KeyState::Released, 21);
            assert_eq!(
                st.seat.last_ok_command.as_deref(),
                expect_cmd,
                "crashed raw={raw}"
            );
            assert_eq!(st.core.layout_index(), 0);
        }
        Ok(())
    }

    #[test]
    fn zero_output_and_hot_unplug_confirm_lock() -> TestResult {
        let s = OutputSize::new(8, 8).unwrap();
        // Zero outputs: lock confirms immediately with no deadlock.
        let mut d0 = Display::<State>::new()?;
        let mut st0 =
            State::new_with_outputs(&d0.handle(), "qtile-0".into(), &[], Core::new(s), None)?;
        let mut c0 = RawLock::connect(&mut d0, &mut st0)?;
        let l0 = c0.lock(&mut d0, &mut st0)?;
        assert_eq!(c0.lock_reply(l0), Some("locked"));

        // Hot-unplugging the last un-presented output confirms the pending lock.
        let mut d = Display::<State>::new()?;
        let mut st =
            State::new_with_outputs(&d.handle(), "qtile-1".into(), &[s, s], Core::new(s), None)?;
        let mut c1 = RawLock::connect(&mut d, &mut st)?;
        let l1 = c1.lock(&mut d, &mut st)?;
        assert_eq!(c1.lock_reply(l1), None);
        let out1 = st.outputs.entries().first().ok_or("no out1")?.id;
        let out2 = st.outputs.entries().get(1).ok_or("no out2")?.id;
        mark_presented(&mut st, out1);
        c1.sync(&mut d, &mut st)?;
        assert_eq!(c1.lock_reply(l1), None);
        assert!(st.remove_output(out2));
        c1.sync(&mut d, &mut st)?;
        assert_eq!(c1.lock_reply(l1), Some("locked"));
        Ok(())
    }

    #[test]
    fn headless_lock_presents_blanking_before_sync_done() -> TestResult {
        let s = OutputSize::new(8, 8).unwrap();
        let mut d = Display::<State>::new()?;
        let mut st =
            State::new_with_outputs(&d.handle(), "qtile-h".into(), &[s], Core::new(s), None)?;
        let mut win = map_win(&mut d, &mut st, RED)?;
        xdg::apply(
            &mut st,
            &[Effect::Place(
                WindowId(1),
                qtile_core::layout::Placement {
                    x: 0,
                    y: 0,
                    border: 0,
                    size: s,
                },
            )],
        );
        st.headless = Some(Headless::new_for(&st.outputs)?);
        assert!(st.present_headless()?);
        assert_eq!(st.headless.as_mut().unwrap().output_pixel(0, 4, 4)?, RED);
        let mut c = RawLock::connect(&mut d, &mut st)?;
        let mgr_name = *c
            .globals
            .get("ext_session_lock_manager_v1")
            .ok_or("no ext_session_lock_manager_v1")?;
        let mgr = c.bind(mgr_name, "ext_session_lock_manager_v1", 1)?;
        let lock = c.alloc();
        let cb = c.alloc();
        // Match session-lock.c: send lock() and wl_display.sync in one flush.
        c.send(mgr, 1, &lock.to_ne_bytes())?;
        c.send(1, 0, &cb.to_ne_bytes())?;
        display::step(&mut d, &mut st)?;
        let mut chunk = [0u8; 4096];
        let mut got_locked = false;
        let read_u32 = |b: &[u8], off: usize| -> Result<u32, Box<dyn Error>> {
            Ok(u32::from_ne_bytes(
                b.get(off..off + 4).ok_or("short")?.try_into()?,
            ))
        };
        loop {
            while c.buf.len() >= 8 {
                let oid = read_u32(&c.buf, 0)?;
                let hdr = read_u32(&c.buf, 4)?;
                let (sz, op) = ((hdr >> 16) as usize, hdr & 0xffff);
                if c.buf.len() < sz {
                    break;
                }
                c.buf.drain(..sz).for_each(drop);
                if oid == lock && op == 0 {
                    got_locked = true;
                } else if oid == cb && op == 0 {
                    assert!(got_locked, "cb.done arrived before locked");
                    assert!(is_dark_blue(
                        st.headless.as_mut().unwrap().output_pixel(0, 4, 4)?
                    ));
                    win.h.sync(&mut d, &mut st)?;
                    return Ok(());
                }
            }
            let n = c.sock.read(&mut chunk)?;
            if n == 0 {
                return Err("EOF".into());
            }
            c.buf.extend_from_slice(chunk.get(..n).ok_or("short")?);
        }
    }
}
