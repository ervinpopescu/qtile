//! `zwp_pointer_gestures_v1` v3 global registration via Smithay.

use crate::display::State;
use smithay::{
    delegate_pointer_gestures, reexports::wayland_server::DisplayHandle,
    wayland::pointer_gestures::PointerGesturesState,
};

pub(crate) struct PointerGestures {
    #[allow(dead_code)] // Keeps the registered zwp_pointer_gestures_v1 global handle.
    state: PointerGesturesState,
}

impl PointerGestures {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        Self {
            state: PointerGesturesState::new::<State>(display),
        }
    }
}

delegate_pointer_gestures!(State);
