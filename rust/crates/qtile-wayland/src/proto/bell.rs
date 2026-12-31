//! `xdg_system_bell_v1` handler emitting `system_bell` IPC events.

use crate::display::State;
use qtile_ipc::events::EventKind;
use smithay::{
    delegate_xdg_system_bell,
    reexports::wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    wayland::xdg_system_bell::{XdgSystemBellHandler, XdgSystemBellState},
};

pub(crate) struct BellState {
    #[allow(dead_code)] // Keeps the registered xdg_system_bell_v1 global handle.
    inner: XdgSystemBellState,
}

impl BellState {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        Self {
            inner: XdgSystemBellState::new::<State>(display),
        }
    }
}

impl XdgSystemBellHandler for State {
    fn ring(&mut self, surface: Option<WlSurface>) {
        let window_id = surface
            .as_ref()
            .and_then(|s| self.windows.id_for(s))
            .map(|id| id.0);
        self.emit(EventKind::SystemBell, window_id, None, None);
    }
}

delegate_xdg_system_bell!(State);
