//! Protocol extension registry seam for Phase 2 Wayland globals.
//!
//! New protocol handlers register their state fields here and plug into the
//! `init`, `on_commit`, and `on_output_removed` hooks so parallel feature tracks
//! keep edits to `display.rs` minimal.

pub(crate) mod activation;
pub(crate) mod bell;
pub(crate) mod decoration;
pub(crate) mod foreign_toplevel;
pub(crate) mod idle;
pub(crate) mod layer_shell;
pub(crate) mod output_management;
pub(crate) mod output_power;
pub(crate) mod pointer_constraints;
mod pointer_gestures;
pub(crate) mod popup;
pub(crate) mod selection;
pub(crate) mod session_lock;
pub(crate) mod shortcuts_inhibit;
pub(crate) mod surface_ext;
mod virtual_input;
pub(crate) mod workspace;

use crate::display::State;
use qtile_core::OutputId;
use smithay::{
    delegate_cursor_shape,
    reexports::wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    wayland::{
        cursor_shape::CursorShapeManagerState,
        keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState, output::OutputManagerState,
        pointer_constraints::PointerConstraintsState,
        relative_pointer::RelativePointerManagerState,
    },
};

pub(crate) struct Protocols {
    #[allow(dead_code)] // Keeps the registered zxdg_output_manager_v1 global handle.
    pub(crate) output_manager: OutputManagerState,
    pub(crate) foreign_toplevel: foreign_toplevel::ForeignToplevelState,
    pub(crate) output_management: output_management::OutputManagementState,
    pub(crate) output_power: output_power::OutputPowerState,
    pub(crate) workspace: workspace::WorkspaceManagerState,
    #[allow(dead_code)] // Keeps the registered zwp_relative_pointer_manager_v1 global handle.
    relative_pointer: RelativePointerManagerState,
    #[allow(dead_code)] // Keeps the registered zwp_pointer_constraints_v1 global handle.
    constraints: PointerConstraintsState,
    pub(crate) active_constraint: Option<pointer_constraints::ActiveConstraint>,
    pub(crate) shortcuts_inhibit: KeyboardShortcutsInhibitState,
    #[allow(dead_code)] // Keeps the registered wp_cursor_shape_manager_v1 v2 global handle.
    pub(crate) cursor_shape: CursorShapeManagerState,
    pub(crate) session_lock: session_lock::SessionLock,
    pub(crate) virtual_input: virtual_input::VirtualInputState,
    pub(crate) popups: popup::PopupState,
    pub(crate) decoration: decoration::DecorationState,
    pub(crate) activation: activation::ActivationState,
    pub(crate) layer_shell: layer_shell::LayerShellState,
    #[allow(dead_code)] // Keeps the registered xdg_system_bell_v1 global handle.
    pub(crate) bell: bell::BellState,
    pub(crate) selection: selection::SelectionState,
    #[allow(dead_code)] // Keeps the registered zwp_pointer_gestures_v1 global handle.
    pub(crate) pointer_gestures: pointer_gestures::PointerGestures,
    #[allow(dead_code)] // Keeps registered surface extension globals alive.
    pub(crate) surface_ext: surface_ext::SurfaceExtState,
}

impl Protocols {
    /// Register shared Phase 2 protocol globals on `display`.
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        let (relative_pointer, constraints) = pointer_constraints::init(display);
        Self {
            output_manager: OutputManagerState::new_with_xdg_output::<State>(display),
            foreign_toplevel: foreign_toplevel::ForeignToplevelState::new(display),
            output_management: output_management::OutputManagementState::new(display),
            output_power: output_power::OutputPowerState::new(display),
            workspace: workspace::WorkspaceManagerState::new(display),
            relative_pointer,
            constraints,
            active_constraint: None,
            shortcuts_inhibit: KeyboardShortcutsInhibitState::new::<State>(display),
            cursor_shape: CursorShapeManagerState::new::<State>(display),
            session_lock: session_lock::SessionLock::new(display),
            virtual_input: virtual_input::VirtualInputState::new(
                display,
                virtual_input::allow_all_clients,
            ),
            popups: popup::PopupState::default(),
            decoration: decoration::DecorationState::new(display),
            activation: activation::ActivationState::new(display),
            layer_shell: layer_shell::LayerShellState::new(display),
            bell: bell::BellState::new(display),
            selection: selection::SelectionState::new(display),
            pointer_gestures: pointer_gestures::PointerGestures::new(display),
            surface_ext: surface_ext::SurfaceExtState::new(display),
        }
    }

    /// Hook called when an output is removed from the compositor.
    #[allow(dead_code)] // Called by output hotplug removal in DRM track and unit tests.
    pub(crate) fn on_output_removed(&mut self, id: OutputId) {
        self.output_management.on_output_removed(id);
        self.output_power.on_output_removed(id);
    }

    /// Hook called from `CompositorHandler::commit` after buffer and shell commit handling.
    pub(crate) fn on_commit(&mut self, surface: &WlSurface) -> bool {
        let selection_dirty = self.selection.on_commit(surface);
        selection_dirty || self.session_lock.is_lock_surface(surface)
    }

    /// Hook called from `CompositorHandler::destroyed`.
    pub(crate) fn on_surface_destroyed(&mut self, surface: &WlSurface) -> bool {
        self.selection.on_surface_destroyed(surface)
    }
}

/// Hook called from `CompositorHandler::commit` after buffer and shell commit handling.
pub(crate) fn on_commit(state: &mut State, surface: &WlSurface) {
    layer_shell::on_commit(state, surface);
    popup::on_commit(state, surface);
}

delegate_cursor_shape!(State);
