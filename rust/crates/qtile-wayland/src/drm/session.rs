//! `libseat` session lifecycle, VT validation, and pause/resume handling.

use crate::{display::State, seat};
use qtile_core::BackendError;
use smithay::{
    backend::session::{
        Event as SessionEvent, Session,
        libseat::{LibSeatSession, LibSeatSessionNotifier},
    },
    reexports::input::Libinput,
};

/// Linux virtual terminal upper bound (`MAX_NR_CONSOLES`).
pub(crate) const MAX_VT: u32 = 63;

/// Validate a 1-based Linux virtual terminal number before calling `libseat`.
pub(crate) fn validate_vt(vt: u32) -> Result<i32, BackendError> {
    if !(1..=MAX_VT).contains(&vt) {
        return Err(BackendError::Failed(format!("invalid vt: {vt}")));
    }
    i32::try_from(vt).map_err(|_| BackendError::Failed(format!("invalid vt: {vt}")))
}

#[derive(Debug)]
enum SeatInner {
    Live(LibSeatSession),
    #[cfg(test)]
    Stub,
}

#[derive(Debug)]
pub(crate) struct DrmSession {
    inner: SeatInner,
    active: bool,
}

impl DrmSession {
    /// Open a `libseat` session and return the session handle, calloop notifier, and seat name.
    pub(crate) fn open() -> Result<(Self, LibSeatSessionNotifier, String), String> {
        let (session, notifier) = LibSeatSession::new()
            .map_err(|err| format!("failed to open libseat session: {err}"))?;
        let (seat_name, active) = (session.seat(), session.is_active());
        Ok((
            Self {
                inner: SeatInner::Live(session),
                active,
            },
            notifier,
            seat_name,
        ))
    }

    #[cfg(test)]
    pub(crate) fn stub_for_test(active: bool) -> Self {
        Self {
            inner: SeatInner::Stub,
            active,
        }
    }

    pub(crate) fn seat_session(&self) -> Option<LibSeatSession> {
        match &self.inner {
            SeatInner::Live(session) => Some(session.clone()),
            #[cfg(test)]
            SeatInner::Stub => None,
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active
    }

    pub(crate) fn set_active(&mut self, active: bool) {
        self.active = active;
    }

    pub(crate) fn change_vt(&mut self, vt: u32) -> Result<(), BackendError> {
        let vt_num = validate_vt(vt)?;
        match &mut self.inner {
            SeatInner::Live(session) => session
                .change_vt(vt_num)
                .map_err(|err| BackendError::Failed(format!("failed to change vt to {vt}: {err}"))),
            #[cfg(test)]
            SeatInner::Stub => Ok(()),
        }
    }
}

/// Transition session state to inactive and release held keys, modifiers, and grabs.
pub(crate) fn pause_state(state: &mut State) {
    state.driver.set_session_active(false);
    seat::focus_lost(state);
}

/// Apply `libseat` pause/activate transitions to session state, grabs, `libinput`, and outputs.
pub(crate) fn handle_event(state: &mut State, event: SessionEvent, input: &mut Libinput) {
    match event {
        SessionEvent::PauseSession => {
            pause_state(state);
            input.suspend();
        }
        SessionEvent::ActivateSession => {
            state.driver.set_session_active(true);
            if input.resume().is_err() {
                eprintln!("qtile: failed to resume libinput");
            }
            state.sync_outputs();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{display::tests::Harness, driver::Driver, outputs::OutputSpec};
    use qtile_core::{
        Core, Event, LockState, OutputSize,
        command::{Map, Target},
    };
    use serde_json::json;
    use smithay::{
        backend::input::{ButtonState, KeyState},
        input::{keyboard::Keycode, pointer::ButtonEvent},
        reexports::{
            wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel},
            wayland_server::Display,
        },
        utils::SERIAL_COUNTER,
    };
    use wayland_client::protocol::wl_shm;

    #[test]
    fn validates_vt_and_suppresses_sync_outputs_while_inactive()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!((validate_vt(1), validate_vt(MAX_VT)), (Ok(1), Ok(63)));
        for bad in [0, MAX_VT + 1, u32::MAX] {
            assert!(matches!(validate_vt(bad), Err(BackendError::Failed(_))));
        }

        let size = OutputSize::new(800, 600).ok_or("invalid size")?;
        let display = Display::<State>::new()?;
        let mut state = State::new_drm(
            &display.handle(),
            "qtile-1".into(),
            DrmSession::stub_for_test(false),
            Core::new(size),
            None,
        )?;
        assert!(matches!(state.driver, Driver::Drm(_)));
        let caps = state.driver.capabilities();
        assert!(!state.driver.session_active() && caps.vt_switch && caps.output_control);

        let screens = |st: &mut State| -> Result<usize, Box<dyn std::error::Error>> {
            let out = st
                .core
                .dispatch(&Target::Root, "get_screens", &[], &Map::new(), false)?;
            Ok(out.value.as_array().ok_or("expected array")?.len())
        };
        for (name, x) in [("DP-1", 800), ("eDP-1", 0)] {
            let mut spec = OutputSpec::new(name.into(), "Panel", size);
            spec.location = (x, 0);
            state.outputs.add(&display.handle(), spec);
        }
        // Inactive DRM session must suppress SyncOutputs (qw/server.c:283-288).
        state.dirty = false;
        state.sync_outputs();
        assert!(!state.dirty && screens(&mut state)? == 1);

        state.driver.set_session_active(true);
        state.sync_outputs();
        assert!(state.dirty && screens(&mut state)? == 2);

        let call = |st: &mut State, vt: serde_json::Value| {
            st.dispatch_command(&Target::Core, "change_vt", &[vt], &Map::new(), false)
        };
        assert_eq!(call(&mut state, json!(2))?.0, json!(true));
        assert_eq!(call(&mut state, json!(MAX_VT + 1))?.0, json!(false));
        assert!(call(&mut state, json!(0)).is_err());

        // core.change_vt stays allowed while Locked or Crashed (allow_when_locked).
        for lock in [LockState::Locked, LockState::Crashed] {
            state.core.handle(Event::SessionLock(lock));
            assert_eq!(call(&mut state, json!(2))?.0, json!(true));
        }
        Ok(())
    }

    #[test]
    fn pause_state_releases_keys_modifiers_and_pointer_grab()
    -> Result<(), Box<dyn std::error::Error>> {
        let size = OutputSize::new(800, 600).ok_or("invalid size")?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new_drm(
            &display.handle(),
            "qtile-1".into(),
            DrmSession::stub_for_test(true),
            Core::new(size),
            None,
        )?;
        let spec = OutputSpec::new("eDP-1".into(), "Panel", size);
        state.outputs.add(&display.handle(), spec);
        state.sync_outputs();

        let mut h = Harness::connect(&mut display, &mut state)?;
        let _ptr = h
            .probe
            .seat
            .as_ref()
            .ok_or("missing seat")?
            .get_pointer(&h.qh, ());
        let pool = h.pool(400 * 300 * 4);
        let buf = pool.create_buffer(0, 400, 300, 1600, wl_shm::Format::Argb8888, &h.qh, 1);
        let surf = h
            .probe
            .compositor
            .as_ref()
            .ok_or("missing compositor")?
            .create_surface(&h.qh, ());
        let xdg = h
            .probe
            .wm_base
            .as_ref()
            .ok_or("missing xdg_wm_base")?
            .get_xdg_surface(&surf, &h.qh, ());
        let _top: xdg_toplevel::XdgToplevel = xdg.get_toplevel(&h.qh, ());
        surf.commit();
        h.sync(&mut display, &mut state)?;
        let serial = *h.probe.serials.last().ok_or("missing serial")?;
        xdg_surface::XdgSurface::ack_configure(&xdg, serial);
        surf.attach(Some(&buf), 0, 0);
        surf.commit();
        h.sync(&mut display, &mut state)?;

        // Hold Ctrl+Alt and open an implicit pointer ClickGrab before pausing the session.
        seat::handle_key(&mut state, Keycode::new(29 + 8), KeyState::Pressed, 1);
        seat::handle_key(&mut state, Keycode::new(56 + 8), KeyState::Pressed, 2);
        let kb = state.seat.seat.get_keyboard().ok_or("missing keyboard")?;
        let ptr = state.seat.seat.get_pointer().ok_or("missing pointer")?;
        ptr.button(
            &mut state,
            &ButtonEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: 3,
                button: 272,
                state: ButtonState::Pressed,
            },
        );
        assert!(!kb.pressed_keys().is_empty());
        assert!(kb.modifier_state().ctrl && kb.modifier_state().alt);
        assert!(ptr.is_grabbed());

        pause_state(&mut state);
        assert!(!state.driver.session_active());
        assert!(kb.pressed_keys().is_empty());
        assert!(!kb.modifier_state().ctrl && !kb.modifier_state().alt);
        assert_eq!(kb.modifier_state().serialized.depressed, 0);
        assert!(!ptr.is_grabbed());
        Ok(())
    }
}
