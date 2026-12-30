//! Logical keyboard seat, default XKB keymap and data device manager.
use crate::display::State;
use smithay::{
    delegate_seat,
    input::{Seat, SeatHandler, SeatState, keyboard::XkbConfig},
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
        backend::ClientId,
        protocol::{
            wl_data_device::{self, WlDataDevice},
            wl_data_device_manager::{self, WlDataDeviceManager},
            wl_data_offer::{self, WlDataOffer},
            wl_data_source::{self, WlDataSource},
            wl_surface::WlSurface,
        },
    },
    utils::SERIAL_COUNTER,
};
use std::{error::Error, os::fd::AsFd, sync::Mutex};

// Match baseline seat name and keyboard repeat defaults (qw/server.c, inputs.py).
const SEAT_NAME: &str = "seat0";
const REPEAT_DELAY_MS: i32 = 600;
const REPEAT_RATE_HZ: i32 = 25;

pub(crate) struct SeatGlobals {
    state: SeatState<State>,
    pub(crate) seat: Seat<State>,
    // Track devices directly: Smithay 0.7.1 keeps SeatData private and removes
    // wl_data_device only on release, leaking a device and seat ref on disconnect.
    data_devices: Vec<WlDataDevice>,
    clipboard_focus: Option<ClientId>,
    selection: Option<WlDataSource>,
}

impl SeatGlobals {
    pub(crate) fn new(display: &DisplayHandle) -> Result<Self, Box<dyn Error>> {
        let mut state = SeatState::new();
        let mut seat = state.new_wl_seat(display, SEAT_NAME);
        // shortcut: default XKB keymap and repeat only, wire config and input in S16-S17.
        seat.add_keyboard(XkbConfig::default(), REPEAT_DELAY_MS, REPEAT_RATE_HZ)?;
        display.create_global::<State, WlDataDeviceManager, _>(3, ());
        Ok(Self {
            state,
            seat,
            data_devices: Vec::new(),
            clipboard_focus: None,
            selection: None,
        })
    }

    pub(crate) fn set_clipboard_focus(&mut self, dh: &DisplayHandle, focus: Option<ClientId>) {
        if self.clipboard_focus != focus {
            self.clipboard_focus = focus;
            self.send_selection(dh);
        }
    }

    fn set_selection(&mut self, dh: &DisplayHandle, source: Option<WlDataSource>) {
        let source = source.filter(Resource::is_alive);
        if let Some(old) = self.selection.as_ref()
            && source.as_ref().is_none_or(|new| new.id() != old.id())
        {
            old.cancelled();
        }
        self.selection = source;
        self.send_selection(dh);
    }

    fn send_selection(&mut self, dh: &DisplayHandle) {
        if self.selection.as_ref().is_some_and(|s| !s.is_alive()) {
            self.selection = None;
        }
        let Some(focus) = self.clipboard_focus.as_ref() else {
            return;
        };
        let mimes = self.selection.as_ref().and_then(|src| {
            src.data::<Mutex<Vec<String>>>()
                .and_then(|m| m.lock().ok())
                .map(|m| m.clone())
        });
        for device in &self.data_devices {
            let Ok(client) = dh.get_client(device.id()) else {
                continue;
            };
            if &client.id() != focus {
                continue;
            }
            match (&self.selection, &mimes) {
                (Some(src), Some(mimes)) => {
                    let Ok(offer) = client.create_resource::<WlDataOffer, _, State>(
                        dh,
                        device.version(),
                        src.downgrade(),
                    ) else {
                        continue;
                    };
                    device.data_offer(&offer);
                    for mime in mimes {
                        offer.offer(mime.clone());
                    }
                    device.selection(Some(&offer));
                }
                _ => device.selection(None),
            }
        }
    }
}

pub(crate) fn clear_dead_focus(state: &mut State) {
    if let Some(keyboard) = state.seat.seat.get_keyboard()
        && keyboard.current_focus().is_some_and(|s| !s.is_alive())
    {
        keyboard.set_focus(state, None, SERIAL_COUNTER.next_serial());
        // Smithay 0.7.1 skips focus_changed when clearing focus.
        state.seat.set_clipboard_focus(&state.display, None);
    }
}

impl SeatHandler for State {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat.state
    }

    fn focus_changed(&mut self, _: &Seat<Self>, focused: Option<&WlSurface>) {
        let focus = focused.and_then(|s| self.display.get_client(s.id()).ok().map(|c| c.id()));
        self.seat.set_clipboard_focus(&self.display, focus);
    }
}

// shortcut: default selection and disabled drag, implement clipboard and DnD policy in Phase 2 protocol parity.
impl GlobalDispatch<WlDataDeviceManager, ()> for State {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WlDataDeviceManager>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }
}

impl Dispatch<WlDataDeviceManager, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &WlDataDeviceManager,
        request: wl_data_device_manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_data_device_manager::Request::CreateDataSource { id } => {
                init.init(id, Mutex::new(Vec::<String>::new()));
            }
            wl_data_device_manager::Request::GetDataDevice { id, seat } => {
                let device = init.init(id, ());
                if Seat::<Self>::from_resource(&seat).is_some() {
                    state.seat.data_devices.push(device);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &WlDataDevice,
        request: wl_data_device::Request,
        _: &(),
        dh: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let wl_data_device::Request::SetSelection { source, .. } = request {
            let focused = state.seat.seat.get_keyboard().is_some_and(|kb| {
                kb.current_focus()
                    .is_some_and(|s| s.is_alive() && s.id().same_client_as(&resource.id()))
            });
            if focused {
                state.seat.set_selection(dh, source);
            }
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, resource: &WlDataDevice, _: &()) {
        state.seat.data_devices.retain(|d| d.id() != resource.id());
    }
}

impl Dispatch<WlDataSource, Mutex<Vec<String>>> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlDataSource,
        request: wl_data_source::Request,
        data: &Mutex<Vec<String>>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let wl_data_source::Request::Offer { mime_type } = request
            && let Ok(mut mimes) = data.lock()
            && !mimes.contains(&mime_type)
        {
            mimes.push(mime_type);
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, resource: &WlDataSource, _: &Mutex<Vec<String>>) {
        if state
            .seat
            .selection
            .as_ref()
            .is_some_and(|s| s.id() == resource.id())
        {
            state.seat.selection = None;
            state.seat.send_selection(&state.display);
        }
    }
}

impl Dispatch<WlDataOffer, Weak<WlDataSource>> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlDataOffer,
        request: wl_data_offer::Request,
        source: &Weak<WlDataSource>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let wl_data_offer::Request::Receive { mime_type, fd } = request
            && let Ok(src) = source.upgrade()
            && src
                .data::<Mutex<Vec<String>>>()
                .and_then(|m| m.lock().ok())
                .is_some_and(|m| m.contains(&mime_type))
        {
            src.send(mime_type, fd.as_fd());
        }
    }
}

delegate_seat!(State);
