//! `xdg_activation_v1` handler requiring a valid seat token and unlocked state.

use crate::{display::State, xdg};
use qtile_core::Event;
use smithay::{
    delegate_xdg_activation,
    input::Seat,
    reexports::wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    wayland::xdg_activation::{
        XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
    },
};
use std::time::Duration;

const TOKEN_MAX_AGE: Duration = Duration::from_secs(10);
const MAX_PENDING_TOKENS: usize = 64;

pub(crate) struct ActivationState {
    inner: XdgActivationState,
}

impl ActivationState {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        Self {
            inner: XdgActivationState::new::<State>(display),
        }
    }
}

fn has_valid_seat(data: &XdgActivationTokenData) -> bool {
    data.serial
        .as_ref()
        .is_some_and(|(_, seat)| Seat::<State>::from_resource(seat).is_some())
}

impl XdgActivationHandler for State {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.proto.activation.inner
    }

    fn token_created(&mut self, _token: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        let state = &mut self.proto.activation.inner;
        state.retain_tokens(|_, t| t.timestamp.elapsed() < TOKEN_MAX_AGE);
        if state.tokens().count() >= MAX_PENDING_TOKENS {
            return false;
        }
        has_valid_seat(&data)
    }

    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        token_data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        self.proto.activation.inner.remove_token(&token);
        if self.core.is_locked()
            || token_data.timestamp.elapsed() >= TOKEN_MAX_AGE
            || !has_valid_seat(&token_data)
        {
            return;
        }
        let Some(id) = self.windows.id_for(&surface) else {
            return;
        };
        if self.core.focus() == Some(id) {
            return;
        }
        let effects = self.core.handle(Event::Focus {
            window: id,
            warp: false,
        });
        xdg::apply(self, &effects);
    }
}

delegate_xdg_activation!(State);
