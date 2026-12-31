//! Clipboard, primary selection, data control, and drag-and-drop handlers.

use crate::{display::State, input::FocusTarget};
use qtile_core::Core;
use smithay::{
    input::Seat,
    reexports::{
        wayland_protocols::{
            ext::data_control::v1::server::{
                ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
                ext_data_control_manager_v1::ExtDataControlManagerV1,
                ext_data_control_source_v1::ExtDataControlSourceV1,
            },
            wp::primary_selection::zv1::server::{
                zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
                zwp_primary_selection_device_v1::{self, ZwpPrimarySelectionDeviceV1},
                zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
            },
        },
        wayland_protocols_wlr::data_control::v1::server::{
            zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
            zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
            zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
        },
        wayland_server::{
            Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource,
            backend::{ClientData, ClientId, ObjectId},
            delegate_dispatch, delegate_global_dispatch,
            protocol::{
                wl_data_device::{self, WlDataDevice},
                wl_data_device_manager::{DndAction, WlDataDeviceManager},
                wl_data_source::WlDataSource,
                wl_surface::WlSurface,
            },
        },
    },
    utils::SERIAL_COUNTER,
    wayland::selection::{
        SelectionHandler, SelectionTarget,
        data_device::{
            ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, DataDeviceUserData,
            DataSourceUserData, ServerDndGrabHandler, clear_data_device_selection,
            default_action_chooser, set_data_device_focus,
        },
        ext_data_control::{
            DataControlHandler as ExtDataControlHandler, DataControlState as ExtDataControlState,
            ExtDataControlDeviceUserData, ExtDataControlManagerGlobalData,
            ExtDataControlManagerUserData, ExtDataControlSourceUserData,
        },
        primary_selection::{
            PrimaryDeviceManagerGlobalData, PrimaryDeviceUserData, PrimarySelectionHandler,
            PrimarySelectionState, PrimarySourceUserData, clear_primary_selection,
            set_primary_focus,
        },
        wlr_data_control::{
            DataControlDeviceUserData, DataControlHandler as WlrDataControlHandler,
            DataControlManagerGlobalData, DataControlManagerUserData, DataControlSourceUserData,
            DataControlState as WlrDataControlState,
        },
    },
};
use std::{
    collections::HashSet,
    io::{ErrorKind, Read, Write},
    mem,
    os::unix::net::UnixStream,
};

struct EvictClient;
impl ClientData for EvictClient {}

struct EvictGlobal;
struct EvictResource;

enum DeadDevice {
    Data(WlDataDevice),
    Primary(ZwpPrimarySelectionDeviceV1),
    Wlr(ZwlrDataControlDeviceV1),
    Ext(ExtDataControlDeviceV1),
}

pub(crate) struct SelectionState {
    data_device: DataDeviceState,
    primary: PrimarySelectionState,
    wlr_control: WlrDataControlState,
    ext_control: ExtDataControlState,
    clipboard_source: Option<ObjectId>,
    primary_source: Option<ObjectId>,
    drag_icon: Option<WlSurface>,
    dnd_active: bool,
    restore_focus: bool,
    // shortcut: Smithay 0.7.1 keeps SeatData private and removes devices only on explicit
    // release/destroy, while wayland-server keeps DataInit private. Drain abruptly
    // disconnected devices via a hidden global in step(); remove once Smithay prunes on disconnect.
    released: HashSet<ObjectId>,
    pending_evictions: Vec<DeadDevice>,
}

impl SelectionState {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        let data_device = DataDeviceState::new::<State>(display);
        let primary = PrimarySelectionState::new::<State>(display);
        let wlr_control = WlrDataControlState::new::<State, _>(display, Some(&primary), |_| true);
        let ext_control = ExtDataControlState::new::<State, _>(display, Some(&primary), |_| true);
        display.create_global::<State, WlDataDeviceManager, _>(1, EvictGlobal);
        Self {
            data_device,
            primary,
            wlr_control,
            ext_control,
            clipboard_source: None,
            primary_source: None,
            drag_icon: None,
            dnd_active: false,
            restore_focus: false,
            released: HashSet::new(),
            pending_evictions: Vec::new(),
        }
    }

    pub(crate) fn drag_icon(&self, locked: bool) -> Option<&WlSurface> {
        (!locked)
            .then_some(self.drag_icon.as_ref())
            .flatten()
            .filter(|s| s.is_alive())
    }

    pub(crate) fn on_commit(&self, surface: &WlSurface) -> bool {
        self.drag_icon
            .as_ref()
            .is_some_and(|icon| icon.id() == surface.id())
    }

    pub(crate) fn on_surface_destroyed(&mut self, surface: &WlSurface) -> bool {
        if self
            .drag_icon
            .as_ref()
            .is_some_and(|icon| icon.id() == surface.id())
        {
            self.drag_icon = None;
            return true;
        }
        false
    }
}

/// Sync both clipboard and primary selection focus, clearing both when locked.
pub(crate) fn set_focus(
    dh: &DisplayHandle,
    seat: &Seat<State>,
    core: &Core,
    focused: Option<&WlSurface>,
) {
    let client = (!core.is_locked())
        .then_some(focused)
        .flatten()
        .and_then(|s| dh.get_client(s.id()).ok());
    set_data_device_focus(dh, seat, client.clone());
    set_primary_focus(dh, seat, client);
}

/// Clear both clipboard and primary selection focus immediately.
pub(crate) fn clear_focus(dh: &DisplayHandle, seat: &Seat<State>) {
    set_data_device_focus(dh, seat, None);
    set_primary_focus(dh, seat, None);
}

/// Cancel an active drag-and-drop grab without disrupting non-DnD held grabs.
pub(crate) fn cancel_drag(state: &mut State) {
    if state.proto.selection.dnd_active {
        crate::input::cancel_grabs(state);
    }
}

fn has_kbd_focus(state: &State, resource_id: &ObjectId) -> bool {
    state
        .seat
        .seat
        .get_keyboard()
        .is_some_and(|kb| kb.client_of_object_has_focus(resource_id))
}

fn record_source(state: &mut State, target: SelectionTarget, source: Option<ObjectId>) {
    match target {
        SelectionTarget::Clipboard => state.proto.selection.clipboard_source = source,
        SelectionTarget::Primary => state.proto.selection.primary_source = source,
    }
}

fn clear_if_active(state: &mut State, id: &ObjectId) {
    if state.proto.selection.clipboard_source.as_ref() == Some(id) {
        state.proto.selection.clipboard_source = None;
        clear_data_device_selection(&state.display, &state.seat.seat);
    }
    if state.proto.selection.primary_source.as_ref() == Some(id) {
        state.proto.selection.primary_source = None;
        clear_primary_selection(&state.display, &state.seat.seat);
    }
}

fn read_u32_ne(bytes: &[u8], off: usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    let arr: [u8; 4] = bytes.get(off..end)?.try_into().ok()?;
    Some(u32::from_ne_bytes(arr))
}

fn find_evict_global(buf: &[u8]) -> Option<u32> {
    let mut off = 0usize;
    while off.checked_add(8).is_some_and(|end| end <= buf.len()) {
        let oid = read_u32_ne(buf, off)?;
        let word = read_u32_ne(buf, off + 4)?;
        let size = (word >> 16) as usize;
        let op = word & 0xffff;
        if size < 8 {
            return None;
        }
        let body = buf.get(off + 8..off.checked_add(size)?)?;
        off = off.checked_add(size)?;
        if oid == 2 && op == 0 && body.len() >= 12 {
            let name = read_u32_ne(body, 0)?;
            let slen = read_u32_ne(body, 4)? as usize;
            let padded = (slen.checked_add(3)?) & !3;
            let ver_off = 8usize.checked_add(padded)?;
            let iface = body.get(8..8usize.checked_add(slen.saturating_sub(1))?)?;
            let ver = read_u32_ne(body, ver_off)?;
            if iface == b"wl_data_device_manager" && ver == 1 {
                return Some(name);
            }
        }
    }
    None
}

fn encode_bind(name: u32) -> [u8; 48] {
    let mut msg = [0u8; 48];
    let iface = b"wl_data_device_manager\0";
    let words = [
        2u32,
        48u32 << 16,
        name,
        iface.len() as u32,
        0,
        0,
        0,
        0,
        0,
        0,
        1,
        3,
    ];
    for (dst, word) in msg.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        dst.copy_from_slice(&word.to_ne_bytes());
    }
    if let Some(slot) = msg.get_mut(16..16 + iface.len()) {
        slot.copy_from_slice(iface);
    }
    msg
}

/// Restore keyboard and selection focus queued by `ClientDndGrabHandler::dropped`.
///
/// Deferred because Smithay 0.7.1 holds a mutable borrow of `SeatData` across
/// `ClientDndGrabHandler::dropped`, so calling `set_focus` inside it panics.
pub(crate) fn flush_pending_focus(state: &mut State) {
    if !mem::take(&mut state.proto.selection.restore_focus) {
        return;
    }
    let Some(kb) = state.seat.seat.get_keyboard() else {
        return;
    };
    if state.core.is_locked() {
        kb.set_focus(state, None, SERIAL_COUNTER.next_serial());
        clear_focus(&state.display, &state.seat.seat);
        return;
    }
    let target = state.core.focus().and_then(|id| {
        state
            .windows
            .visible_top_down()
            .find(|w| w.id == id)
            .map(|w| FocusTarget::Wayland(w.surface.clone()))
    });
    let cleared = target.is_none();
    kb.set_focus(state, target, SERIAL_COUNTER.next_serial());
    if cleared {
        clear_focus(&state.display, &state.seat.seat);
    }
}

/// Remove abruptly disconnected selection devices from Smithay's private `SeatData`.
pub(crate) fn evict_dead_devices(display: &mut Display<State>, state: &mut State) {
    if state.proto.selection.pending_evictions.is_empty() {
        return;
    }
    let Ok((srv, mut cli)) = UnixStream::pair() else {
        state.proto.selection.pending_evictions.clear();
        return;
    };
    let _ = cli.set_nonblocking(true);
    let Ok(client) = display
        .handle()
        .insert_client(srv, std::sync::Arc::new(EvictClient))
    else {
        state.proto.selection.pending_evictions.clear();
        return;
    };
    let cid = client.id();
    let mut req = [0u8; 12];
    req[0..4].copy_from_slice(&1u32.to_ne_bytes());
    req[4..8].copy_from_slice(&((12u32 << 16) | 1).to_ne_bytes());
    req[8..12].copy_from_slice(&2u32.to_ne_bytes());
    if cli.write_all(&req).is_ok()
        && display
            .backend()
            .dispatch_single_client(state, cid.clone())
            .is_ok()
        && display.backend().flush(Some(cid.clone())).is_ok()
    {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut target = None;
        while target.is_none() {
            match cli.read(&mut chunk) {
                Ok(0) => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
                Ok(n) => {
                    if let Some(bytes) = chunk.get(..n) {
                        buf.extend_from_slice(bytes);
                    }
                    target = find_evict_global(&buf);
                }
            }
        }
        if let Some(name) = target
            && cli.write_all(&encode_bind(name)).is_ok()
        {
            let _ = display.backend().dispatch_single_client(state, cid.clone());
        }
    }
    state.proto.selection.pending_evictions.clear();
    drop(cli);
    let _ = display.backend().dispatch_single_client(state, cid);
}

impl GlobalDispatch<WlDataDeviceManager, EvictGlobal> for State {
    fn bind(
        state: &mut Self,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<WlDataDeviceManager>,
        _: &EvictGlobal,
        init: &mut DataInit<'_, Self>,
    ) {
        let evicted = mem::take(&mut state.proto.selection.pending_evictions);
        macro_rules! evict_one {
            ($state_ty:ty, $res_ty:ty, $udata_ty:ty, $res:expr, $req:expr) => {
                if let Some(udata) = $res.data::<$udata_ty>() {
                    <$state_ty as Dispatch<$res_ty, $udata_ty, Self>>::request(
                        state, client, &$res, $req, udata, dh, init,
                    );
                }
            };
        }
        for dev in evicted {
            match dev {
                DeadDevice::Data(res) => evict_one!(
                    DataDeviceState,
                    WlDataDevice,
                    DataDeviceUserData,
                    res,
                    wl_data_device::Request::Release
                ),
                DeadDevice::Primary(res) => evict_one!(
                    PrimarySelectionState,
                    ZwpPrimarySelectionDeviceV1,
                    PrimaryDeviceUserData,
                    res,
                    zwp_primary_selection_device_v1::Request::Destroy
                ),
                DeadDevice::Wlr(res) => evict_one!(
                    WlrDataControlState,
                    ZwlrDataControlDeviceV1,
                    DataControlDeviceUserData,
                    res,
                    zwlr_data_control_device_v1::Request::Destroy
                ),
                DeadDevice::Ext(res) => evict_one!(
                    ExtDataControlState,
                    ExtDataControlDeviceV1,
                    ExtDataControlDeviceUserData,
                    res,
                    ext_data_control_device_v1::Request::Destroy
                ),
            }
        }
        init.init(resource, EvictResource);
    }

    fn can_view(client: Client, _: &EvictGlobal) -> bool {
        client.get_data::<EvictClient>().is_some()
    }
}

impl Dispatch<WlDataDeviceManager, EvictResource> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlDataDeviceManager,
        _: smithay::reexports::wayland_server::protocol::wl_data_device_manager::Request,
        _: &EvictResource,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}

impl SelectionHandler for State {
    type SelectionUserData = ();
}

impl DataDeviceHandler for State {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.proto.selection.data_device
    }

    fn action_choice(&mut self, available: DndAction, preferred: DndAction) -> DndAction {
        default_action_chooser(available, preferred)
    }
}

impl ClientDndGrabHandler for State {
    fn started(&mut self, _: Option<WlDataSource>, icon: Option<WlSurface>, _: Seat<Self>) {
        self.proto.selection.dnd_active = true;
        if icon.is_some() {
            self.dirty = true;
        }
        self.proto.selection.drag_icon = icon;
    }

    fn dropped(&mut self, _: Option<WlSurface>, _: bool, _: Seat<Self>) {
        self.proto.selection.dnd_active = false;
        if self.proto.selection.drag_icon.take().is_some() {
            self.dirty = true;
        }
        // Defer focus restore until DnDGrab::drop releases its SeatData borrow.
        self.proto.selection.restore_focus = true;
    }
}

impl ServerDndGrabHandler for State {}

impl PrimarySelectionHandler for State {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.proto.selection.primary
    }
}

impl WlrDataControlHandler for State {
    fn data_control_state(&self) -> &WlrDataControlState {
        &self.proto.selection.wlr_control
    }
}

impl ExtDataControlHandler for State {
    fn data_control_state(&self) -> &ExtDataControlState {
        &self.proto.selection.ext_control
    }
}

macro_rules! wrap_device_dispatch {
    (
        $state_ty:ty, $res_ty:ty, $udata_ty:ty, $dead:ident,
        $check_focus:expr,
        $destroy_pat:pat, $set_target:expr, $set_first:pat_param => $first_src:expr
        $(, primary $set_prim:pat_param => $prim_src:expr)?
        $(, guard $guard_extra:pat_param)?
    ) => {
        impl Dispatch<$res_ty, $udata_ty> for State {
            fn request(
                state: &mut Self,
                client: &Client,
                resource: &$res_ty,
                request: <$res_ty as Resource>::Request,
                data: &$udata_ty,
                dh: &DisplayHandle,
                init: &mut DataInit<'_, Self>,
            ) {
                match &request {
                    $destroy_pat => {
                        state.proto.selection.released.insert(resource.id());
                    }
                    $set_first => {
                        if state.core.is_locked() {
                            return;
                        }
                        if !$check_focus || has_kbd_focus(state, &resource.id()) {
                            record_source(state, $set_target, $first_src);
                        }
                    }
                    $(
                        $set_prim => {
                            if state.core.is_locked() {
                                return;
                            }
                            if !$check_focus || has_kbd_focus(state, &resource.id()) {
                                record_source(state, SelectionTarget::Primary, $prim_src);
                            }
                        }
                    )?
                    $(
                        $guard_extra => {
                            if state.core.is_locked() {
                                return;
                            }
                        }
                    )?
                    _ => {}
                }
                <$state_ty as Dispatch<$res_ty, $udata_ty, Self>>::request(
                    state, client, resource, request, data, dh, init,
                );
            }

            fn destroyed(state: &mut Self, _: ClientId, resource: &$res_ty, _: &$udata_ty) {
                if !state.proto.selection.released.remove(&resource.id()) {
                    state
                        .proto
                        .selection
                        .pending_evictions
                        .push(DeadDevice::$dead(resource.clone()));
                }
            }
        }
    };
}

wrap_device_dispatch!(
    DataDeviceState, WlDataDevice, DataDeviceUserData, Data, true,
    wl_data_device::Request::Release,
    SelectionTarget::Clipboard,
    wl_data_device::Request::SetSelection { source, .. } => source.as_ref().map(Resource::id),
    guard wl_data_device::Request::StartDrag { .. }
);
wrap_device_dispatch!(
    PrimarySelectionState, ZwpPrimarySelectionDeviceV1, PrimaryDeviceUserData, Primary, true,
    zwp_primary_selection_device_v1::Request::Destroy,
    SelectionTarget::Primary,
    zwp_primary_selection_device_v1::Request::SetSelection { source, .. } => source.as_ref().map(Resource::id)
);
wrap_device_dispatch!(
    WlrDataControlState, ZwlrDataControlDeviceV1, DataControlDeviceUserData, Wlr, false,
    zwlr_data_control_device_v1::Request::Destroy,
    SelectionTarget::Clipboard,
    zwlr_data_control_device_v1::Request::SetSelection { source } => source.as_ref().map(Resource::id),
    primary zwlr_data_control_device_v1::Request::SetPrimarySelection { source } => source.as_ref().map(Resource::id)
);
wrap_device_dispatch!(
    ExtDataControlState, ExtDataControlDeviceV1, ExtDataControlDeviceUserData, Ext, false,
    ext_data_control_device_v1::Request::Destroy,
    SelectionTarget::Clipboard,
    ext_data_control_device_v1::Request::SetSelection { source } => source.as_ref().map(Resource::id),
    primary ext_data_control_device_v1::Request::SetPrimarySelection { source } => source.as_ref().map(Resource::id)
);

macro_rules! wrap_source_dispatch {
    ($state_ty:ty, $res_ty:ty, $udata_ty:ty) => {
        impl Dispatch<$res_ty, $udata_ty> for State {
            fn request(
                state: &mut Self,
                client: &Client,
                resource: &$res_ty,
                request: <$res_ty as Resource>::Request,
                data: &$udata_ty,
                dh: &DisplayHandle,
                init: &mut DataInit<'_, Self>,
            ) {
                <$state_ty as Dispatch<$res_ty, $udata_ty, Self>>::request(
                    state, client, resource, request, data, dh, init,
                );
            }

            fn destroyed(state: &mut Self, cid: ClientId, resource: &$res_ty, data: &$udata_ty) {
                <$state_ty as Dispatch<$res_ty, $udata_ty, Self>>::destroyed(
                    state, cid, resource, data,
                );
                clear_if_active(state, &resource.id());
            }
        }
    };
}

wrap_source_dispatch!(DataDeviceState, WlDataSource, DataSourceUserData);
wrap_source_dispatch!(
    PrimarySelectionState,
    ZwpPrimarySelectionSourceV1,
    PrimarySourceUserData
);
wrap_source_dispatch!(
    WlrDataControlState,
    ZwlrDataControlSourceV1,
    DataControlSourceUserData
);
wrap_source_dispatch!(
    ExtDataControlState,
    ExtDataControlSourceV1,
    ExtDataControlSourceUserData
);

delegate_global_dispatch!(State: [WlDataDeviceManager: ()] => DataDeviceState);
delegate_dispatch!(State: [WlDataDeviceManager: ()] => DataDeviceState);
delegate_global_dispatch!(
    State: [ZwpPrimarySelectionDeviceManagerV1: PrimaryDeviceManagerGlobalData] => PrimarySelectionState
);
delegate_dispatch!(State: [ZwpPrimarySelectionDeviceManagerV1: ()] => PrimarySelectionState);
delegate_global_dispatch!(
    State: [ZwlrDataControlManagerV1: DataControlManagerGlobalData] => WlrDataControlState
);
delegate_dispatch!(State: [ZwlrDataControlManagerV1: DataControlManagerUserData] => WlrDataControlState);
delegate_global_dispatch!(
    State: [ExtDataControlManagerV1: ExtDataControlManagerGlobalData] => ExtDataControlState
);
delegate_dispatch!(State: [ExtDataControlManagerV1: ExtDataControlManagerUserData] => ExtDataControlState);

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::{display::tests::setup_with, input, render::Scene, xdg};
    use qtile_core::{Core, Effect, Event, LockState, OutputSize, WindowId, layout::Placement};
    use smithay::{
        backend::{
            input::{
                ButtonState, Device, DeviceCapability, InputBackend, InputEvent,
                PointerButtonEvent, PointerMotionEvent, UnusedEvent,
            },
            renderer::{Bind, ExportMem, Offscreen, pixman::PixmanRenderer},
        },
        reexports::{
            wayland_protocols::{
                ext::data_control::v1::client::{
                    ext_data_control_device_v1, ext_data_control_manager_v1,
                    ext_data_control_offer_v1, ext_data_control_source_v1,
                },
                wp::primary_selection::zv1::client::{
                    zwp_primary_selection_device_manager_v1, zwp_primary_selection_device_v1,
                    zwp_primary_selection_offer_v1, zwp_primary_selection_source_v1,
                },
                xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
            },
            wayland_protocols_wlr::data_control::v1::client::{
                zwlr_data_control_device_v1, zwlr_data_control_manager_v1,
                zwlr_data_control_offer_v1, zwlr_data_control_source_v1,
            },
            wayland_server::Display,
        },
        utils::Rectangle,
    };
    use std::{error::Error, os::fd::AsFd, path::PathBuf};
    use wayland_client::{
        Connection, Dispatch as CDispatch, EventQueue, QueueHandle, delegate_noop,
        event_created_child,
        protocol::{
            wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager,
            wl_data_offer, wl_data_source, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
            wl_surface,
        },
    };

    type TestResult = Result<(), Box<dyn Error>>;
    type MappedWin = (
        wl_surface::WlSurface,
        wl_shm_pool::WlShmPool,
        wl_buffer::WlBuffer,
        xdg_surface::XdgSurface,
        xdg_toplevel::XdgToplevel,
    );

    struct FakeBackend;
    #[derive(PartialEq, Eq, Hash)]
    struct FakeDev;
    impl Device for FakeDev {
        fn id(&self) -> String {
            "m".into()
        }
        fn name(&self) -> String {
            "m".into()
        }
        fn has_capability(&self, c: DeviceCapability) -> bool {
            c == DeviceCapability::Pointer
        }
        fn usb_id(&self) -> Option<(u32, u32)> {
            None
        }
        fn syspath(&self) -> Option<PathBuf> {
            None
        }
    }
    struct Rel(f64, f64);
    struct Btn(u32, ButtonState);
    impl smithay::backend::input::Event<FakeBackend> for Rel {
        fn time(&self) -> u64 {
            1000
        }
        fn device(&self) -> FakeDev {
            FakeDev
        }
    }
    impl smithay::backend::input::Event<FakeBackend> for Btn {
        fn time(&self) -> u64 {
            1000
        }
        fn device(&self) -> FakeDev {
            FakeDev
        }
    }
    impl PointerMotionEvent<FakeBackend> for Rel {
        fn delta_x(&self) -> f64 {
            self.0
        }
        fn delta_y(&self) -> f64 {
            self.1
        }
        fn delta_x_unaccel(&self) -> f64 {
            self.0
        }
        fn delta_y_unaccel(&self) -> f64 {
            self.1
        }
    }
    impl PointerButtonEvent<FakeBackend> for Btn {
        fn button_code(&self) -> u32 {
            self.0
        }
        fn state(&self) -> ButtonState {
            self.1
        }
    }
    impl InputBackend for FakeBackend {
        type Device = FakeDev;
        type KeyboardKeyEvent = UnusedEvent;
        type PointerAxisEvent = UnusedEvent;
        type PointerButtonEvent = Btn;
        type PointerMotionEvent = Rel;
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

    #[derive(Default)]
    struct SelProbe {
        globals: Vec<(u32, String, u32)>,
        comp: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        seat: Option<wl_seat::WlSeat>,
        wm: Option<xdg_wm_base::XdgWmBase>,
        ddm: Option<wl_data_device_manager::WlDataDeviceManager>,
        prim_mgr:
            Option<zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1>,
        wlr_mgr: Option<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1>,
        ext_mgr: Option<ext_data_control_manager_v1::ExtDataControlManagerV1>,
        serials: Vec<u32>,
        ptr_serial: Option<u32>,
        syncs: usize,
        clip_offers: Vec<bool>,
        prim_offers: Vec<bool>,
        wlr_clip: Vec<bool>,
        wlr_prim: Vec<bool>,
        ext_clip: Vec<bool>,
        ext_prim: Vec<bool>,
        source_cancelled: usize,
        source_finished: usize,
        dnd_actions: Vec<wl_data_device_manager::DndAction>,
        dnd_enters: usize,
        dnd_drops: usize,
        dnd_leaves: usize,
        last_offer: Option<wl_data_offer::WlDataOffer>,
    }

    impl CDispatch<wl_registry::WlRegistry, ()> for SelProbe {
        fn event(
            s: &mut Self,
            reg: &wl_registry::WlRegistry,
            ev: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = ev
            {
                s.globals.push((name, interface.clone(), version));
                match interface.as_str() {
                    "wl_compositor" => s.comp = Some(reg.bind(name, version.min(6), qh, ())),
                    "wl_shm" => s.shm = Some(reg.bind(name, 1, qh, ())),
                    "wl_seat" => s.seat = Some(reg.bind(name, version.min(5), qh, ())),
                    "xdg_wm_base" => s.wm = Some(reg.bind(name, version.min(6), qh, ())),
                    "wl_data_device_manager" => {
                        s.ddm = Some(reg.bind(name, version.min(3), qh, ()))
                    }
                    "zwp_primary_selection_device_manager_v1" => {
                        s.prim_mgr = Some(reg.bind(name, version.min(1), qh, ()));
                    }
                    "zwlr_data_control_manager_v1" => {
                        s.wlr_mgr = Some(reg.bind(name, version.min(2), qh, ()));
                    }
                    "ext_data_control_manager_v1" => {
                        s.ext_mgr = Some(reg.bind(name, version.min(1), qh, ()));
                    }
                    _ => {}
                }
            }
        }
    }
    macro_rules! on_ev {
        ($iface:ty, |$s:ident, $ev:ident| $body:expr $(; $($extra:tt)*)?) => {
            impl CDispatch<$iface, ()> for SelProbe {
                fn event(
                    $s: &mut Self,
                    _: &$iface,
                    $ev: <$iface as wayland_client::Proxy>::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) { $body }
                $($($extra)*)?
            }
        };
    }
    on_ev!(wl_callback::WlCallback, |s, ev| {
        if matches!(ev, wl_callback::Event::Done { .. }) {
            s.syncs += 1;
        }
    });
    on_ev!(xdg_surface::XdgSurface, |s, ev| {
        if let xdg_surface::Event::Configure { serial } = ev {
            s.serials.push(serial);
        }
    });
    on_ev!(wl_pointer::WlPointer, |s, ev| {
        if let wl_pointer::Event::Button {
            serial,
            state: wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed),
            ..
        } = ev
        {
            s.ptr_serial = Some(serial);
        }
    });
    on_ev!(wl_data_device::WlDataDevice, |s, ev| match ev {
        wl_data_device::Event::Selection { id } => s.clip_offers.push(id.is_some()),
        wl_data_device::Event::Enter { id, .. } => { s.dnd_enters += 1; s.last_offer = id; }
        wl_data_device::Event::Drop => s.dnd_drops += 1,
        wl_data_device::Event::Leave => s.dnd_leaves += 1,
        _ => {}
    }; event_created_child!(Self, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]););
    on_ev!(wl_data_source::WlDataSource, |s, ev| match ev {
        wl_data_source::Event::Cancelled => s.source_cancelled += 1,
        wl_data_source::Event::DndFinished => s.source_finished += 1,
        wl_data_source::Event::Action {
            dnd_action: wayland_client::WEnum::Value(a),
        } => s.dnd_actions.push(a),
        _ => {}
    });
    on_ev!(zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, |s, ev| {
        if let zwp_primary_selection_device_v1::Event::Selection { id } = ev { s.prim_offers.push(id.is_some()); }
    }; event_created_child!(Self, zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, [
        zwp_primary_selection_device_v1::EVT_DATA_OFFER_OPCODE => (zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1, ()),
    ]););
    on_ev!(zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, |s, ev| match ev {
        zwlr_data_control_device_v1::Event::Selection { id } => s.wlr_clip.push(id.is_some()),
        zwlr_data_control_device_v1::Event::PrimarySelection { id } => s.wlr_prim.push(id.is_some()),
        _ => {}
    }; event_created_child!(Self, zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()),
    ]););
    on_ev!(ext_data_control_device_v1::ExtDataControlDeviceV1, |s, ev| match ev {
        ext_data_control_device_v1::Event::Selection { id } => s.ext_clip.push(id.is_some()),
        ext_data_control_device_v1::Event::PrimarySelection { id } => s.ext_prim.push(id.is_some()),
        _ => {}
    }; event_created_child!(Self, ext_data_control_device_v1::ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ext_data_control_offer_v1::ExtDataControlOfferV1, ()),
    ]););
    on_ev!(
        zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
        |s, ev| {
            if matches!(ev, zwp_primary_selection_source_v1::Event::Cancelled) {
                s.source_cancelled += 1;
            }
        }
    );
    delegate_noop!(SelProbe: ignore wl_compositor::WlCompositor);
    delegate_noop!(SelProbe: ignore wl_surface::WlSurface);
    delegate_noop!(SelProbe: ignore wl_shm::WlShm);
    delegate_noop!(SelProbe: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(SelProbe: ignore wl_buffer::WlBuffer);
    delegate_noop!(SelProbe: ignore wl_seat::WlSeat);
    delegate_noop!(SelProbe: ignore xdg_wm_base::XdgWmBase);
    delegate_noop!(SelProbe: ignore xdg_toplevel::XdgToplevel);
    delegate_noop!(SelProbe: ignore wl_data_device_manager::WlDataDeviceManager);
    delegate_noop!(SelProbe: ignore wl_data_offer::WlDataOffer);
    delegate_noop!(SelProbe: ignore zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1);
    delegate_noop!(SelProbe: ignore zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1);
    delegate_noop!(SelProbe: ignore zwlr_data_control_manager_v1::ZwlrDataControlManagerV1);
    delegate_noop!(SelProbe: ignore zwlr_data_control_offer_v1::ZwlrDataControlOfferV1);
    delegate_noop!(SelProbe: ignore zwlr_data_control_source_v1::ZwlrDataControlSourceV1);
    delegate_noop!(SelProbe: ignore ext_data_control_manager_v1::ExtDataControlManagerV1);
    delegate_noop!(SelProbe: ignore ext_data_control_offer_v1::ExtDataControlOfferV1);
    delegate_noop!(SelProbe: ignore ext_data_control_source_v1::ExtDataControlSourceV1);

    struct SelClient {
        conn: Connection,
        queue: EventQueue<SelProbe>,
        qh: QueueHandle<SelProbe>,
        probe: SelProbe,
        _socket: UnixStream,
    }

    impl SelClient {
        fn new(display: &mut Display<State>, state: &mut State) -> Result<Self, Box<dyn Error>> {
            let (srv, cli) = UnixStream::pair()?;
            let _socket = cli.try_clone()?;
            let _ = state.insert_peer(&mut display.handle(), srv)?;
            let conn = Connection::from_socket(cli)?;
            let queue = conn.new_event_queue();
            let qh = queue.handle();
            conn.display().get_registry(&qh, ());
            let mut c = Self {
                conn,
                queue,
                qh,
                probe: SelProbe::default(),
                _socket,
            };
            c.sync(display, state)?;
            c.sync(display, state)?;
            Ok(c)
        }
        fn sync(&mut self, display: &mut Display<State>, state: &mut State) -> TestResult {
            let before = self.probe.syncs;
            self.conn.display().sync(&self.qh, ());
            self.queue.flush()?;
            crate::display::step(display, state)?;
            self.queue.dispatch_pending(&mut self.probe)?;
            if let Some(guard) = self.queue.prepare_read() {
                guard.read()?;
            }
            self.queue.dispatch_pending(&mut self.probe)?;
            assert_eq!(self.probe.syncs, before + 1);
            Ok(())
        }
        fn map(
            &mut self,
            display: &mut Display<State>,
            state: &mut State,
        ) -> Result<MappedWin, Box<dyn Error>> {
            let file = std::fs::File::from(rustix::fs::memfd_create(
                c"qtile-sel",
                rustix::fs::MemfdFlags::CLOEXEC,
            )?);
            let bytes = [0x11u8, 0x22, 0x33, 0xff].repeat(300 * 300);
            file.set_len(bytes.len() as u64)?;
            std::os::unix::fs::FileExt::write_all_at(&file, &bytes, 0)?;
            let pool = self.probe.shm.as_ref().unwrap().create_pool(
                file.as_fd(),
                bytes.len() as i32,
                &self.qh,
                (),
            );
            let buf = pool.create_buffer(0, 300, 300, 1200, wl_shm::Format::Argb8888, &self.qh, ());
            let surf = self
                .probe
                .comp
                .as_ref()
                .unwrap()
                .create_surface(&self.qh, ());
            let xdg = self
                .probe
                .wm
                .as_ref()
                .unwrap()
                .get_xdg_surface(&surf, &self.qh, ());
            let top = xdg.get_toplevel(&self.qh, ());
            top.set_min_size(300, 300);
            top.set_max_size(300, 300);
            surf.commit();
            self.sync(display, state)?;
            xdg.ack_configure(*self.probe.serials.last().unwrap());
            surf.attach(Some(&buf), 0, 0);
            surf.commit();
            self.sync(display, state)?;
            Ok((surf, pool, buf, xdg, top))
        }
    }

    #[test]
    fn globals_focus_clear_lock_and_empty_cancelled_selection() -> TestResult {
        let size = OutputSize::new(800, 600).unwrap();
        let (mut display, mut state) = setup_with(Core::new(size), None);
        let mut a = SelClient::new(&mut display, &mut state)?;
        let mut b = SelClient::new(&mut display, &mut state)?;
        let mut obs = SelClient::new(&mut display, &mut state)?;
        // Hidden EvictGlobal must never appear to real clients.
        let count_iface = |name: &str| {
            a.probe
                .globals
                .iter()
                .filter(|(_, n, _)| n == name)
                .map(|(_, _, v)| *v)
                .collect::<Vec<_>>()
        };
        assert_eq!(count_iface("wl_data_device_manager"), [3]);
        assert_eq!(count_iface("zwp_primary_selection_device_manager_v1"), [1]);
        assert_eq!(count_iface("zwlr_data_control_manager_v1"), [2]);
        assert_eq!(count_iface("ext_data_control_manager_v1"), [1]);

        let seat_a = a.probe.seat.as_ref().unwrap();
        let dd_a = a
            .probe
            .ddm
            .as_ref()
            .unwrap()
            .get_data_device(seat_a, &a.qh, ());
        let pd_a = a
            .probe
            .prim_mgr
            .as_ref()
            .unwrap()
            .get_device(seat_a, &a.qh, ());
        let seat_b = b.probe.seat.as_ref().unwrap();
        let dd_b = b
            .probe
            .ddm
            .as_ref()
            .unwrap()
            .get_data_device(seat_b, &b.qh, ());
        let pd_b = b
            .probe
            .prim_mgr
            .as_ref()
            .unwrap()
            .get_device(seat_b, &b.qh, ());
        let _wlr = obs.probe.wlr_mgr.as_ref().unwrap().get_data_device(
            obs.probe.seat.as_ref().unwrap(),
            &obs.qh,
            (),
        );
        let _ext = obs.probe.ext_mgr.as_ref().unwrap().get_data_device(
            obs.probe.seat.as_ref().unwrap(),
            &obs.qh,
            (),
        );
        let _wa = a.map(&mut display, &mut state)?;
        let _wb = b.map(&mut display, &mut state)?;
        // Client a received initial None offers while briefly focused before b mapped.
        a.probe.clip_offers.clear();
        a.probe.prim_offers.clear();
        obs.sync(&mut display, &mut state)?;
        assert_eq!(obs.probe.wlr_clip, [false]);
        assert_eq!(obs.probe.ext_clip, [false]);

        // Set empty clipboard and primary offers from focused client b.
        let src_c = b.probe.ddm.as_ref().unwrap().create_data_source(&b.qh, ());
        let src_p = b.probe.prim_mgr.as_ref().unwrap().create_source(&b.qh, ());
        dd_b.set_selection(Some(&src_c), 1);
        pd_b.set_selection(Some(&src_p), 2);
        b.sync(&mut display, &mut state)?;
        obs.sync(&mut display, &mut state)?;
        assert_eq!(b.probe.clip_offers.last(), Some(&true));
        assert_eq!(b.probe.prim_offers.last(), Some(&true));
        assert_eq!(obs.probe.wlr_clip.last(), Some(&true));
        assert_eq!(obs.probe.ext_prim.last(), Some(&true));

        // Clearing focus drops both clipboard and primary focus so client a gets nothing on focus clear.
        xdg::apply(&mut state, &[Effect::Focus(None)]);
        b.sync(&mut display, &mut state)?;
        a.sync(&mut display, &mut state)?;
        // Unfocused client cannot replace selection; cancelling via None sends cancelled.
        let denied_c = a.probe.ddm.as_ref().unwrap().create_data_source(&a.qh, ());
        let denied_p = a.probe.prim_mgr.as_ref().unwrap().create_source(&a.qh, ());
        dd_a.set_selection(Some(&denied_c), 3);
        pd_a.set_selection(Some(&denied_p), 4);
        a.sync(&mut display, &mut state)?;
        assert_eq!(a.probe.clip_offers, Vec::<bool>::new());
        assert_eq!(a.probe.prim_offers, Vec::<bool>::new());

        // Locking session clears both selection focuses and blocks selection mutations.
        let _ = state.core.handle(Event::SessionLock(LockState::Locked));
        set_focus(
            &state.display,
            &state.seat.seat,
            &state.core,
            state.windows.visible_top_down().next().map(|w| w.surface),
        );
        a.sync(&mut display, &mut state)?;
        assert!(a.probe.clip_offers.is_empty() && a.probe.prim_offers.is_empty());
        let lock_src = b.probe.ddm.as_ref().unwrap().create_data_source(&b.qh, ());
        dd_b.set_selection(Some(&lock_src), 5);
        b.sync(&mut display, &mut state)?;
        assert_eq!(b.probe.source_cancelled, 0);

        // Unlock, clear selection explicitly -> original sources cancelled.
        let _ = state.core.handle(Event::SessionLock(LockState::Unlocked));
        let _ = state.core.handle(Event::Focus {
            window: WindowId(2),
            warp: false,
        });
        xdg::apply(&mut state, &[Effect::Focus(Some(WindowId(2)))]);
        dd_b.set_selection(None, 6);
        pd_b.set_selection(None, 7);
        b.sync(&mut display, &mut state)?;
        assert_eq!(b.probe.source_cancelled, 2);
        assert_eq!(b.probe.clip_offers.last(), Some(&false));
        assert_eq!(b.probe.prim_offers.last(), Some(&false));

        // Crashed lock also blocks selection focus.
        let _ = state.core.handle(Event::SessionLock(LockState::Crashed));
        set_focus(
            &state.display,
            &state.seat.seat,
            &state.core,
            state.windows.visible_top_down().next().map(|w| w.surface),
        );
        let crashed_src = a.probe.ddm.as_ref().unwrap().create_data_source(&a.qh, ());
        dd_a.set_selection(Some(&crashed_src), 8);
        a.sync(&mut display, &mut state)?;
        assert!(a.probe.clip_offers.is_empty());

        // Abrupt disconnect of data-control and primary devices drains cleanly with no stale ids.
        drop((_wlr, _ext, obs, pd_b, dd_b, b));
        a.sync(&mut display, &mut state)?;
        assert!(state.proto.selection.pending_evictions.is_empty());
        assert!(state.proto.selection.released.is_empty());
        Ok(())
    }

    #[test]
    fn primary_and_clipboard_sources_clear_independently() -> TestResult {
        let size = OutputSize::new(800, 600).unwrap();
        let (mut display, mut state) = setup_with(Core::new(size), None);
        let mut c = SelClient::new(&mut display, &mut state)?;
        let mut obs = SelClient::new(&mut display, &mut state)?;
        let seat_c = c.probe.seat.as_ref().unwrap();
        let dd_c = c
            .probe
            .ddm
            .as_ref()
            .unwrap()
            .get_data_device(seat_c, &c.qh, ());
        let pd_c = c
            .probe
            .prim_mgr
            .as_ref()
            .unwrap()
            .get_device(seat_c, &c.qh, ());
        let seat_o = obs.probe.seat.as_ref().unwrap();
        let _wlr = obs
            .probe
            .wlr_mgr
            .as_ref()
            .unwrap()
            .get_data_device(seat_o, &obs.qh, ());
        let _ext = obs
            .probe
            .ext_mgr
            .as_ref()
            .unwrap()
            .get_data_device(seat_o, &obs.qh, ());
        let _wc = c.map(&mut display, &mut state)?;
        obs.sync(&mut display, &mut state)?;

        // Destroy primary source: primary clears, clipboard remains active.
        let clip_a = c.probe.ddm.as_ref().unwrap().create_data_source(&c.qh, ());
        let prim_a = c.probe.prim_mgr.as_ref().unwrap().create_source(&c.qh, ());
        dd_c.set_selection(Some(&clip_a), 1);
        pd_c.set_selection(Some(&prim_a), 2);
        c.sync(&mut display, &mut state)?;
        obs.sync(&mut display, &mut state)?;
        assert!(state.proto.selection.clipboard_source.is_some());
        assert!(state.proto.selection.primary_source.is_some());
        assert_eq!(obs.probe.wlr_clip.last(), Some(&true));
        assert_eq!(obs.probe.wlr_prim.last(), Some(&true));

        prim_a.destroy();
        c.sync(&mut display, &mut state)?;
        obs.sync(&mut display, &mut state)?;
        assert!(state.proto.selection.primary_source.is_none());
        assert!(state.proto.selection.clipboard_source.is_some());
        assert_eq!(c.probe.prim_offers.last(), Some(&false));
        assert_eq!(obs.probe.wlr_prim.last(), Some(&false));
        assert_eq!(obs.probe.ext_prim.last(), Some(&false));
        assert_eq!(obs.probe.wlr_clip.last(), Some(&true));
        assert_eq!(obs.probe.ext_clip.last(), Some(&true));

        // Destroy clipboard source: clipboard clears, primary remains active.
        let prim_b = c.probe.prim_mgr.as_ref().unwrap().create_source(&c.qh, ());
        pd_c.set_selection(Some(&prim_b), 3);
        c.sync(&mut display, &mut state)?;
        obs.sync(&mut display, &mut state)?;
        clip_a.destroy();
        c.sync(&mut display, &mut state)?;
        obs.sync(&mut display, &mut state)?;
        assert!(state.proto.selection.clipboard_source.is_none());
        assert!(state.proto.selection.primary_source.is_some());
        assert_eq!(c.probe.clip_offers.last(), Some(&false));
        assert_eq!(obs.probe.wlr_clip.last(), Some(&false));
        assert_eq!(obs.probe.ext_clip.last(), Some(&false));
        assert_eq!(obs.probe.wlr_prim.last(), Some(&true));
        assert_eq!(obs.probe.ext_prim.last(), Some(&true));
        Ok(())
    }

    #[test]
    fn dnd_drop_outside_release_unmap_and_drag_icon_layer() -> TestResult {
        let size = OutputSize::new(800, 600).unwrap();
        let (mut display, mut state) = setup_with(Core::new(size), None);
        let mut src_c = SelClient::new(&mut display, &mut state)?;
        let _ptr = src_c
            .probe
            .seat
            .as_ref()
            .unwrap()
            .get_pointer(&src_c.qh, ());
        let dd = src_c.probe.ddm.as_ref().unwrap().get_data_device(
            src_c.probe.seat.as_ref().unwrap(),
            &src_c.qh,
            (),
        );
        let (surf, _pool, _buf, _xdg, _top) = src_c.map(&mut display, &mut state)?;
        xdg::apply(
            &mut state,
            &[Effect::Place(
                WindowId(1),
                Placement {
                    x: 0,
                    y: 0,
                    border: 0,
                    size: OutputSize::new(300, 300).unwrap(),
                },
            )],
        );
        let move_to = |st: &mut State, x: f64, y: f64| {
            let cur = st.seat.seat.get_pointer().unwrap().current_location();
            input::handle_event(
                st,
                InputEvent::<FakeBackend>::PointerMotion {
                    event: Rel(x - cur.x, y - cur.y),
                },
            );
        };
        let btn = |st: &mut State, down: bool| {
            input::handle_event(
                st,
                InputEvent::<FakeBackend>::PointerButton {
                    event: Btn(
                        272,
                        if down {
                            ButtonState::Pressed
                        } else {
                            ButtonState::Released
                        },
                    ),
                },
            );
        };

        // Case 1: validated DnD drop with icon renders on Layer::DragIcon above window.
        let icon = src_c
            .probe
            .comp
            .as_ref()
            .unwrap()
            .create_surface(&src_c.qh, ());
        let icon_file = std::fs::File::from(rustix::fs::memfd_create(
            c"qtile-icon",
            rustix::fs::MemfdFlags::CLOEXEC,
        )?);
        let icon_bytes = 0xff00_ff00_u32.to_le_bytes().repeat(16);
        icon_file.set_len(icon_bytes.len() as u64)?;
        std::os::unix::fs::FileExt::write_all_at(&icon_file, &icon_bytes, 0)?;
        let ipool = src_c.probe.shm.as_ref().unwrap().create_pool(
            icon_file.as_fd(),
            icon_bytes.len() as i32,
            &src_c.qh,
            (),
        );
        let ibuf = ipool.create_buffer(0, 4, 4, 16, wl_shm::Format::Argb8888, &src_c.qh, ());
        icon.attach(Some(&ibuf), 0, 0);
        icon.damage_buffer(0, 0, 4, 4);
        icon.commit();
        move_to(&mut state, 100.0, 100.0);
        btn(&mut state, true);
        src_c.sync(&mut display, &mut state)?;
        let s1 = src_c
            .probe
            .ddm
            .as_ref()
            .unwrap()
            .create_data_source(&src_c.qh, ());
        s1.offer("text/plain".into());
        s1.set_actions(wl_data_device_manager::DndAction::Copy);
        dd.start_drag(
            Some(&s1),
            &surf,
            Some(&icon),
            src_c.probe.ptr_serial.unwrap(),
        );
        src_c.sync(&mut display, &mut state)?;
        assert!(state.proto.selection.drag_icon(false).is_some());
        assert!(state.proto.selection.drag_icon(true).is_none());

        let mut renderer = PixmanRenderer::new()?;
        let mut fb = renderer.create_buffer(
            smithay::backend::allocator::Fourcc::Argb8888,
            (320, 320).into(),
        )?;
        let mut target = renderer.bind(&mut fb)?;
        let mut scene = Scene::new(OutputSize::new(320, 320).unwrap());
        let icon_srv = state.proto.selection.drag_icon(false).unwrap().clone();
        let _ = scene.render_with_drag_icon(
            &mut renderer,
            &mut target,
            0,
            &state.windows,
            Some((&icon_srv, (110.0, 110.0).into())),
            |_, _| true,
        )?;
        let px = renderer.copy_framebuffer(
            &target,
            Rectangle::new((111, 111).into(), (1, 1).into()),
            smithay::backend::allocator::Fourcc::Argb8888,
        )?;
        let bytes = renderer.map_texture(&px)?;
        assert_eq!(bytes, 0xff00_ff00_u32.to_le_bytes());

        // Pointer motion with an active unlocked drag icon marks the scene dirty.
        state.dirty = false;
        move_to(&mut state, 110.0, 110.0);
        assert!(state.dirty);
        src_c.sync(&mut display, &mut state)?;
        assert_eq!(src_c.probe.dnd_enters, 1);
        let offer = src_c.probe.last_offer.as_ref().unwrap().clone();
        offer.set_actions(
            wl_data_device_manager::DndAction::Copy,
            wl_data_device_manager::DndAction::Copy,
        );
        offer.accept(0, Some("text/plain".into()));
        src_c.sync(&mut display, &mut state)?;
        assert_eq!(
            src_c.probe.dnd_actions,
            [wl_data_device_manager::DndAction::Copy]
        );
        btn(&mut state, false);
        src_c.sync(&mut display, &mut state)?;
        assert_eq!(src_c.probe.dnd_drops, 1);
        offer.finish();
        src_c.sync(&mut display, &mut state)?;
        assert_eq!(src_c.probe.source_finished, 1);
        assert!(state.proto.selection.drag_icon(false).is_none());

        // Case 2: release outside start window cancels cleanly.
        btn(&mut state, true);
        src_c.sync(&mut display, &mut state)?;
        let s2 = src_c
            .probe
            .ddm
            .as_ref()
            .unwrap()
            .create_data_source(&src_c.qh, ());
        s2.offer("text/plain".into());
        dd.start_drag(Some(&s2), &surf, None, src_c.probe.ptr_serial.unwrap());
        src_c.sync(&mut display, &mut state)?;
        move_to(&mut state, 400.0, 400.0);
        btn(&mut state, false);
        src_c.sync(&mut display, &mut state)?;
        assert_eq!(src_c.probe.source_cancelled, 1);

        // Case 3: locking suppresses drag icon, stops dirty updates, and clears grab.
        move_to(&mut state, 100.0, 100.0);
        btn(&mut state, true);
        src_c.sync(&mut display, &mut state)?;
        let s_lock = src_c
            .probe
            .ddm
            .as_ref()
            .unwrap()
            .create_data_source(&src_c.qh, ());
        s_lock.offer("text/plain".into());
        dd.start_drag(
            Some(&s_lock),
            &surf,
            Some(&icon),
            src_c.probe.ptr_serial.unwrap(),
        );
        src_c.sync(&mut display, &mut state)?;
        assert!(state.proto.selection.drag_icon(false).is_some());
        let _ = state.core.handle(Event::SessionLock(LockState::Locked));
        assert!(
            state
                .proto
                .selection
                .drag_icon(state.core.is_locked())
                .is_none()
        );
        state.dirty = false;
        move_to(&mut state, 120.0, 120.0);
        assert!(!state.dirty);
        crate::seat::clear_dead_focus(&mut state);
        src_c.sync(&mut display, &mut state)?;
        assert!(state.proto.selection.drag_icon(false).is_none());
        let _ = state.core.handle(Event::SessionLock(LockState::Unlocked));
        let _ = state.core.handle(Event::Focus {
            window: WindowId(1),
            warp: false,
        });
        xdg::apply(&mut state, &[Effect::Focus(Some(WindowId(1)))]);
        src_c.sync(&mut display, &mut state)?;
        let cancelled_before_unmap = src_c.probe.source_cancelled;

        // Case 4: release after source window unmaps still ends the drag.
        move_to(&mut state, 100.0, 100.0);
        btn(&mut state, true);
        src_c.sync(&mut display, &mut state)?;
        let s3 = src_c
            .probe
            .ddm
            .as_ref()
            .unwrap()
            .create_data_source(&src_c.qh, ());
        s3.offer("text/plain".into());
        dd.start_drag(Some(&s3), &surf, None, src_c.probe.ptr_serial.unwrap());
        src_c.sync(&mut display, &mut state)?;
        surf.attach(None, 0, 0);
        surf.commit();
        src_c.sync(&mut display, &mut state)?;
        move_to(&mut state, 10.0, 10.0);
        btn(&mut state, false);
        src_c.sync(&mut display, &mut state)?;
        assert_eq!(src_c.probe.source_cancelled, cancelled_before_unmap + 1);
        Ok(())
    }
}
