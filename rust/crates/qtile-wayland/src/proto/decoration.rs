//! XDG and legacy KDE server-side decoration managers (always enforce SSD).

use crate::display::State;
use smithay::{
    delegate_kde_decoration,
    reexports::{
        wayland_protocols::xdg::decoration::zv1::server::{
            zxdg_decoration_manager_v1::{self, ZxdgDecorationManagerV1},
            zxdg_toplevel_decoration_v1::{self, Mode as XdgMode, ZxdgToplevelDecorationV1},
        },
        wayland_protocols_misc::server_decoration::server::{
            org_kde_kwin_server_decoration::{Mode as KdeMode, OrgKdeKwinServerDecoration},
            org_kde_kwin_server_decoration_manager::Mode as KdeDefaultMode,
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, Resource, WEnum, delegate_global_dispatch,
            protocol::wl_surface::WlSurface,
        },
    },
    wayland::shell::{
        kde::decoration::{KdeDecorationHandler, KdeDecorationState},
        xdg::{
            ToplevelSurface,
            decoration::{
                XdgDecorationHandler, XdgDecorationManagerGlobalData, XdgDecorationState,
            },
        },
    },
};

pub(crate) struct DecorationState {
    #[allow(dead_code)] // Keeps the registered zxdg_decoration_manager_v1 global handle.
    xdg: XdgDecorationState,
    kde: KdeDecorationState,
}

impl DecorationState {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        Self {
            xdg: XdgDecorationState::new::<State>(display),
            kde: KdeDecorationState::new::<State>(display, KdeDefaultMode::Server),
        }
    }
}

fn enforce_ssd(state: &mut State, toplevel: &ToplevelSurface) {
    toplevel.with_pending_state(|s| s.decoration_mode = Some(XdgMode::ServerSide));
    // Track serials through Windows so client acks never fail check_ack.
    state.windows.request_configure(toplevel.wl_surface());
}

impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        enforce_ssd(self, &toplevel);
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: XdgMode) {
        enforce_ssd(self, &toplevel);
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        enforce_ssd(self, &toplevel);
    }
}

impl KdeDecorationHandler for State {
    fn kde_decoration_state(&self) -> &KdeDecorationState {
        &self.proto.decoration.kde
    }

    fn new_decoration(&mut self, _surface: &WlSurface, decoration: &OrgKdeKwinServerDecoration) {
        decoration.mode(KdeMode::Server);
    }

    fn request_mode(
        &mut self,
        _surface: &WlSurface,
        decoration: &OrgKdeKwinServerDecoration,
        _mode: WEnum<KdeMode>,
    ) {
        decoration.mode(KdeMode::Server);
    }
}

// Wrap ZxdgDecorationManagerV1 and ZxdgToplevelDecorationV1 to avoid Smithay 0.7.1's
// get_toplevel().unwrap() panic and to resend ServerSide after post-init mode requests.
impl Dispatch<ZxdgDecorationManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &ZxdgDecorationManagerV1,
        request: zxdg_decoration_manager_v1::Request,
        data: &(),
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let zxdg_decoration_manager_v1::Request::GetToplevelDecoration { ref toplevel, .. } =
            request
            && state
                .xdg
                .get_toplevel(toplevel)
                .filter(ToplevelSurface::alive)
                .is_none()
        {
            resource.post_error(
                zxdg_toplevel_decoration_v1::Error::Orphaned,
                "xdg_toplevel is destroyed",
            );
            return;
        }
        <XdgDecorationState as Dispatch<ZxdgDecorationManagerV1, (), Self>>::request(
            state, client, resource, request, data, dh, init,
        );
    }
}

impl Dispatch<ZxdgToplevelDecorationV1, ToplevelSurface> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &ZxdgToplevelDecorationV1,
        request: zxdg_toplevel_decoration_v1::Request,
        toplevel: &ToplevelSurface,
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            zxdg_toplevel_decoration_v1::Request::SetMode {
                mode: WEnum::Value(_),
            }
            | zxdg_toplevel_decoration_v1::Request::UnsetMode => {
                if toplevel.is_initial_configure_sent() {
                    resource.configure(XdgMode::ServerSide);
                }
                enforce_ssd(state, toplevel);
            }
            zxdg_toplevel_decoration_v1::Request::Destroy => {
                <XdgDecorationState as Dispatch<ZxdgToplevelDecorationV1, ToplevelSurface, Self>>::request(
                    state, client, resource, request, toplevel, dh, init,
                );
            }
            _ => {}
        }
    }
}

delegate_global_dispatch!(
    State: [ZxdgDecorationManagerV1: XdgDecorationManagerGlobalData] => XdgDecorationState
);
delegate_kde_decoration!(State);
