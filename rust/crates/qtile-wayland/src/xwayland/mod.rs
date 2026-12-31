//! Feature-gated XWayland lifecycle, shell scoping, and failure isolation.
pub(crate) mod wm;

use crate::{display::State, input::FocusTarget, xdg};
use calloop::{LoopHandle, RegistrationToken};
use qtile_core::{Event, WindowId};
use qtile_ipc::events::EventKind;
use smithay::{
    delegate_xwayland_shell,
    reexports::wayland_server::{Client, DisplayHandle, Resource, protocol::wl_surface::WlSurface},
    utils::SERIAL_COUNTER,
    wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    xwayland::{X11Surface, X11Wm, XWayland, XWaylandEvent, xwm::XwmId},
};
use std::{
    io::Write,
    process::Stdio,
    time::{Duration, Instant},
};

const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

pub(crate) struct XwaylandState {
    shell: XWaylandShellState,
    loop_handle: Option<LoopHandle<'static, State>>,
    source_token: Option<RegistrationToken>,
    client: Option<Client>,
    pub(crate) wm: Option<X11Wm>,
    pub(crate) display_number: Option<u32>,
    pub(crate) shutting_down: bool,
    pub(crate) windows: wm::X11Windows,
}

impl XwaylandState {
    /// Register `xwayland_shell_v1` (scoped to XWayland via Smithay's `can_view`).
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        Self {
            shell: XWaylandShellState::new::<State>(display),
            loop_handle: None,
            source_token: None,
            client: None,
            wm: None,
            display_number: None,
            shutting_down: false,
            windows: wm::X11Windows::default(),
        }
    }

    /// Spawn `Xwayland` with filesystem sockets only, continuing cleanly if absent or disabled.
    pub(crate) fn start(&mut self, display: &DisplayHandle, handle: &LoopHandle<'static, State>) {
        if self.source_token.is_some() || self.wm.is_some() {
            return;
        }
        // Use filesystem Unix socket only (open_abstract_socket = false).
        let (xwayland, client) = match XWayland::spawn(
            display,
            None,
            std::iter::empty::<(&str, &str)>(),
            false,
            Stdio::null(),
            Stdio::null(),
            |_| (),
        ) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!(
                    "qtile: failed to set up xwayland ({err}), continuing without X11 support"
                );
                return;
            }
        };
        match handle.insert_source(xwayland, move |event, _, state| match event {
            XWaylandEvent::Ready {
                x11_socket,
                display_number,
            } => on_ready(state, x11_socket, display_number),
            XWaylandEvent::Error => {
                eprintln!("qtile: failed to set up xwayland, continuing without X11 support");
                teardown(state);
            }
        }) {
            Ok(token) => {
                self.loop_handle = Some(handle.clone());
                self.source_token = Some(token);
                self.client = Some(client);
            }
            Err(err) => {
                eprintln!(
                    "qtile: failed to set up xwayland ({}), continuing without X11 support",
                    err.error
                );
            }
        }
    }

    /// Stop `X11Wm` before `XWayland` so X11 sockets and lockfiles drop deterministically.
    pub(crate) fn shutdown(&mut self) {
        self.wm = None;
        if let (Some(handle), Some(token)) = (self.loop_handle.take(), self.source_token.take()) {
            handle.remove(token);
        }
        self.client = None;
        self.display_number = None;
        self.windows.clear();
    }
}

fn on_ready(state: &mut State, x11_socket: std::os::unix::net::UnixStream, display_number: u32) {
    let (Some(client), Some(handle)) = (
        state.xwayland.client.clone(),
        state.xwayland.loop_handle.clone(),
    ) else {
        return;
    };
    match X11Wm::start_wm(handle, x11_socket, client) {
        Ok(wm) => {
            state.xwayland.wm = Some(wm);
            state.xwayland.display_number = Some(display_number);
            state
                .spawner
                .set_display(Some(format!(":{display_number}")));
            if let Some(log) = state.log.as_mut() {
                let line = format!("qtile: xwayland ready :{display_number}\n");
                let _ = log.write_all(line.as_bytes());
            }
        }
        Err(err) => {
            eprintln!("qtile: failed to set up xwayland ({err}), continuing without X11 support");
            teardown(state);
        }
    }
}

/// Drain `X11Source`'s `Closed` event so Smithay 0.7.1's captured `LoopHandle` breaks its `Rc` cycle.
pub(crate) fn shutdown_loop(
    state: &mut State,
    display: &mut smithay::reexports::wayland_server::Display<State>,
    events: &mut calloop::EventLoop<'static, State>,
) {
    state.xwayland.shutting_down = true;
    state.xwayland.windows.clear();
    let client_id = state.xwayland.client.take().map(|c| c.id());
    if let (Some(handle), Some(token)) = (
        state.xwayland.loop_handle.take(),
        state.xwayland.source_token.take(),
    ) {
        handle.remove(token);
    }
    // `kill_client` only marks the client killed; dispatching it actually closes the socket.
    if let Some(id) = client_id {
        let _ = display.backend().dispatch_single_client(state, id);
    }
    let _ = display.flush_clients();
    state.xwayland.display_number = None;
    state.spawner.set_display(None);
    let deadline = Instant::now() + SHUTDOWN_WAIT;
    while state.xwayland.wm.is_some() {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if events.dispatch(Some(left), state).is_err() {
            break;
        }
    }
    state.xwayland.wm = None;
}

/// Tear down XWayland and retire all X11 windows while keeping Wayland clients alive.
pub(crate) fn teardown(state: &mut State) {
    let (retired, surfaces) = state.xwayland.windows.drain_all();
    state.xwayland.shutdown();
    state.spawner.set_display(None);
    clear_focus_for(state, &surfaces);
    if retired.is_empty() && surfaces.is_empty() {
        return;
    }
    state.dirty = true;
    for id in retired {
        retire(state, id);
    }
}

pub(crate) fn retire(state: &mut State, id: WindowId) {
    state.dirty = true;
    let effects = state.core.handle(Event::Remove(id));
    if let Some(log) = state.log.as_mut() {
        let line = format!("qtile: remove {}\n", id.0);
        let _ = log.write_all(line.as_bytes());
    }
    state.emit(EventKind::ClientKilled, Some(id.0), None, None);
    xdg::apply(state, &effects);
}

fn clear_focus_for(state: &mut State, surfaces: &[WlSurface]) {
    if surfaces.is_empty() {
        return;
    }
    if let Some(keyboard) = state.seat.seat.get_keyboard()
        && keyboard.current_focus().is_some_and(|target| match target {
            FocusTarget::X11 { .. } => true,
            FocusTarget::Wayland(s) => surfaces.iter().any(|x| x.id() == s.id()),
        })
    {
        keyboard.set_focus(state, None, SERIAL_COUNTER.next_serial());
        crate::proto::selection::clear_focus(&state.display, &state.seat.seat);
        state.seat.keyboard.cancel_repeat_if_idle();
    }
    if let Some(pointer) = state.seat.seat.get_pointer()
        && pointer
            .current_focus()
            .is_some_and(|s| surfaces.iter().any(|x| x.id() == s.id()))
    {
        if pointer.is_grabbed() {
            pointer.unset_grab(state, SERIAL_COUNTER.next_serial(), state.seat.last_time);
        }
        pointer.motion(
            state,
            None,
            &smithay::input::pointer::MotionEvent {
                location: pointer.current_location(),
                serial: SERIAL_COUNTER.next_serial(),
                time: state.seat.last_time,
            },
        );
        pointer.frame(state);
    }
}

pub(crate) fn is_visible_tree(state: &State, surface: &WlSurface) -> bool {
    state.xwayland.windows.is_visible_tree(surface)
}

impl XWaylandShellHandler for State {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland.shell
    }

    fn surface_associated(&mut self, _xwm: XwmId, wl_surface: WlSurface, surface: X11Surface) {
        wm::surface_associated(self, wl_surface, surface);
    }
}

delegate_xwayland_shell!(State);

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::display::tests::{Harness, setup_with};
    use qtile_core::{Core, OutputSize};
    use std::error::Error;
    use wayland_client::protocol::wl_shm;

    type TestResult = Result<(), Box<dyn Error>>;

    fn core_800x600() -> Core {
        Core::new(OutputSize::new(800, 600).unwrap())
    }

    #[test]
    fn missing_xwayland_binary_starts_cleanly_and_hides_shell_global() -> TestResult {
        let (mut display, mut state) = setup_with(core_800x600(), None);
        let events = calloop::EventLoop::<State>::try_new()?;
        let mut h = Harness::connect(&mut display, &mut state)?;
        h.sync(&mut display, &mut state)?;
        // Non-XWayland clients must never see xwayland_shell_v1.
        assert!(h.probe.global_version("xwayland_shell_v1").is_none());

        // Use a dedicated empty PATH in a child process to avoid mutating process env.
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "xwayland::tests::missing_xwayland_child_probe"])
            .env("PATH", "/nonexistent-qtile-xwayland-bin")
            .env("QTILE_XWL_MISSING_TEST", "1")
            .output()?;
        assert!(
            status.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        let _ = events;
        Ok(())
    }

    #[test]
    fn missing_xwayland_child_probe() -> TestResult {
        if std::env::var_os("QTILE_XWL_MISSING_TEST").is_none() {
            return Ok(());
        }
        let (_display, mut state) = setup_with(core_800x600(), None);
        let events = calloop::EventLoop::<State>::try_new()?;
        state.xwayland.start(&state.display, &events.handle());
        assert!(state.xwayland.wm.is_none());
        assert!(state.xwayland.source_token.is_none());
        assert!(state.spawner.display().is_none());
        Ok(())
    }

    #[test]
    fn teardown_retires_x11_windows_and_keeps_wayland_clients_alive() -> TestResult {
        let (mut display, mut state) = setup_with(core_800x600(), None);
        let mut h = Harness::connect(&mut display, &mut state)?;
        let (w, ht) = (100i32, 100i32);
        let pool = h.pool(w * ht * 4);
        let buf = pool.create_buffer(0, w, ht, w * 4, wl_shm::Format::Argb8888, &h.qh, 1);
        let surf = h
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
            .get_xdg_surface(&surf, &h.qh, ());
        let top = xdg.get_toplevel(&h.qh, ());
        top.set_title("wl-survivor".into());
        surf.commit();
        h.sync(&mut display, &mut state)?;
        xdg.ack_configure(*h.probe.serials.last().unwrap());
        surf.attach(Some(&buf), 0, 0);
        surf.commit();
        h.sync(&mut display, &mut state)?;
        let wl_id = state.core.focus().unwrap();

        // Simulate a mapped X11 window entering Core alongside the Wayland client.
        let effects = state.core.handle(Event::Map("x11-app".into()));
        let x11_id = effects
            .iter()
            .find_map(|e| match *e {
                qtile_core::Effect::Show(id, _) if id != wl_id => Some(id),
                _ => None,
            })
            .unwrap();
        state.xwayland.windows.insert_fake_mapped(10, x11_id);
        state.spawner.set_display(Some(":99".into()));
        xdg::apply(&mut state, &effects);
        assert_eq!(state.core.focus(), Some(x11_id));

        teardown(&mut state);
        assert!(state.spawner.display().is_none());
        assert_eq!(state.core.members(), &[wl_id]);
        assert_eq!(state.core.focus(), Some(wl_id));
        h.sync(&mut display, &mut state)?;
        drop((top, xdg, surf, buf, pool, h));
        Ok(())
    }

    #[test]
    fn disabled_xwayland_leaves_spawner_and_wm_empty() -> TestResult {
        let (_display, state) = setup_with(core_800x600(), None);
        assert!(state.xwayland.wm.is_none());
        assert!(state.xwayland.display_number.is_none());
        assert!(state.spawner.display().is_none());
        Ok(())
    }
}
