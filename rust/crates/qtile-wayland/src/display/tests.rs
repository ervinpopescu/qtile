#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::{Peer, State, insert_peer, step};
use qtile_core::{Core, OutputSize};
use rustix::fs::{MemfdFlags, memfd_create};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, ExportMem, Frame, ImportMemWl, Offscreen, Renderer, pixman::PixmanRenderer,
            utils::with_renderer_surface_state,
        },
    },
    reexports::{
        wayland_protocols::{
            ext::session_lock::v1::client::{
                ext_session_lock_manager_v1 as lock_mgr, ext_session_lock_surface_v1 as lock_surf,
                ext_session_lock_v1 as lock,
            },
            wp::{
                alpha_modifier::v1::client::{
                    wp_alpha_modifier_surface_v1 as alpha_surf, wp_alpha_modifier_v1 as alpha_mgr,
                },
                fractional_scale::v1::client::{
                    wp_fractional_scale_manager_v1 as fs_mgr, wp_fractional_scale_v1 as fs,
                },
                presentation_time::client::{
                    wp_presentation as pres, wp_presentation_feedback as fb,
                },
                single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1 as spb_mgr,
                viewporter::client::{wp_viewport, wp_viewporter},
            },
            xdg::shell::client::{
                xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
            },
        },
        wayland_protocols_wlr::{
            layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1},
            output_management::v1::client::{
                zwlr_output_configuration_head_v1 as om_cfg_head,
                zwlr_output_configuration_v1 as om_cfg, zwlr_output_head_v1 as om_head,
                zwlr_output_manager_v1 as om_mgr, zwlr_output_mode_v1 as om_mode,
            },
        },
        wayland_server::{
            Client, Display, Resource,
            protocol::{
                wl_buffer::WlBuffer as ServerBuffer,
                wl_data_device::WlDataDevice as ServerDataDevice,
                wl_data_source::WlDataSource as ServerDataSource, wl_seat::WlSeat as ServerSeat,
                wl_surface::WlSurface as ServerSurface,
            },
        },
    },
    utils::{Rectangle, SERIAL_COUNTER, Transform},
};
use std::{
    any::Any,
    collections::{HashMap, HashSet},
    error::Error,
    fs::File,
    io::{self, Write},
    os::{
        fd::AsFd,
        unix::{fs::FileExt, net::UnixStream},
    },
    sync::{Arc, Mutex, Weak},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::WaylandError,
    delegate_noop, event_created_child,
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager,
        wl_data_offer, wl_data_source, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface, wl_touch,
    },
};

#[derive(Clone, Default)]
pub(crate) struct Log(Arc<Mutex<Vec<u8>>>);

impl Log {
    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

type XdgOutInfo = (Option<String>, Option<(i32, i32)>, Option<(i32, i32)>);
type ZxdgOutputMgr = smithay::reexports::wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
type ZxdgOutput =
    smithay::reexports::wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::ZxdgOutputV1;

impl Probe {
    pub(crate) fn global_version(&self, name: &str) -> Option<u32> {
        self.globals.get(name).copied()
    }
}

#[derive(Default)]
pub(crate) struct Probe {
    globals: HashMap<String, u32>,
    all_globals: Vec<(u32, String, u32)>,
    removed: Vec<u32>,
    pub(crate) compositor: Option<wl_compositor::WlCompositor>,
    pub(crate) subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    pub(crate) shm: Option<wl_shm::WlShm>,
    pub(crate) seat: Option<wl_seat::WlSeat>,
    pub(crate) ddm: Option<wl_data_device_manager::WlDataDeviceManager>,
    pub(crate) wm_base: Option<xdg_wm_base::XdgWmBase>,
    pub(crate) pres: Option<pres::WpPresentation>,
    pub(crate) vp: Option<wp_viewporter::WpViewporter>,
    pub(crate) frac: Option<fs_mgr::WpFractionalScaleManagerV1>,
    pub(crate) spb: Option<spb_mgr::WpSinglePixelBufferManagerV1>,
    pub(crate) alpha: Option<alpha_mgr::WpAlphaModifierV1>,
    pub(crate) layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    pub(crate) layer_serials: Vec<u32>,
    pub(crate) lock_mgr: Option<lock_mgr::ExtSessionLockManagerV1>,
    pub(crate) lock_serials: Vec<u32>,
    pub(crate) out_mgr: Option<om_mgr::ZwlrOutputManagerV1>,
    pub(crate) out_heads: Vec<om_head::ZwlrOutputHeadV1>,
    pub(crate) out_serial: Option<u32>,
    pub(crate) clock_id: Option<u32>,
    pub(crate) frac_scales: Vec<u32>,
    pub(crate) fb_events: Vec<&'static str>,
    xdg_out_mgr: Option<ZxdgOutputMgr>,
    pub(crate) wl_outputs: Vec<(u32, wayland_client::protocol::wl_output::WlOutput)>,
    xdg_outputs: HashMap<u32, XdgOutInfo>,
    pub(crate) surface_events: Vec<String>,
    formats: HashSet<wl_shm::Format>,
    seat_name: Option<String>,
    pub(crate) caps: Option<wl_seat::Capability>,
    pub(crate) pointer_events: Vec<&'static str>,
    pub(crate) touch_events: Vec<&'static str>,
    keymap: Option<(wl_keyboard::KeymapFormat, u32, bool)>,
    repeat: Option<(i32, i32)>,
    pub(crate) released: Vec<u32>,
    pub(crate) frames: Vec<u32>,
    pub(crate) selections: Vec<bool>,
    pub(crate) serials: Vec<u32>,
    pub(crate) trace: Vec<String>,
    pub(crate) keys: Vec<(u32, bool)>,
    pub(crate) modifiers: Vec<(u32, u32, u32, u32)>,
    pub(crate) enter_keys: Vec<Vec<u32>>,
    pub(crate) popup_done: usize,
    syncs: usize,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Probe {
    fn event(
        state: &mut Self,
        reg: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                state.globals.insert(interface.clone(), version);
                state.all_globals.push((name, interface.clone(), version));
                match interface.as_str() {
                    "wl_compositor" => {
                        state.compositor = Some(reg.bind(name, version.min(6), qh, ()));
                    }
                    "wl_subcompositor" => state.subcompositor = Some(reg.bind(name, 1, qh, ())),
                    "wl_shm" => state.shm = Some(reg.bind(name, 1, qh, ())),
                    "wl_seat" => state.seat = Some(reg.bind(name, 5, qh, ())),
                    "wl_data_device_manager" => state.ddm = Some(reg.bind(name, 3, qh, ())),
                    "xdg_wm_base" => state.wm_base = Some(reg.bind(name, version.min(6), qh, ())),
                    "wp_presentation" => state.pres = Some(reg.bind(name, version.min(2), qh, ())),
                    "wp_viewporter" => state.vp = Some(reg.bind(name, 1, qh, ())),
                    "wp_fractional_scale_manager_v1" => {
                        state.frac = Some(reg.bind(name, 1, qh, ()));
                    }
                    "wp_single_pixel_buffer_manager_v1" => {
                        state.spb = Some(reg.bind(name, 1, qh, ()));
                    }
                    "wp_alpha_modifier_v1" => state.alpha = Some(reg.bind(name, 1, qh, ())),
                    "zwlr_layer_shell_v1" => {
                        state.layer_shell = Some(reg.bind(name, version.min(4), qh, ()));
                    }
                    "ext_session_lock_manager_v1" => {
                        state.lock_mgr = Some(reg.bind(name, 1, qh, ()));
                    }
                    "zwlr_output_manager_v1" => {
                        state.out_mgr = Some(reg.bind(name, version.min(4), qh, ()));
                    }
                    "zxdg_output_manager_v1" => {
                        state.xdg_out_mgr = Some(reg.bind(name, version.min(3), qh, ()));
                    }
                    "wl_output" => {
                        let out = reg.bind(name, version.min(4), qh, name);
                        state.wl_outputs.push((name, out));
                    }
                    _ => {}
                }
            }
            wl_registry::Event::GlobalRemove { name } => state.removed.push(name),
            _ => {}
        }
    }
}

macro_rules! on_event {
    ($iface:ty, $data:ty, |$s:ident, $ev:ident, $d:ident| $body:expr $(; $($extra:tt)*)?) => {
        impl Dispatch<$iface, $data> for Probe {
            fn event(
                $s: &mut Self,
                _: &$iface,
                $ev: <$iface as Proxy>::Event,
                $d: &$data,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                $body
            }
            $($($extra)*)?
        }
    };
}

on_event!(wl_shm::WlShm, (), |s, ev, _d| {
    if let wl_shm::Event::Format {
        format: WEnum::Value(fmt),
    } = ev
    {
        s.formats.insert(fmt);
    }
});
on_event!(wl_buffer::WlBuffer, u32, |s, ev, id| {
    if matches!(ev, wl_buffer::Event::Release) {
        s.released.push(*id);
    }
});
on_event!(wl_seat::WlSeat, (), |s, ev, _d| match ev {
    wl_seat::Event::Name { name } => s.seat_name = Some(name),
    wl_seat::Event::Capabilities {
        capabilities: WEnum::Value(caps),
    } => s.caps = Some(caps),
    _ => {}
});
on_event!(wl_pointer::WlPointer, (), |s, ev, _d| {
    s.pointer_events.push(match ev {
        wl_pointer::Event::Enter { .. } => "enter",
        wl_pointer::Event::Leave { .. } => "leave",
        wl_pointer::Event::Motion { .. } => "motion",
        wl_pointer::Event::Button { .. } => "button",
        wl_pointer::Event::Axis { .. } => "axis",
        wl_pointer::Event::Frame => "frame",
        _ => "other",
    });
});
on_event!(wl_touch::WlTouch, (), |s, ev, _d| {
    s.touch_events.push(match ev {
        wl_touch::Event::Down { .. } => "down",
        wl_touch::Event::Motion { .. } => "motion",
        wl_touch::Event::Up { .. } => "up",
        wl_touch::Event::Frame => "frame",
        wl_touch::Event::Cancel => "cancel",
        _ => "other",
    });
});
on_event!(wl_keyboard::WlKeyboard, (), |s, ev, _d| match ev {
    wl_keyboard::Event::Keymap {
        format: WEnum::Value(fmt),
        fd,
        size,
    } => {
        let mut head = [0u8; 10];
        let ok = File::from(fd).read_exact_at(&mut head, 0).is_ok() && &head == b"xkb_keymap";
        s.keymap = Some((fmt, size, ok));
    }
    wl_keyboard::Event::RepeatInfo { rate, delay } => s.repeat = Some((rate, delay)),
    wl_keyboard::Event::Enter { keys, .. } => {
        let mut codes: Vec<u32> = keys
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| u32::from_ne_bytes(b))
            .collect();
        codes.sort_unstable();
        s.enter_keys.push(codes);
        s.trace.push("enter".into());
    }
    wl_keyboard::Event::Leave { .. } => s.trace.push("leave".into()),
    wl_keyboard::Event::Key {
        key,
        state: WEnum::Value(state),
        ..
    } => s.keys.push((key, state == wl_keyboard::KeyState::Pressed)),
    wl_keyboard::Event::Modifiers {
        mods_depressed,
        mods_latched,
        mods_locked,
        group,
        ..
    } => s
        .modifiers
        .push((mods_depressed, mods_latched, mods_locked, group)),
    _ => {}
});
on_event!(wl_callback::WlCallback, (), |s, ev, _d| {
    if matches!(ev, wl_callback::Event::Done { .. }) {
        s.syncs += 1;
    }
});
on_event!(wl_callback::WlCallback, u32, |s, ev, id| {
    if matches!(ev, wl_callback::Event::Done { .. }) {
        s.frames.push(*id);
    }
});
on_event!(wl_data_device::WlDataDevice, (), |s, ev, _d| {
    if let wl_data_device::Event::Selection { id } = ev {
        s.selections.push(id.is_some());
    }
}; event_created_child!(Self, wl_data_device::WlDataDevice, [
    wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
]););

on_event!(xdg_toplevel::XdgToplevel, (), |s, ev, _d| {
    if let xdg_toplevel::Event::Configure {
        width,
        height,
        states,
    } = ev
    {
        let activated = u32::from(xdg_toplevel::State::Activated);
        let active = states
            .as_chunks::<4>()
            .0
            .iter()
            .any(|&b| u32::from_ne_bytes(b) == activated);
        s.trace.push(format!("top:{width}x{height}:{active}"));
    }
});
on_event!(xdg_surface::XdgSurface, (), |s, ev, _d| {
    if let xdg_surface::Event::Configure { serial } = ev {
        s.serials.push(serial);
        s.trace.push("cfg".into());
    }
});
on_event!(xdg_popup::XdgPopup, (), |s, ev, _d| {
    if matches!(ev, xdg_popup::Event::PopupDone) {
        s.popup_done += 1;
    }
});

impl Dispatch<wayland_client::protocol::wl_output::WlOutput, u32> for Probe {
    fn event(
        _: &mut Self,
        _: &wayland_client::protocol::wl_output::WlOutput,
        _: wayland_client::protocol::wl_output::Event,
        _: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZxdgOutput, u32> for Probe {
    fn event(
        state: &mut Self,
        _: &ZxdgOutput,
        event: smithay::reexports::wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::Event,
        key: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use smithay::reexports::wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::Event;
        let entry = state.xdg_outputs.entry(*key).or_default();
        match event {
            Event::Name { name } => entry.0 = Some(name),
            Event::LogicalPosition { x, y } => entry.1 = Some((x, y)),
            Event::LogicalSize { width, height } => entry.2 = Some((width, height)),
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for Probe {
    fn event(
        state: &mut Self,
        _: &wl_surface::WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let out_id = |s: &Self, out: &wayland_client::protocol::wl_output::WlOutput| {
            s.wl_outputs
                .iter()
                .find(|(_, o)| o == out)
                .map_or(0, |(n, _)| *n)
        };
        match event {
            wl_surface::Event::Enter { output } => {
                let id = out_id(state, &output);
                state.surface_events.push(format!("enter:{id}"));
            }
            wl_surface::Event::Leave { output } => {
                let id = out_id(state, &output);
                state.surface_events.push(format!("leave:{id}"));
            }
            wl_surface::Event::PreferredBufferScale { factor } => {
                state.surface_events.push(format!("scale:{factor}"));
            }
            wl_surface::Event::PreferredBufferTransform { transform } => {
                state.surface_events.push(format!("tf:{transform:?}"));
            }
            _ => {}
        }
    }
}

on_event!(pres::WpPresentation, (), |s, ev, _d| {
    if let pres::Event::ClockId { clk_id } = ev {
        s.clock_id = Some(clk_id);
    }
});
on_event!(fb::WpPresentationFeedback, (), |s, ev, _d| {
    s.fb_events.push(match ev {
        fb::Event::SyncOutput { .. } => "sync",
        fb::Event::Presented { .. } => "presented",
        fb::Event::Discarded => "discarded",
        _ => "other",
    });
});
on_event!(
    zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    (),
    |s, ev, _d| {
        if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = ev {
            s.layer_serials.push(serial);
        }
    }
);
on_event!(fs::WpFractionalScaleV1, (), |s, ev, _d| {
    if let fs::Event::PreferredScale { scale } = ev {
        s.frac_scales.push(scale);
    }
});
on_event!(lock_surf::ExtSessionLockSurfaceV1, (), |s, ev, _d| {
    if let lock_surf::Event::Configure { serial, .. } = ev {
        s.lock_serials.push(serial);
    }
});
on_event!(om_mgr::ZwlrOutputManagerV1, (), |s, ev, _d| {
    match ev {
        om_mgr::Event::Head { head } => s.out_heads.push(head),
        om_mgr::Event::Done { serial } => s.out_serial = Some(serial),
        _ => {}
    }
}; event_created_child!(Self, om_mgr::ZwlrOutputManagerV1, [
    om_mgr::EVT_HEAD_OPCODE => (om_head::ZwlrOutputHeadV1, ()),
]););
on_event!(om_head::ZwlrOutputHeadV1, (), |_s, _ev, _d| {};
    event_created_child!(Self, om_head::ZwlrOutputHeadV1, [
        om_head::EVT_MODE_OPCODE => (om_mode::ZwlrOutputModeV1, ()),
    ]);
);
delegate_noop!(Probe: ignore wl_compositor::WlCompositor);
delegate_noop!(Probe: ignore lock_mgr::ExtSessionLockManagerV1);
delegate_noop!(Probe: ignore lock::ExtSessionLockV1);
delegate_noop!(Probe: ignore om_mode::ZwlrOutputModeV1);
delegate_noop!(Probe: ignore om_cfg::ZwlrOutputConfigurationV1);
delegate_noop!(Probe: ignore om_cfg_head::ZwlrOutputConfigurationHeadV1);
delegate_noop!(Probe: ignore wp_viewporter::WpViewporter);
delegate_noop!(Probe: ignore wp_viewport::WpViewport);
delegate_noop!(Probe: ignore fs_mgr::WpFractionalScaleManagerV1);
delegate_noop!(Probe: ignore spb_mgr::WpSinglePixelBufferManagerV1);
delegate_noop!(Probe: ignore alpha_mgr::WpAlphaModifierV1);
delegate_noop!(Probe: ignore alpha_surf::WpAlphaModifierSurfaceV1);
delegate_noop!(Probe: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(Probe: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(Probe: ignore wl_subsurface::WlSubsurface);
delegate_noop!(Probe: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Probe: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(Probe: ignore wl_data_source::WlDataSource);
delegate_noop!(Probe: ignore wl_data_offer::WlDataOffer);
delegate_noop!(Probe: ignore xdg_wm_base::XdgWmBase);
delegate_noop!(Probe: ignore xdg_positioner::XdgPositioner);
delegate_noop!(Probe: ignore ZxdgOutputMgr);

pub(crate) struct TestClient<D> {
    sock: UnixStream,
    pub(crate) conn: Connection,
    pub(crate) queue: EventQueue<D>,
    pub(crate) qh: QueueHandle<D>,
    pub(crate) data: D,
}

impl<
    D: 'static
        + wayland_client::Dispatch<wl_registry::WlRegistry, ()>
        + wayland_client::Dispatch<wl_callback::WlCallback, ()>,
> TestClient<D>
{
    pub(crate) fn connect_with(
        display: &mut Display<State>,
        state: &mut State,
        data: D,
    ) -> Result<Self, Box<dyn Error>> {
        let (srv, cli) = UnixStream::pair()?;
        let sock = cli.try_clone()?;
        state.insert_peer(&mut display.handle(), srv)?;
        let conn = Connection::from_socket(cli)?;
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut c = Self {
            sock,
            conn,
            queue,
            qh,
            data,
        };
        c.try_sync(display, state)?;
        c.try_sync(display, state)?;
        Ok(c)
    }

    pub(crate) fn try_sync(
        &mut self,
        display: &mut Display<State>,
        state: &mut State,
    ) -> Result<(), WaylandError> {
        self.conn.display().sync(&self.qh, ());
        self.queue.flush()?;
        let _ = step(display, state);
        let _ = self.queue.dispatch_pending(&mut self.data);
        if let Some(guard) = self.queue.prepare_read() {
            guard.read()?;
        }
        let _ = self.queue.dispatch_pending(&mut self.data);
        Ok(())
    }
}

impl<D> Drop for TestClient<D> {
    fn drop(&mut self) {
        let _ = self.sock.shutdown(std::net::Shutdown::Both);
    }
}

pub(crate) struct Harness {
    client: Client,
    pub(crate) peer: Weak<Peer>,
    conn: Connection,
    socket: UnixStream,
    pub(crate) queue: EventQueue<Probe>,
    pub(crate) qh: QueueHandle<Probe>,
    pub(crate) probe: Probe,
}

impl Drop for Harness {
    fn drop(&mut self) {
        // Signal EOF immediately even if a parallel test thread is between fork()
        // and execve() holding a CLOEXEC copy of the client socket.
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }
}

impl Harness {
    pub(crate) fn connect(
        display: &mut Display<State>,
        state: &mut State,
    ) -> Result<Self, Box<dyn Error>> {
        let (server_fd, client_fd) = UnixStream::pair()?;
        let socket = client_fd.try_clone()?;
        let peer = Arc::new(Peer::new(&state.dead_clients));
        let weak = Arc::downgrade(&peer);
        let client = display.handle().insert_client(server_fd, peer)?;
        let conn = Connection::from_socket(client_fd)?;
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut h = Self {
            client,
            peer: weak,
            conn,
            socket,
            queue,
            qh,
            probe: Probe::default(),
        };
        h.sync(display, state)?;
        h.sync(display, state)?;
        Ok(h)
    }

    pub(crate) fn sync(
        &mut self,
        display: &mut Display<State>,
        state: &mut State,
    ) -> Result<(), WaylandError> {
        let before = self.probe.syncs;
        self.conn.display().sync(&self.qh, ());
        self.queue.flush()?;
        step(display, state).map_err(WaylandError::Io)?;
        self.queue
            .dispatch_pending(&mut self.probe)
            .map_err(|e| match e {
                wayland_client::DispatchError::Backend(err) => err,
                other => WaylandError::Io(io::Error::other(other)),
            })?;
        if let Some(guard) = self.queue.prepare_read() {
            guard.read()?;
        }
        self.queue
            .dispatch_pending(&mut self.probe)
            .map_err(|e| match e {
                wayland_client::DispatchError::Backend(err) => err,
                other => WaylandError::Io(io::Error::other(other)),
            })?;
        assert_eq!(self.probe.syncs, before + 1);
        Ok(())
    }

    pub(crate) fn pool(&self, size: i32) -> wl_shm_pool::WlShmPool {
        self.pool_with(&vec![0; usize::try_from(size).unwrap()])
    }

    pub(crate) fn pool_with(&self, bytes: &[u8]) -> wl_shm_pool::WlShmPool {
        let file = File::from(memfd_create(c"qtile-test-shm", MemfdFlags::CLOEXEC).unwrap());
        file.set_len(u64::try_from(bytes.len()).unwrap()).unwrap();
        file.write_all_at(bytes, 0).unwrap();
        let size = i32::try_from(bytes.len()).unwrap();
        self.probe
            .shm
            .as_ref()
            .unwrap()
            .create_pool(file.as_fd(), size, &self.qh, ())
    }

    fn applied_pixel(&self, display: &Display<State>, surf: &wl_surface::WlSurface) -> Option<u32> {
        let srv = self
            .client
            .object_from_protocol_id::<ServerSurface>(&display.handle(), surf.id().protocol_id())
            .unwrap();
        let buf = with_renderer_surface_state(&srv, |s| s.buffer().cloned())??;
        let mut renderer = PixmanRenderer::new().unwrap();
        let tex = renderer.import_shm_buffer(&buf, None, &[]).unwrap();
        let format = Fourcc::Argb8888;
        let mut image = renderer.create_buffer(format, (1, 1).into()).unwrap();
        let mut target = renderer.bind(&mut image).unwrap();
        let rect = Rectangle::from_size((1, 1).into());
        let mut frame = renderer
            .render(&mut target, (1, 1).into(), Transform::Normal)
            .unwrap();
        frame.clear([0.0, 0.0, 0.0, 0.0].into(), &[rect]).unwrap();
        frame
            .render_texture_at(
                &tex,
                (0, 0).into(),
                1,
                1.0,
                Transform::Normal,
                &[rect],
                &[],
                1.0,
            )
            .unwrap();
        let _sync = frame.finish().unwrap();
        let mapping = renderer
            .copy_framebuffer(&target, Rectangle::from_size((1, 1).into()), format)
            .unwrap();
        let bytes = renderer.map_texture(&mapping).unwrap();
        Some(u32::from_ne_bytes(bytes.try_into().unwrap()))
    }

    pub(crate) fn server_surface(
        &self,
        display: &Display<State>,
        surf: &wl_surface::WlSurface,
    ) -> ServerSurface {
        self.client
            .object_from_protocol_id::<ServerSurface>(&display.handle(), surf.id().protocol_id())
            .unwrap()
    }

    fn focus(&self, display: &Display<State>, state: &mut State, surf: &wl_surface::WlSurface) {
        let srv = self.server_surface(display, surf);
        let kb = state.seat.seat.get_keyboard().unwrap();
        kb.set_focus(
            state,
            Some(crate::input::FocusTarget::Wayland(srv)),
            SERIAL_COUNTER.next_serial(),
        );
    }

    pub(crate) fn object_weak<R: Resource + 'static>(
        &self,
        display: &Display<State>,
        proxy: &impl Proxy,
    ) -> Weak<dyn Any + Send + Sync> {
        let srv = self
            .client
            .object_from_protocol_id::<R>(&display.handle(), proxy.id().protocol_id())
            .unwrap();
        Arc::downgrade(srv.object_data().unwrap())
    }
}

pub(crate) fn setup_with(core: Core, log: Option<Box<dyn Write>>) -> (Display<State>, State) {
    let display = Display::<State>::new().unwrap();
    let size = OutputSize::new(800, 600).unwrap();
    let state = State::new(&display.handle(), "qtile-1".into(), size, core, log).unwrap();
    (display, state)
}

fn setup() -> (Display<State>, State) {
    setup_with(Core::new(OutputSize::new(800, 600).unwrap()), None)
}

#[test]
fn globals_formats_keymap_and_subsurface() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state) = setup();
    let mut a = Harness::connect(&mut display, &mut state)?;
    for (iface, min) in [
        ("wl_compositor", 4),
        ("wl_subcompositor", 1),
        ("wl_shm", 1),
        ("wl_seat", 5),
        ("wl_output", 2),
        ("wl_data_device_manager", 3),
        ("xdg_wm_base", 2),
    ] {
        assert!(
            a.probe.globals.get(iface).is_some_and(|&v| v >= min),
            "{iface}"
        );
    }
    let expected = HashSet::from([
        wl_shm::Format::Argb8888,
        wl_shm::Format::Xrgb8888,
        wl_shm::Format::Abgr8888,
        wl_shm::Format::Xbgr8888,
    ]);
    assert_eq!(a.probe.formats, expected);
    assert_eq!(a.probe.seat_name.as_deref(), Some("seat0"));
    assert_eq!(
        a.probe.caps,
        Some(wl_seat::Capability::Pointer | wl_seat::Capability::Keyboard)
    );

    let _kb = a.probe.seat.as_ref().unwrap().get_keyboard(&a.qh, ());
    let comp = a.probe.compositor.as_ref().unwrap();
    let parent = comp.create_surface(&a.qh, ());
    let child = comp.create_surface(&a.qh, ());
    let _sub = a
        .probe
        .subcompositor
        .as_ref()
        .unwrap()
        .get_subsurface(&child, &parent, &a.qh, ());
    child.commit();
    parent.commit();
    a.sync(&mut display, &mut state)?;
    assert!(matches!(a.probe.keymap, Some((wl_keyboard::KeymapFormat::XkbV1, n, true)) if n > 0));
    assert_eq!(a.probe.repeat, Some((25, 600)));
    Ok(())
}

#[test]
fn shm_buffers_release_on_replace_detach_and_destroy() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state) = setup();
    let mut a = Harness::connect(&mut display, &mut state)?;
    let pool = a.pool(64);
    let buf = |id| pool.create_buffer(0, 2, 2, 8, wl_shm::Format::Argb8888, &a.qh, id);
    let [b1, b2, b3, b4, b5, b6, b7, b8] = [1, 2, 3, 4, 5, 6, 7, 8].map(buf);
    let surf = a
        .probe
        .compositor
        .as_ref()
        .unwrap()
        .create_surface(&a.qh, ());
    let steps: [(Option<&wl_buffer::WlBuffer>, &[u32]); 4] = [
        (Some(&b1), &[]),
        (Some(&b2), &[1]),
        (None, &[1, 2]),
        (Some(&b3), &[1, 2]),
    ];
    for (next, want) in steps {
        surf.attach(next, 0, 0);
        surf.commit();
        a.sync(&mut display, &mut state)?;
        assert_eq!(a.probe.released, want);
    }
    surf.destroy();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.released, [1, 2, 3]);

    // Sync subsurface destroyed before parent commit must release cached buffers once.
    let comp = a.probe.compositor.as_ref().unwrap().clone();
    let subcomp = a.probe.subcompositor.as_ref().unwrap().clone();
    let parent = comp.create_surface(&a.qh, ());
    let child = comp.create_surface(&a.qh, ());
    let sub = subcomp.get_subsurface(&child, &parent, &a.qh, ());
    for b in [&b4, &b5, &b4] {
        child.attach(Some(b), 0, 0);
        child.commit();
    }
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.released, [1, 2, 3]);
    child.destroy();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.released, [1, 2, 3, 4, 5]);
    sub.destroy();
    parent.commit();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.released, [1, 2, 3, 4, 5]);

    // Re-committing an already-applied buffer on a sync subsurface must not double-release.
    let child2 = comp.create_surface(&a.qh, ());
    let sub2 = subcomp.get_subsurface(&child2, &parent, &a.qh, ());
    child2.attach(Some(&b6), 0, 0);
    child2.commit();
    parent.commit();
    a.sync(&mut display, &mut state)?;
    child2.attach(Some(&b6), 0, 0);
    child2.commit();
    sub2.destroy();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.released, [1, 2, 3, 4, 5]);
    child2.destroy();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.released, [1, 2, 3, 4, 5, 6]);

    // Destroying only wl_subsurface must discard and release cached buffers once,
    // even if the live child is later re-attached, committed, and destroyed.
    let child3 = comp.create_surface(&a.qh, ());
    let sub3 = subcomp.get_subsurface(&child3, &parent, &a.qh, ());
    for b in [&b7, &b8] {
        child3.attach(Some(b), 0, 0);
        child3.commit();
    }
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.released, [1, 2, 3, 4, 5, 6]);
    sub3.destroy();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.released, [1, 2, 3, 4, 5, 6, 7, 8]);
    let sub3_re = subcomp.get_subsurface(&child3, &parent, &a.qh, ());
    parent.commit();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.released, [1, 2, 3, 4, 5, 6, 7, 8]);
    sub3_re.destroy();
    child3.destroy();
    parent.destroy();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.released, [1, 2, 3, 4, 5, 6, 7, 8]);

    for b in [b1, b2, b3, b4, b5, b6, b7, b8] {
        b.destroy();
    }
    pool.destroy();
    a.sync(&mut display, &mut state)?;
    Ok(())
}

#[test]
fn sync_subsurface_keeps_destroyed_committed_buffer() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state) = setup();
    let mut a = Harness::connect(&mut display, &mut state)?;
    let comp = a.probe.compositor.as_ref().unwrap().clone();
    let subcomp = a.probe.subcompositor.as_ref().unwrap().clone();
    let parent = comp.create_surface(&a.qh, ());
    let child = comp.create_surface(&a.qh, ());
    let sub = subcomp.get_subsurface(&child, &parent, &a.qh, ());

    let pool1 = a.pool_with(&0xff123456_u32.to_ne_bytes());
    let b1 = pool1.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, &a.qh, 1);
    child.attach(Some(&b1), 0, 0);
    child.commit();
    a.sync(&mut display, &mut state)?;
    let b1_weak = a.object_weak::<ServerBuffer>(&display, &b1);

    // Destroy the committed wl_buffer and its pool before the parent commits.
    b1.destroy();
    pool1.destroy();
    a.sync(&mut display, &mut state)?;
    let pool2 = a.pool_with(&0xff654321_u32.to_ne_bytes());
    let b2 = pool2.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, &a.qh, 2);

    parent.commit();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.applied_pixel(&display, &child), Some(0xff123456));
    assert!(a.probe.released.is_empty());

    // Explicit null attach still clears the surface and frees the destroyed buffer.
    child.attach(None, 0, 0);
    child.commit();
    parent.commit();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.applied_pixel(&display, &child), None);
    assert_eq!(b1_weak.strong_count(), 0);
    assert!(a.probe.released.is_empty());

    // Role-only teardown drops a destroyed cached buffer without releasing or leaking.
    let b3 = pool2.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, &a.qh, 3);
    child.attach(Some(&b3), 0, 0);
    child.commit();
    a.sync(&mut display, &mut state)?;
    let b3_weak = a.object_weak::<ServerBuffer>(&display, &b3);
    b3.destroy();
    a.sync(&mut display, &mut state)?;
    sub.destroy();
    a.sync(&mut display, &mut state)?;
    assert_eq!(b3_weak.strong_count(), 0);
    assert!(a.probe.released.is_empty());

    let sub_re = subcomp.get_subsurface(&child, &parent, &a.qh, ());
    child.attach(Some(&b2), 0, 0);
    child.commit();
    parent.commit();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.applied_pixel(&display, &child), Some(0xff654321));
    sub_re.destroy();
    child.destroy();
    parent.destroy();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.released, [2]);
    b2.destroy();
    pool2.destroy();
    a.sync(&mut display, &mut state)?;
    Ok(())
}

#[test]
fn sync_subsurface_defers_uncommitted_attach_across_parent_commit() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state) = setup();
    let mut a = Harness::connect(&mut display, &mut state)?;
    let comp = a.probe.compositor.as_ref().unwrap().clone();
    let subcomp = a.probe.subcompositor.as_ref().unwrap().clone();
    let parent = comp.create_surface(&a.qh, ());
    let child = comp.create_surface(&a.qh, ());
    let sub = subcomp.get_subsurface(&child, &parent, &a.qh, ());

    let mut pixels = Vec::new();
    pixels.extend_from_slice(&0xff112233_u32.to_ne_bytes());
    pixels.extend_from_slice(&0xffaabbcc_u32.to_ne_bytes());
    let pool = a.pool_with(&pixels);
    let ba = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, &a.qh, 1);
    let bb = pool.create_buffer(4, 1, 1, 4, wl_shm::Format::Argb8888, &a.qh, 2);

    child.attach(Some(&ba), 0, 0);
    child.commit();
    child.attach(Some(&bb), 0, 0);
    parent.commit();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.applied_pixel(&display, &child), Some(0xff112233));
    assert!(a.probe.released.is_empty());

    // A second parent commit with no cached child commit still keeps B pending.
    parent.commit();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.applied_pixel(&display, &child), Some(0xff112233));
    assert!(a.probe.released.is_empty());

    child.commit();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.applied_pixel(&display, &child), Some(0xff112233));
    assert!(a.probe.released.is_empty());

    parent.commit();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.applied_pixel(&display, &child), Some(0xffaabbcc));
    assert_eq!(a.probe.released, [1]);

    // An uncommitted null attach also waits for child and parent commits.
    child.attach(None, 0, 0);
    parent.commit();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.applied_pixel(&display, &child), Some(0xffaabbcc));
    assert_eq!(a.probe.released, [1]);

    child.commit();
    parent.commit();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.applied_pixel(&display, &child), None);
    assert_eq!(a.probe.released, [1, 2]);

    sub.destroy();
    child.destroy();
    parent.destroy();
    ba.destroy();
    bb.destroy();
    pool.destroy();
    a.sync(&mut display, &mut state)?;
    Ok(())
}

#[test]
fn empty_selection_and_unfocused_denial() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state) = setup();
    let mut a = Harness::connect(&mut display, &mut state)?;
    let ddm = a.probe.ddm.as_ref().unwrap();
    let dd = ddm.get_data_device(a.probe.seat.as_ref().unwrap(), &a.qh, ());
    let src = ddm.create_data_source(&a.qh, ());
    src.offer("text/plain".into());
    let surf = a
        .probe
        .compositor
        .as_ref()
        .unwrap()
        .create_surface(&a.qh, ());
    dd.set_selection(None, 0);
    dd.set_selection(Some(&src), 0);
    a.sync(&mut display, &mut state)?;
    assert!(a.probe.selections.is_empty());

    a.focus(&display, &mut state, &surf);
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.selections, [false]);
    dd.set_selection(None, 1);
    dd.start_drag(None, &surf, None, 1);
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.selections, [false, false]);
    let dd_weak = a.object_weak::<ServerDataDevice>(&display, &dd);
    dd.set_selection(Some(&src), 2);
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.selections, [false, false, true]);
    dd.set_selection(None, 3);
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.selections, [false, false, true, false]);
    dd.release();
    a.sync(&mut display, &mut state)?;
    assert_eq!(dd_weak.strong_count(), 0);
    Ok(())
}

#[test]
fn destroyed_and_faulting_clients_leave_peer_healthy() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state) = setup();
    let mut healthy = Harness::connect(&mut display, &mut state)?;
    let h_surf = healthy
        .probe
        .compositor
        .as_ref()
        .unwrap()
        .create_surface(&healthy.qh, ());
    let h_dd = healthy.probe.ddm.as_ref().unwrap().get_data_device(
        healthy.probe.seat.as_ref().unwrap(),
        &healthy.qh,
        (),
    );
    healthy.sync(&mut display, &mut state)?;

    // Focused client commits a buffer, queues more requests, and drops before dispatch.
    let doomed = Harness::connect(&mut display, &mut state)?;
    let doomed_peer = doomed.peer.clone();
    let d_surf = doomed
        .probe
        .compositor
        .as_ref()
        .unwrap()
        .create_surface(&doomed.qh, ());
    let d_pool = doomed.pool(16);
    let d_buf = d_pool.create_buffer(0, 2, 2, 8, wl_shm::Format::Argb8888, &doomed.qh, 1);
    let d_kb = doomed
        .probe
        .seat
        .as_ref()
        .unwrap()
        .get_keyboard(&doomed.qh, ());
    let d_dd = doomed.probe.ddm.as_ref().unwrap().get_data_device(
        doomed.probe.seat.as_ref().unwrap(),
        &doomed.qh,
        (),
    );
    let d_src = doomed
        .probe
        .ddm
        .as_ref()
        .unwrap()
        .create_data_source(&doomed.qh, ());
    d_src.offer("text/plain".into());
    d_surf.attach(Some(&d_buf), 0, 0);
    d_surf.commit();
    let mut doomed = doomed;
    doomed.sync(&mut display, &mut state)?;
    let doomed_dd = doomed.object_weak::<ServerDataDevice>(&display, &d_dd);
    let doomed_src = doomed.object_weak::<ServerDataSource>(&display, &d_src);
    let doomed_seat =
        doomed.object_weak::<ServerSeat>(&display, doomed.probe.seat.as_ref().unwrap());
    let weak_seat = state.seat.seat.downgrade();
    doomed.focus(&display, &mut state, &d_surf);
    doomed.sync(&mut display, &mut state)?;
    d_dd.set_selection(Some(&d_src), 1);
    d_surf.commit();
    doomed.conn.display().sync(&doomed.qh, ());
    doomed.queue.flush()?;
    drop((d_buf, d_pool, d_surf, d_kb, d_dd, d_src, doomed));

    // Abrupt disconnect must free data-device, source, and seat refs before any reconnect.
    healthy.sync(&mut display, &mut state)?;
    assert_eq!(doomed_peer.strong_count(), 0);
    assert_eq!(doomed_dd.strong_count(), 0);
    assert_eq!(doomed_src.strong_count(), 0);
    assert_eq!(doomed_seat.strong_count(), 0);

    // Truncated wire frame dropped before dispatch, using the production insert_peer helper.
    let (raw_srv, mut raw_cli) = UnixStream::pair()?;
    let _ = insert_peer(&mut display.handle(), raw_srv, &state.dead_clients)?;
    raw_cli.write_all(&[1, 0, 0, 0])?;
    drop(raw_cli);

    // Unadvertised format and zero-size pool resize must kill only the offending client.
    let mut bad_fmt = Harness::connect(&mut display, &mut state)?;
    let _ = bad_fmt
        .pool(16)
        .create_buffer(0, 2, 2, 4, wl_shm::Format::Rgb565, &bad_fmt.qh, 1);
    assert!(matches!(
        bad_fmt.sync(&mut display, &mut state),
        Err(WaylandError::Protocol(_))
    ));

    let mut bad_resize = Harness::connect(&mut display, &mut state)?;
    bad_resize.pool(16).resize(0);
    assert!(matches!(
        bad_resize.sync(&mut display, &mut state),
        Err(WaylandError::Protocol(_))
    ));

    for (offset, stride) in [(1, 4), (0, 5)] {
        let mut bad = Harness::connect(&mut display, &mut state)?;
        let _ =
            bad.pool(16)
                .create_buffer(offset, 1, 1, stride, wl_shm::Format::Argb8888, &bad.qh, 1);
        assert!(matches!(
            bad.sync(&mut display, &mut state),
            Err(WaylandError::Protocol(err)) if err.code == u32::from(wl_shm::Error::InvalidStride)
        ));
    }

    healthy.sync(&mut display, &mut state)?;
    assert!(
        state
            .seat
            .seat
            .get_keyboard()
            .unwrap()
            .current_focus()
            .is_none()
    );
    assert_eq!(doomed_peer.strong_count(), 0);
    healthy.focus(&display, &mut state, &h_surf);
    healthy.sync(&mut display, &mut state)?;
    assert_eq!(healthy.probe.selections, [false]);

    let mut fresh = Harness::connect(&mut display, &mut state)?;
    fresh.sync(&mut display, &mut state)?;
    // Smithay 0.7.1 SeatData::known_devices retains wl_seat in a cycle on unreleased devices at teardown.
    h_dd.release();
    healthy.sync(&mut display, &mut state)?;
    drop((
        h_surf, h_dd, healthy, bad_fmt, bad_resize, fresh, state, display,
    ));
    assert!(weak_seat.upgrade().is_none());
    Ok(())
}

#[test]
fn outputs_v4_xdg_output_v3_compositor_v6_and_hotplug() -> Result<(), Box<dyn Error>> {
    use qtile_core::{Effect, WindowId, layout::Placement};
    use smithay::output::Scale;

    let s1 = OutputSize::new(800, 600).unwrap();
    let s2 = OutputSize::new(1024, 768).unwrap();
    let mut display = Display::<State>::new()?;
    let mut state = State::new_with_outputs(
        &display.handle(),
        "qtile-1".into(),
        &[s1, s2],
        Core::new(s1),
        None,
    )?;
    let mut h = Harness::connect(&mut display, &mut state)?;
    let versions = |probe: &Probe, iface: &str| -> Vec<u32> {
        probe
            .all_globals
            .iter()
            .filter(|(_, name, _)| name == iface)
            .map(|(_, _, v)| *v)
            .collect()
    };
    assert_eq!(versions(&h.probe, "wl_compositor"), [6]);
    assert_eq!(versions(&h.probe, "zxdg_output_manager_v1"), [3]);
    assert_eq!(versions(&h.probe, "wl_output"), [4, 4]);
    assert_eq!(
        state
            .core
            .handle(qtile_core::Event::SyncOutputs(state.outputs.infos())),
        [Effect::SyncWorkspaces]
    );

    let mgr = h.probe.xdg_out_mgr.as_ref().unwrap().clone();
    let outs = h.probe.wl_outputs.clone();
    let [(id1, _), (id2, _)] = outs.as_slice() else {
        return Err("expected two wl_outputs".into());
    };
    let (id1, id2) = (*id1, *id2);
    let _xdg_outs: Vec<_> = outs
        .iter()
        .map(|(gid, out)| mgr.get_xdg_output(out, &h.qh, *gid))
        .collect();
    h.sync(&mut display, &mut state)?;
    assert_eq!(
        h.probe.xdg_outputs.get(&id1),
        Some(&(Some("qtile-1".into()), Some((0, 0)), Some((800, 600))))
    );
    assert_eq!(
        h.probe.xdg_outputs.get(&id2),
        Some(&(Some("qtile-1-2".into()), Some((800, 0)), Some((1024, 768))))
    );

    // Changing scale and transform updates zxdg_output_v1 logical size.
    let out2_id = state.outputs.entries().get(1).unwrap().id;
    state.outputs.configure(
        out2_id,
        None,
        Some(Scale::Integer(2)),
        Some(Transform::_90),
        None,
    );
    state.sync_outputs();
    h.sync(&mut display, &mut state)?;
    assert_eq!(
        h.probe.xdg_outputs.get(&id2).and_then(|e| e.2),
        Some((384, 512))
    );

    // Map a v6 surface with a child subsurface and verify enter/leave + scale/transform.
    let comp = h.probe.compositor.as_ref().unwrap().clone();
    let subcomp = h.probe.subcompositor.as_ref().unwrap().clone();
    let surf = comp.create_surface(&h.qh, ());
    let child = comp.create_surface(&h.qh, ());
    let _sub = subcomp.get_subsurface(&child, &surf, &h.qh, ());
    let xdg = h
        .probe
        .wm_base
        .as_ref()
        .unwrap()
        .get_xdg_surface(&surf, &h.qh, ());
    let _top = xdg.get_toplevel(&h.qh, ());
    let pool = h.pool(16);
    let buf = pool.create_buffer(0, 2, 2, 8, wl_shm::Format::Argb8888, &h.qh, 1);
    surf.commit();
    h.sync(&mut display, &mut state)?;
    xdg.ack_configure(*h.probe.serials.last().unwrap());
    surf.attach(Some(&buf), 0, 0);
    surf.damage_buffer(0, 0, 2, 2);
    surf.commit();
    h.sync(&mut display, &mut state)?;

    h.probe.surface_events.clear();
    let p2 = Placement {
        x: 800,
        y: 0,
        border: 0,
        size: OutputSize::new(384, 512).unwrap(),
    };
    crate::xdg::apply(&mut state, &[Effect::Place(WindowId(1), p2)]);
    state.sync_surface_outputs();
    h.sync(&mut display, &mut state)?;
    assert!(h.probe.surface_events.contains(&format!("leave:{id1}")));
    assert!(h.probe.surface_events.contains(&format!("enter:{id2}")));
    assert!(h.probe.surface_events.contains(&"scale:2".to_string()));
    assert!(
        h.probe
            .surface_events
            .iter()
            .any(|e| e.contains("Value(_90)"))
    );

    // Hotplug add a third output and remove the second; both parent and subsurface leave.
    let mut s3 = crate::outputs::OutputSpec::new("qtile-1-3".into(), "Headless", s1);
    s3.location = (1184, 0);
    let _out3 = state.add_output(s3);
    h.sync(&mut display, &mut state)?;
    assert_eq!(versions(&h.probe, "wl_output"), [4, 4, 4]);
    h.probe.surface_events.clear();
    assert!(state.remove_output(out2_id));
    h.sync(&mut display, &mut state)?;
    assert!(h.probe.removed.contains(&id2));
    assert_eq!(
        h.probe
            .surface_events
            .iter()
            .filter(|e| e.as_str() == format!("leave:{id2}"))
            .count(),
        2
    );
    assert!(h.probe.surface_events.contains(&"scale:1".to_string()));
    assert!(
        h.probe
            .surface_events
            .iter()
            .any(|e| e.contains("Value(Normal)"))
    );
    assert_eq!(state.outputs.entries().len(), 2);

    h.probe.surface_events.clear();
    let p1 = Placement {
        x: 0,
        y: 0,
        border: 0,
        size: s1,
    };
    crate::xdg::apply(&mut state, &[Effect::Place(WindowId(1), p1)]);
    state.sync_surface_outputs();
    h.sync(&mut display, &mut state)?;
    assert!(h.probe.surface_events.contains(&format!("enter:{id1}")));
    Ok(())
}
