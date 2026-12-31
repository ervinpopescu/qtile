//! Protocol extension registry seam for Phase 2 Wayland globals.
//!
//! New protocol handlers register their state fields here and plug into the
//! `init`, `on_commit`, and `on_output_removed` hooks so parallel feature tracks
//! keep edits to `display.rs` minimal.

pub(crate) mod foreign_toplevel;
pub(crate) mod workspace;

use crate::display::State;
use smithay::{
    reexports::wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    wayland::output::OutputManagerState,
};

pub(crate) struct Protocols {
    #[allow(dead_code)] // Keeps the registered zxdg_output_manager_v1 global handle.
    pub(crate) output_manager: OutputManagerState,
    pub(crate) foreign_toplevel: foreign_toplevel::ForeignToplevelState,
    pub(crate) workspace: workspace::WorkspaceManagerState,
}

impl Protocols {
    /// Register shared Phase 2 protocol globals on `display`.
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        Self {
            output_manager: OutputManagerState::new_with_xdg_output::<State>(display),
            foreign_toplevel: foreign_toplevel::ForeignToplevelState::new(display),
            workspace: workspace::WorkspaceManagerState::new(display),
        }
    }

    /// Hook called from `CompositorHandler::commit` after buffer and shell commit handling.
    pub(crate) fn on_commit(&mut self, _surface: &WlSurface) {}
}
