//! Custom `zwlr_output_power_manager_v1` (v1) protocol handler.

use crate::display::{Peer, State};
use qtile_core::OutputId;
use smithay::{
    output::Output,
    reexports::{
        wayland_protocols_wlr::output_power_management::v1::server::{
            zwlr_output_power_manager_v1::{self, ZwlrOutputPowerManagerV1},
            zwlr_output_power_v1::{self, Mode, ZwlrOutputPowerV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
            backend::ClientId,
        },
    },
};
use std::collections::BTreeMap;

pub(crate) struct OutputPowerData(Option<OutputId>);

pub(crate) struct OutputPowerState {
    controllers: BTreeMap<OutputId, ZwlrOutputPowerV1>,
}

impl OutputPowerState {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        display.create_global::<State, ZwlrOutputPowerManagerV1, ()>(1, ());
        Self {
            controllers: BTreeMap::new(),
        }
    }

    #[allow(dead_code)] // Called by output hotplug removal in DRM track and unit tests.
    pub(crate) fn on_output_removed(&mut self, id: OutputId) {
        if let Some(ctrl) = self.controllers.remove(&id)
            && ctrl.is_alive()
        {
            ctrl.failed();
        }
    }

    pub(crate) fn notify_mode(&self, id: OutputId, on: bool) {
        if let Some(ctrl) = self.controllers.get(&id)
            && is_ctrl_alive(ctrl)
        {
            ctrl.mode(power_mode(on));
        }
    }

    fn is_active(&self, id: OutputId, resource: &ZwlrOutputPowerV1) -> bool {
        self.controllers
            .get(&id)
            .is_some_and(|ctrl| ctrl.id() == resource.id())
    }
}

fn is_ctrl_alive(ctrl: &ZwlrOutputPowerV1) -> bool {
    ctrl.is_alive()
        && !ctrl
            .client()
            .and_then(|c| c.get_data::<Peer>().map(Peer::is_dead))
            .unwrap_or(false)
}

fn power_mode(on: bool) -> Mode {
    if on { Mode::On } else { Mode::Off }
}

impl GlobalDispatch<ZwlrOutputPowerManagerV1, ()> for State {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrOutputPowerManagerV1>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }
}

impl Dispatch<ZwlrOutputPowerManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &ZwlrOutputPowerManagerV1,
        request: zwlr_output_power_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let zwlr_output_power_manager_v1::Request::GetOutputPower { id, output } = request else {
            return;
        };
        let target = state
            .driver
            .supports_output_power()
            .then(|| Output::from_resource(&output).and_then(|o| state.outputs.id_for_output(&o)))
            .flatten()
            .filter(|out_id| {
                !state
                    .proto
                    .output_power
                    .controllers
                    .get(out_id)
                    .is_some_and(is_ctrl_alive)
            });
        let power = init.init(id, OutputPowerData(target));
        if let Some(out_id) = target {
            state
                .proto
                .output_power
                .controllers
                .insert(out_id, power.clone());
            power.mode(power_mode(state.outputs.is_powered(out_id)));
        } else {
            power.failed();
        }
    }
}

impl Dispatch<ZwlrOutputPowerV1, OutputPowerData> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &ZwlrOutputPowerV1,
        request: zwlr_output_power_v1::Request,
        data: &OutputPowerData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let zwlr_output_power_v1::Request::SetMode { mode } = request else {
            return;
        };
        let on = match mode {
            WEnum::Value(Mode::On) => true,
            WEnum::Value(Mode::Off) => false,
            WEnum::Value(_) | WEnum::Unknown(_) => {
                resource.post_error(
                    zwlr_output_power_v1::Error::InvalidMode,
                    "invalid output power mode",
                );
                return;
            }
        };
        let Some(out_id) = data.0 else { return };
        if !state.proto.output_power.is_active(out_id, resource) {
            return;
        }
        // Only re-enable outputs disabled by OPM; ignore off when already off.
        if (on && !state.outputs.is_disabled_by_opm(out_id))
            || (!on && !state.outputs.is_powered(out_id))
        {
            return;
        }
        if state.driver.set_output_power(out_id, on).is_err() {
            state.proto.output_power.controllers.remove(&out_id);
            resource.failed();
            return;
        }
        state.outputs.set_power(out_id, on, !on);
        if on {
            crate::proto::session_lock::on_output_woke(state, out_id);
        } else {
            crate::proto::session_lock::try_confirm_lock(state);
        }
        state.dirty = true;
        resource.mode(power_mode(on));
    }

    fn destroyed(
        state: &mut Self,
        _: ClientId,
        resource: &ZwlrOutputPowerV1,
        data: &OutputPowerData,
    ) {
        if let Some(out_id) = data.0
            && state.proto.output_power.is_active(out_id, resource)
        {
            state.proto.output_power.controllers.remove(&out_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        display::{step, tests::setup_with},
        driver::Driver,
        headless::Headless,
        outputs::OutputSpec,
    };
    use qtile_core::{Core, OutputSize};
    use smithay::reexports::{
        wayland_protocols_wlr::output_power_management::v1::client::{
            zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1 as ClientMgr,
            zwlr_output_power_v1::{self as c_op, ZwlrOutputPowerV1 as ClientPower},
        },
        wayland_server::Display,
    };
    use std::{error::Error, net::Shutdown, os::unix::net::UnixStream};
    use wayland_client::{
        Connection, Dispatch as CDispatch, EventQueue, QueueHandle, WEnum, delegate_noop,
        protocol::{wl_callback, wl_output, wl_registry},
    };

    type TestResult = Result<(), Box<dyn Error>>;

    #[derive(Default)]
    struct ClientData {
        mgr: Option<ClientMgr>,
        outputs: Vec<wl_output::WlOutput>,
        modes: Vec<(u32, c_op::Mode)>,
        failed: Vec<u32>,
        syncs: usize,
    }

    delegate_noop!(ClientData: ignore ClientMgr);
    delegate_noop!(ClientData: ignore wl_output::WlOutput);

    impl CDispatch<wl_registry::WlRegistry, ()> for ClientData {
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
                match interface.as_str() {
                    "zwlr_output_power_manager_v1" => {
                        s.mgr = Some(reg.bind(name, version.min(1), qh, ()))
                    }
                    "wl_output" => s.outputs.push(reg.bind(name, version.min(4), qh, ())),
                    _ => {}
                }
            }
        }
    }
    impl CDispatch<wl_callback::WlCallback, ()> for ClientData {
        fn event(
            s: &mut Self,
            _: &wl_callback::WlCallback,
            ev: wl_callback::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if matches!(ev, wl_callback::Event::Done { .. }) {
                s.syncs += 1;
            }
        }
    }
    impl CDispatch<ClientPower, u32> for ClientData {
        fn event(
            s: &mut Self,
            _: &ClientPower,
            ev: c_op::Event,
            key: &u32,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match ev {
                c_op::Event::Mode {
                    mode: WEnum::Value(m),
                } => s.modes.push((*key, m)),
                c_op::Event::Failed => s.failed.push(*key),
                _ => {}
            }
        }
    }

    struct ClientConn {
        sock: UnixStream,
        conn: Connection,
        queue: EventQueue<ClientData>,
        qh: QueueHandle<ClientData>,
        data: ClientData,
    }

    impl ClientConn {
        fn connect(
            display: &mut Display<State>,
            state: &mut State,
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
                data: ClientData::default(),
            };
            c.sync(display, state)?;
            c.sync(display, state)?;
            Ok(c)
        }

        fn sync(&mut self, display: &mut Display<State>, state: &mut State) -> TestResult {
            let before = self.data.syncs;
            self.conn.display().sync(&self.qh, ());
            self.queue.flush()?;
            step(display, state)?;
            self.queue.dispatch_pending(&mut self.data)?;
            if let Some(guard) = self.queue.prepare_read() {
                guard.read()?;
            }
            self.queue.dispatch_pending(&mut self.data)?;
            assert_eq!(self.data.syncs, before + 1);
            Ok(())
        }

        fn power(&self, idx: usize, key: u32) -> Result<ClientPower, Box<dyn Error>> {
            let mgr = self.data.mgr.as_ref().ok_or("missing opm manager")?;
            let out = self.data.outputs.get(idx).ok_or("missing wl_output")?;
            Ok(mgr.get_output_power(out, &self.qh, key))
        }
    }

    impl Drop for ClientConn {
        fn drop(&mut self) {
            let _ = self.sock.shutdown(Shutdown::Both);
        }
    }

    #[test]
    fn opm_off_on_skips_render_and_respects_external_disable() -> TestResult {
        let size = OutputSize::new(64, 64).ok_or("invalid size")?;
        let (mut display, mut state) = setup_with(Core::new(size), None);
        let id = state.outputs.primary_id().ok_or("missing output")?;
        let mut headless = Headless::new_for(&state.outputs)?;
        assert!(headless.present(&mut state)?);
        let seq = headless.seq();
        let groups = state.core.group_entries().count();

        let mut c = ClientConn::connect(&mut display, &mut state)?;
        let p = c.power(0, 1)?;
        c.sync(&mut display, &mut state)?;
        assert_eq!(c.data.modes, vec![(1, c_op::Mode::On)]);
        p.set_mode(c_op::Mode::Off);
        c.sync(&mut display, &mut state)?;
        assert_eq!(c.data.modes.last(), Some(&(1, c_op::Mode::Off)));
        assert!(!state.outputs.is_powered(id) && state.outputs.is_disabled_by_opm(id));
        assert_eq!(state.core.group_entries().count(), groups);
        assert!(state.dirty && !headless.present(&mut state)? && headless.seq() == seq);

        p.set_mode(c_op::Mode::On);
        c.sync(&mut display, &mut state)?;
        assert!(state.outputs.is_powered(id) && !state.outputs.is_disabled_by_opm(id));
        assert_eq!(c.data.modes.last(), Some(&(1, c_op::Mode::On)));

        state.outputs.set_power(id, false, false);
        let seen = c.data.modes.len();
        p.set_mode(c_op::Mode::On);
        c.sync(&mut display, &mut state)?;
        assert!(!state.outputs.is_powered(id) && c.data.modes.len() == seen);
        p.set_mode(c_op::Mode::Off);
        c.sync(&mut display, &mut state)?;
        assert!(!state.outputs.is_disabled_by_opm(id));
        p.set_mode(c_op::Mode::On);
        c.sync(&mut display, &mut state)?;
        assert!(!state.outputs.is_powered(id) && c.data.modes.len() == seen);
        Ok(())
    }

    #[test]
    fn opm_duplicate_disconnect_destroy_and_nested_failures() -> TestResult {
        let size = OutputSize::new(64, 64).ok_or("invalid size")?;
        let (mut display, mut state) = setup_with(Core::new(size), None);
        let id = state.outputs.primary_id().ok_or("missing output")?;
        let mut a = ClientConn::connect(&mut display, &mut state)?;
        let mut b = ClientConn::connect(&mut display, &mut state)?;
        let pa = a.power(0, 1)?;
        a.sync(&mut display, &mut state)?;
        let pb = b.power(0, 2)?;
        b.sync(&mut display, &mut state)?;
        assert_eq!(b.data.failed, vec![2]);
        pb.destroy();
        b.sync(&mut display, &mut state)?;
        pa.set_mode(c_op::Mode::Off);
        a.sync(&mut display, &mut state)?;
        assert_eq!(a.data.modes.last(), Some(&(1, c_op::Mode::Off)));

        drop((pa, a));
        step(&mut display, &mut state)?;
        let pb2 = b.power(0, 3)?;
        b.sync(&mut display, &mut state)?;
        assert_eq!(b.data.modes, vec![(3, c_op::Mode::Off)]);
        assert!(state.remove_output(id));
        b.sync(&mut display, &mut state)?;
        assert_eq!(b.data.failed, vec![2, 3]);
        pb2.set_mode(c_op::Mode::On);
        b.sync(&mut display, &mut state)?;

        let id2 = state.add_output(OutputSpec::new("qtile-2".into(), "Headless", size));
        let mut d = ClientConn::connect(&mut display, &mut state)?;
        let pd = d.power(0, 4)?;
        d.sync(&mut display, &mut state)?;
        state.driver = Driver::Nested;
        pd.set_mode(c_op::Mode::Off);
        d.sync(&mut display, &mut state)?;
        assert_eq!(d.data.failed, vec![4]);
        assert!(state.outputs.is_powered(id2));
        let pd2 = d.power(0, 5)?;
        d.sync(&mut display, &mut state)?;
        assert_eq!(d.data.failed, vec![4, 5]);
        pd2.destroy();
        Ok(())
    }

    #[test]
    fn opm_dual_output_controls_independently() -> TestResult {
        let s1 = OutputSize::new(800, 600).ok_or("invalid s1")?;
        let s2 = OutputSize::new(1024, 768).ok_or("invalid s2")?;
        let (mut display, mut state) = setup_with(Core::new(s1), None);
        let id1 = state.outputs.primary_id().ok_or("missing primary")?;
        let mut spec2 = OutputSpec::new("qtile-2".into(), "Headless", s2);
        spec2.location = (800, 0);
        let id2 = state.add_output(spec2);
        let mut c = ClientConn::connect(&mut display, &mut state)?;
        let (p1, p2) = (c.power(0, 1)?, c.power(1, 2)?);
        c.sync(&mut display, &mut state)?;
        assert_eq!(c.data.modes, vec![(1, c_op::Mode::On), (2, c_op::Mode::On)]);
        p1.set_mode(c_op::Mode::Off);
        p2.set_mode(c_op::Mode::Off);
        c.sync(&mut display, &mut state)?;
        assert!(!state.outputs.is_powered(id1) && !state.outputs.is_powered(id2));
        p1.set_mode(c_op::Mode::On);
        c.sync(&mut display, &mut state)?;
        assert!(state.outputs.is_powered(id1) && !state.outputs.is_powered(id2));
        p2.set_mode(c_op::Mode::On);
        c.sync(&mut display, &mut state)?;
        assert!(state.outputs.is_powered(id1) && state.outputs.is_powered(id2));
        Ok(())
    }
}
