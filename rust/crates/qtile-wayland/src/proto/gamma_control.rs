//! Custom `zwlr_gamma_control_manager_v1` (v1) protocol handler.

use crate::display::{Peer, State};
use qtile_core::OutputId;
use smithay::{
    output::Output,
    reexports::{
        wayland_protocols_wlr::gamma_control::v1::server::{
            zwlr_gamma_control_manager_v1::{self, ZwlrGammaControlManagerV1},
            zwlr_gamma_control_v1::{self, ZwlrGammaControlV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::ClientId,
        },
    },
};
use std::{
    collections::BTreeMap,
    fs::File,
    io,
    os::{fd::OwnedFd, unix::fs::FileExt},
};

/// Upper bound on gamma ramp length per channel (65536 entries = 384 KiB).
const MAX_GAMMA_SIZE: u32 = 1 << 16;

pub(crate) struct GammaControlData(Option<(OutputId, u32)>);

pub(crate) struct GammaControlState {
    controllers: BTreeMap<OutputId, ZwlrGammaControlV1>,
}

impl GammaControlState {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        display.create_global::<State, ZwlrGammaControlManagerV1, ()>(1, ());
        Self {
            controllers: BTreeMap::new(),
        }
    }

    pub(crate) fn on_output_removed(&mut self, id: OutputId) {
        self.fail_output(id);
    }

    pub(crate) fn fail_output(&mut self, id: OutputId) {
        if let Some(ctrl) = self.controllers.remove(&id)
            && ctrl.is_alive()
        {
            ctrl.failed();
        }
    }

    fn is_active(&self, id: OutputId, resource: &ZwlrGammaControlV1) -> bool {
        self.controllers
            .get(&id)
            .is_some_and(|ctrl| ctrl.id() == resource.id())
    }
}

fn is_ctrl_alive(ctrl: &ZwlrGammaControlV1) -> bool {
    ctrl.is_alive()
        && !ctrl
            .client()
            .and_then(|c| c.get_data::<Peer>().map(Peer::is_dead))
            .unwrap_or(false)
}

/// Safely read exactly `3 * gamma_size * 2` bytes from a regular file fd via bounded `pread`.
///
/// Rejects non-regular fds (pipes, sockets, devices, directories) immediately without blocking,
/// never uses `mmap` (avoiding `SIGBUS`), and reads at most `expected + 1` bytes so truncated
/// and oversized tables are both rejected with `invalid_gamma`.
pub(crate) fn read_gamma_fd(fd: OwnedFd, gamma_size: u32) -> Result<Vec<u16>, &'static str> {
    if !(1..=MAX_GAMMA_SIZE).contains(&gamma_size) {
        return Err("invalid gamma size");
    }
    let expected = (gamma_size as usize)
        .checked_mul(6)
        .ok_or("gamma size overflow")?;
    let file = File::from(fd);
    let meta = file.metadata().map_err(|_| "failed to stat gamma fd")?;
    if !meta.file_type().is_file() {
        return Err("gamma fd must be a regular file");
    }
    let mut buf = vec![0u8; expected + 1];
    let mut total = 0usize;
    while let Some(dst) = buf.get_mut(total..) {
        if dst.is_empty() {
            break;
        }
        match file.read_at(dst, total as u64) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err("failed to read gamma table"),
        }
    }
    if total != expected {
        return Err("gamma table size mismatch");
    }
    let data = buf.get(..expected).ok_or("gamma table size mismatch")?;
    Ok(data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_ne_bytes(c))
        .collect())
}

impl GlobalDispatch<ZwlrGammaControlManagerV1, ()> for State {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrGammaControlManagerV1>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }
}

impl Dispatch<ZwlrGammaControlManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &ZwlrGammaControlManagerV1,
        request: zwlr_gamma_control_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let zwlr_gamma_control_manager_v1::Request::GetGammaControl { id, output } = request else {
            return;
        };
        let target = Output::from_resource(&output)
            .and_then(|o| state.outputs.id_for_output(&o))
            .filter(|&out_id| state.outputs.is_enabled(out_id))
            .filter(|out_id| {
                !state
                    .proto
                    .gamma_control
                    .controllers
                    .get(out_id)
                    .is_some_and(is_ctrl_alive)
            })
            .and_then(|out_id| {
                let size = state
                    .driver
                    .gamma_size(out_id)
                    .filter(|s| (1..=MAX_GAMMA_SIZE).contains(s))?;
                Some((out_id, size))
            });
        let ctrl = init.init(id, GammaControlData(target));
        if let Some((out_id, size)) = target {
            if state
                .proto
                .gamma_control
                .controllers
                .insert(out_id, ctrl.clone())
                .is_some()
            {
                state.driver.restore_gamma(out_id);
            }
            ctrl.gamma_size(size);
        } else {
            ctrl.failed();
        }
    }
}

impl Dispatch<ZwlrGammaControlV1, GammaControlData> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &ZwlrGammaControlV1,
        request: zwlr_gamma_control_v1::Request,
        data: &GammaControlData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let zwlr_gamma_control_v1::Request::SetGamma { fd } = request else {
            return;
        };
        let Some((out_id, size)) = data.0 else {
            return;
        };
        if !state.proto.gamma_control.is_active(out_id, resource) {
            return;
        }
        if !state.outputs.is_enabled(out_id) {
            state.proto.gamma_control.controllers.remove(&out_id);
            state.driver.restore_gamma(out_id);
            resource.failed();
            return;
        }
        let lut = match read_gamma_fd(fd, size) {
            Ok(lut) => lut,
            Err(msg) => {
                resource.post_error(zwlr_gamma_control_v1::Error::InvalidGamma, msg);
                return;
            }
        };
        if state.driver.set_gamma(out_id, &lut).is_err() {
            state.proto.gamma_control.controllers.remove(&out_id);
            resource.failed();
        }
    }

    fn destroyed(
        state: &mut Self,
        _: ClientId,
        resource: &ZwlrGammaControlV1,
        data: &GammaControlData,
    ) {
        if let Some((out_id, _)) = data.0
            && state.proto.gamma_control.is_active(out_id, resource)
        {
            state.proto.gamma_control.controllers.remove(&out_id);
            state.driver.restore_gamma(out_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "drm")]
    use crate::outputs::OutputSpec;
    use crate::{
        display::{step, tests::setup_with},
        driver::Driver,
    };
    use qtile_core::{Core, OutputSize};
    use smithay::reexports::{
        wayland_protocols_wlr::gamma_control::v1::client::{
            zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1 as ClientMgr,
            zwlr_gamma_control_v1::{self as c_gc, ZwlrGammaControlV1 as ClientGamma},
        },
        wayland_server::Display,
    };
    use std::{
        error::Error,
        io::Write,
        net::Shutdown,
        os::{
            fd::{AsFd, OwnedFd},
            unix::net::UnixStream,
        },
        time::{Duration, Instant},
    };
    use wayland_client::{
        Connection, Dispatch as CDispatch, EventQueue, QueueHandle, delegate_noop,
        protocol::{wl_callback, wl_output, wl_registry},
    };

    type TestResult = Result<(), Box<dyn Error>>;

    #[derive(Default)]
    struct ClientData {
        mgr: Option<ClientMgr>,
        outputs: Vec<wl_output::WlOutput>,
        output_names: BTreeMap<String, usize>,
        sizes: Vec<(u32, u32)>,
        failed: Vec<u32>,
        syncs: usize,
    }

    delegate_noop!(ClientData: ignore ClientMgr);

    impl CDispatch<wl_output::WlOutput, usize> for ClientData {
        fn event(
            s: &mut Self,
            _: &wl_output::WlOutput,
            ev: wl_output::Event,
            idx: &usize,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_output::Event::Name { name } = ev {
                s.output_names.insert(name, *idx);
            }
        }
    }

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
                    "zwlr_gamma_control_manager_v1" => {
                        s.mgr = Some(reg.bind(name, version.min(1), qh, ()))
                    }
                    "wl_output" => {
                        let idx = s.outputs.len();
                        s.outputs.push(reg.bind(name, version.min(4), qh, idx));
                    }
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

    impl CDispatch<ClientGamma, u32> for ClientData {
        fn event(
            s: &mut Self,
            _: &ClientGamma,
            ev: c_gc::Event,
            key: &u32,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match ev {
                c_gc::Event::GammaSize { size } => s.sizes.push((*key, size)),
                c_gc::Event::Failed => s.failed.push(*key),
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

        #[cfg(feature = "drm")]
        fn try_sync_error_code(
            &mut self,
            display: &mut Display<State>,
            state: &mut State,
        ) -> Option<u32> {
            self.conn.display().sync(&self.qh, ());
            let _ = self.queue.flush();
            let _ = step(display, state);
            let _ = self.queue.dispatch_pending(&mut self.data);
            if let Some(guard) = self.queue.prepare_read() {
                let _ = guard.read();
            }
            let _ = self.queue.dispatch_pending(&mut self.data);
            self.conn.protocol_error().map(|err| err.code)
        }

        fn gamma(&self, idx: usize, key: u32) -> Result<ClientGamma, Box<dyn Error>> {
            let mgr = self.data.mgr.as_ref().ok_or("missing gamma manager")?;
            let out = self.data.outputs.get(idx).ok_or("missing wl_output")?;
            Ok(mgr.get_gamma_control(out, &self.qh, key))
        }

        #[cfg(feature = "drm")]
        fn gamma_named(&self, name: &str, key: u32) -> Result<ClientGamma, Box<dyn Error>> {
            let idx = *self
                .data
                .output_names
                .get(name)
                .ok_or("missing named wl_output")?;
            self.gamma(idx, key)
        }
    }

    impl Drop for ClientConn {
        fn drop(&mut self) {
            let _ = self.sock.shutdown(Shutdown::Both);
        }
    }

    fn memfd_with(bytes: &[u8]) -> Result<OwnedFd, Box<dyn Error>> {
        let fd = rustix::fs::memfd_create(c"qtile-gamma-test", rustix::fs::MemfdFlags::CLOEXEC)?;
        let mut file = File::from(fd);
        file.write_all(bytes)?;
        Ok(file.into())
    }

    fn lut_bytes(lut: &[u16]) -> Vec<u8> {
        lut.iter().flat_map(|v| v.to_ne_bytes()).collect()
    }

    #[test]
    fn read_gamma_fd_validates_exact_size_regular_file_and_silent_pipe() -> TestResult {
        let lut: Vec<u16> = (0..12).map(|i| i * 1000).collect();
        let exact = memfd_with(&lut_bytes(&lut))?;
        // Note: file offset is at EOF after write_all, proving pread starts from 0.
        assert_eq!(read_gamma_fd(exact, 4), Ok(lut.clone()));

        let truncated = memfd_with(&[0u8; 23])?;
        assert!(read_gamma_fd(truncated, 4).is_err());

        let mut over = lut_bytes(&lut);
        over.push(0);
        assert!(read_gamma_fd(memfd_with(&over)?, 4).is_err());

        // Non-regular fd: /dev/zero must fail immediately without OOM or blocking.
        let dev_zero: OwnedFd = File::open("/dev/zero")?.into();
        assert!(read_gamma_fd(dev_zero, 4).is_err());

        // Non-regular fd: Unix socket must fail immediately.
        let (s1, _s2) = UnixStream::pair()?;
        assert!(read_gamma_fd(s1.into(), 4).is_err());

        // Silent pipe (write end held open, nothing written) must fail immediately, never block.
        let (r_end, _w_end) = os_pipe()?;
        let start = Instant::now();
        assert!(read_gamma_fd(r_end, 4).is_err());
        assert!(start.elapsed() < Duration::from_millis(200));
        Ok(())
    }

    fn os_pipe() -> Result<(OwnedFd, OwnedFd), Box<dyn Error>> {
        let mut fds = [0i32; 2];
        #[allow(unsafe_code)]
        // SAFETY: `fds` is a valid 2-element i32 array for `pipe2`.
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(io::Error::last_os_error().into());
        }
        #[allow(unsafe_code)]
        // SAFETY: `pipe2` returned 0 so both file descriptors are newly owned and valid.
        unsafe {
            use std::os::fd::FromRawFd;
            Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
        }
    }

    #[test]
    fn headless_and_nested_send_failed_and_ignore_late_set_gamma() -> TestResult {
        let size = OutputSize::new(64, 64).ok_or("invalid size")?;
        let (mut display, mut state) = setup_with(Core::new(size), None);
        let mut c = ClientConn::connect(&mut display, &mut state)?;
        let g1 = c.gamma(0, 1)?;
        c.sync(&mut display, &mut state)?;
        assert!(c.data.sizes.is_empty());
        assert_eq!(c.data.failed, vec![1]);
        // Sending set_gamma with a silent pipe on an already-failed control must not block or fail.
        let (r_end, _w_end) = os_pipe()?;
        let start = Instant::now();
        g1.set_gamma(r_end.as_fd());
        c.sync(&mut display, &mut state)?;
        assert!(start.elapsed() < Duration::from_millis(200));
        g1.destroy();

        state.driver = Driver::Nested;
        let g2 = c.gamma(0, 2)?;
        c.sync(&mut display, &mut state)?;
        assert!(c.data.sizes.is_empty());
        assert_eq!(c.data.failed, vec![1, 2]);
        g2.destroy();
        Ok(())
    }

    #[cfg(feature = "drm")]
    #[test]
    fn drm_gamma_lifecycle_errors_pending_flip_vt_and_removal() -> TestResult {
        use crate::drm::{
            gamma::{GammaMode, TestGammaStub},
            session::DrmSession,
        };

        let size = OutputSize::new(800, 600).ok_or("invalid size")?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new_drm(
            &display.handle(),
            "qtile-1".into(),
            DrmSession::stub_for_test(true),
            Core::new(size),
            None,
        )?;
        let out_ok = state.add_output(OutputSpec::new("eDP-1".into(), "Panel", size));
        let out_no_gamma = state.add_output(OutputSpec::new("DP-1".into(), "NoGamma", size));
        if let Driver::Drm(drm) = &mut state.driver {
            drm.insert_gamma_for_test(out_ok, GammaMode::Legacy { size: 4 }, TestGammaStub::new(4));
        }
        let orig = crate::drm::gamma::identity_lut(4);
        let warm: Vec<u16> = vec![100, 200, 300, 400, 50, 100, 150, 200, 10, 20, 30, 40];
        let warm2: Vec<u16> = vec![111; 12];

        // Unsupported CRTC receives failed.
        let mut a = ClientConn::connect(&mut display, &mut state)?;
        let unsupported = a.gamma(1, 99)?;
        a.sync(&mut display, &mut state)?;
        assert_eq!(a.data.failed, vec![99]);
        assert!(a.data.sizes.is_empty());
        unsupported.destroy();

        // First controller gets gamma_size; second controller gets failed.
        let ga = a.gamma(0, 1)?;
        a.sync(&mut display, &mut state)?;
        assert_eq!(a.data.sizes, vec![(1, 4)]);
        let mut b = ClientConn::connect(&mut display, &mut state)?;
        let gb = b.gamma(0, 2)?;
        b.sync(&mut display, &mut state)?;
        assert_eq!(b.data.failed, vec![2]);
        gb.destroy();

        // Valid set_gamma writes to hardware.
        let fd = memfd_with(&lut_bytes(&warm))?;
        ga.set_gamma(fd.as_fd());
        a.sync(&mut display, &mut state)?;
        if let Driver::Drm(drm) = &mut state.driver {
            let stub = drm.gamma_stub_mut(out_ok).ok_or("missing stub")?;
            assert_eq!(stub.current, warm);
            assert_eq!(stub.writes, 1);
            // Queue another set_gamma while a flip is pending.
            stub.pending_flip = true;
        }
        let fd2 = memfd_with(&lut_bytes(&warm2))?;
        ga.set_gamma(fd2.as_fd());
        a.sync(&mut display, &mut state)?;
        if let Driver::Drm(drm) = &mut state.driver {
            let stub = drm.gamma_stub_mut(out_ok).ok_or("missing stub")?;
            assert_eq!(stub.current, warm, "must not apply while flip is pending");
            stub.pending_flip = false;
            assert!(drm.flush_gamma_after_vblank_for_test(out_ok));
            let stub = drm.gamma_stub_mut(out_ok).ok_or("missing stub")?;
            assert_eq!(stub.current, warm2);
        }

        // VT switch restores immediately when idle and stays suspended until activate.
        state.driver.change_vt(2)?;
        if let Driver::Drm(drm) = &mut state.driver {
            assert_eq!(drm.gamma_stub_mut(out_ok).ok_or("stub")?.current, orig);
            // A dispatch before PauseSession arrives must NOT re-apply warm2.
            assert!(drm.flush_all_pending_gamma().is_empty());
            assert_eq!(drm.gamma_stub_mut(out_ok).ok_or("stub")?.current, orig);
        }
        state.driver.set_session_active(false);
        state.driver.set_session_active(true);
        if let Driver::Drm(drm) = &mut state.driver {
            assert!(drm.flush_all_pending_gamma().is_empty());
            assert_eq!(drm.gamma_stub_mut(out_ok).ok_or("stub")?.current, warm2);
        }

        // Client drop restores original LUT and frees output for next client.
        drop((ga, a));
        step(&mut display, &mut state)?;
        if let Driver::Drm(drm) = &mut state.driver {
            assert_eq!(drm.gamma_stub_mut(out_ok).ok_or("stub")?.current, orig);
        }

        // Point 2: failed initial snapshot refuses first write and sends failed.
        let mut s = ClientConn::connect(&mut display, &mut state)?;
        let gs = s.gamma(0, 20)?;
        s.sync(&mut display, &mut state)?;
        if let Driver::Drm(drm) = &mut state.driver {
            drm.gamma_stub_mut(out_ok).ok_or("stub")?.fail_read_saved = true;
        }
        gs.set_gamma(memfd_with(&lut_bytes(&warm))?.as_fd());
        s.sync(&mut display, &mut state)?;
        assert_eq!(s.data.failed, vec![20]);
        if let Driver::Drm(drm) = &mut state.driver {
            let stub = drm.gamma_stub_mut(out_ok).ok_or("stub")?;
            stub.fail_read_saved = false;
            assert_eq!(stub.current, orig);
        }
        drop((gs, s));
        step(&mut display, &mut state)?;

        // Point 1 (immediate): failed later DRM write sends failed and restores saved table.
        let gb2 = b.gamma(0, 3)?;
        b.sync(&mut display, &mut state)?;
        assert_eq!(b.data.sizes, vec![(3, 4)]);
        gb2.set_gamma(memfd_with(&lut_bytes(&warm))?.as_fd());
        b.sync(&mut display, &mut state)?;
        if let Driver::Drm(drm) = &mut state.driver {
            drm.gamma_stub_mut(out_ok).ok_or("stub")?.fail_next_write = true;
        }
        gb2.set_gamma(memfd_with(&lut_bytes(&warm2))?.as_fd());
        b.sync(&mut display, &mut state)?;
        assert_eq!(b.data.failed, vec![2, 3]);
        if let Driver::Drm(drm) = &mut state.driver {
            assert_eq!(
                drm.gamma_stub_mut(out_ok).ok_or("stub")?.current,
                orig,
                "failed later write must restore saved table instead of leaving screen tinted"
            );
        }
        gb2.destroy();
        b.sync(&mut display, &mut state)?;

        // Point 1 (deferred): failed vblank write sends failed and restores saved table.
        let mut d = ClientConn::connect(&mut display, &mut state)?;
        let gd = d.gamma(0, 5)?;
        d.sync(&mut display, &mut state)?;
        gd.set_gamma(memfd_with(&lut_bytes(&warm))?.as_fd());
        d.sync(&mut display, &mut state)?;
        if let Driver::Drm(drm) = &mut state.driver {
            let stub = drm.gamma_stub_mut(out_ok).ok_or("stub")?;
            assert_eq!(stub.current, warm);
            stub.pending_flip = true;
            stub.fail_next_write = true;
        }
        gd.set_gamma(memfd_with(&lut_bytes(&warm2))?.as_fd());
        d.sync(&mut display, &mut state)?;
        if let Driver::Drm(drm) = &mut state.driver {
            let stub = drm.gamma_stub_mut(out_ok).ok_or("stub")?;
            stub.pending_flip = false;
            assert!(!drm.flush_gamma_after_vblank_for_test(out_ok));
            assert_eq!(drm.gamma_stub_mut(out_ok).ok_or("stub")?.current, orig);
        }
        state.proto.gamma_control.fail_output(out_ok);
        d.sync(&mut display, &mut state)?;
        assert_eq!(d.data.failed, vec![5]);
        drop((gd, d));
        step(&mut display, &mut state)?;

        // Bad fds (truncated, oversized, non-regular, silent pipe) post invalid_gamma (code 1).
        let (silent_r, _silent_w) = os_pipe()?;
        for (label, bad_fd) in [
            ("truncated", memfd_with(&[0u8; 10])?),
            ("oversized", memfd_with(&[0u8; 25])?),
            ("dev_zero", File::open("/dev/zero")?.into()),
            ("silent_pipe", silent_r),
        ] {
            let mut bad = ClientConn::connect(&mut display, &mut state)?;
            let g = bad.gamma(0, 10)?;
            bad.sync(&mut display, &mut state)?;
            assert_eq!(bad.data.sizes, vec![(10, 4)], "{label}");
            let start = Instant::now();
            g.set_gamma(bad_fd.as_fd());
            let code = bad
                .try_sync_error_code(&mut display, &mut state)
                .ok_or(format!("{label}: expected invalid_gamma error"))?;
            assert!(start.elapsed() < Duration::from_millis(200), "{label}");
            assert_eq!(code, 1, "{label}: expected InvalidGamma (1)");
            drop((g, bad));
            step(&mut display, &mut state)?;
        }

        // Output change (mode/scale/position) keeps active gamma control valid and re-applies LUT.
        let mut c = ClientConn::connect(&mut display, &mut state)?;
        let gc = c.gamma(0, 4)?;
        c.sync(&mut display, &mut state)?;
        gc.set_gamma(memfd_with(&lut_bytes(&warm))?.as_fd());
        c.sync(&mut display, &mut state)?;
        if let Driver::Drm(drm) = &mut state.driver {
            assert_eq!(drm.gamma_stub_mut(out_ok).ok_or("stub")?.current, warm);
            let m60 = crate::drm::connector::ModeInfo {
                width: 800,
                height: 600,
                refresh_mhz: 60_000,
                preferred: true,
            };
            let m120 = crate::drm::connector::ModeInfo {
                width: 800,
                height: 600,
                refresh_mhz: 120_000,
                preferred: false,
            };
            drm.insert_control_for_test(
                out_ok,
                crate::drm::device::OutputControlState {
                    meta: crate::drm::connector::ConnectorMeta {
                        port: "eDP-1".into(),
                        make: "Qtile".into(),
                        model: "Panel".into(),
                        serial: None,
                        physical_mm: (300, 170),
                    },
                    modes: vec![m60, m120],
                    current_mode: m60,
                    vrr_support: smithay::backend::drm::VrrSupport::NotSupported,
                    vrr: false,
                    powered: true,
                },
            );
            drm.apply_mode(out_ok, size, 120_000, None)?;
            // Pre-render flush and an old in-flight VBlank must NOT release AfterModeCommit.
            drm.gamma_stub_mut(out_ok).ok_or("stub")?.current = orig.clone();
            assert!(drm.flush_all_pending_gamma().is_empty());
            assert_eq!(drm.gamma_stub_mut(out_ok).ok_or("stub")?.current, orig);
            assert!(drm.flush_gamma_after_vblank_for_test(out_ok));
            assert_eq!(drm.gamma_stub_mut(out_ok).ok_or("stub")?.current, orig);
            // Once the new-mode frame is queued and its VBlank completes, warm is re-applied.
            drm.mark_mode_frame_queued_for_test(out_ok);
            assert!(drm.flush_gamma_after_vblank_for_test(out_ok));
            assert_eq!(drm.gamma_stub_mut(out_ok).ok_or("stub")?.current, warm);
        }
        state.outputs.apply_state(
            out_ok,
            None,
            Some(smithay::output::Scale::Integer(2)),
            None,
            Some((10, 20)),
        );
        gc.set_gamma(memfd_with(&lut_bytes(&warm2))?.as_fd());
        c.sync(&mut display, &mut state)?;
        assert!(c.data.failed.is_empty());
        if let Driver::Drm(drm) = &mut state.driver {
            assert_eq!(drm.gamma_stub_mut(out_ok).ok_or("stub")?.current, warm2);
        }

        // Disabling an output restores gamma, fails active controller, and rejects new bindings.
        let dh = state.display.clone();
        state.outputs.set_enabled(&dh, out_ok, false);
        // Late set_gamma on a disabled output fails and restores original without writing new LUT.
        gc.set_gamma(memfd_with(&lut_bytes(&warm))?.as_fd());
        c.sync(&mut display, &mut state)?;
        assert_eq!(c.data.failed, vec![4]);
        if let Driver::Drm(drm) = &mut state.driver {
            assert_eq!(drm.gamma_stub_mut(out_ok).ok_or("stub")?.current, orig);
        }
        let gc_disabled = c.gamma(0, 6)?;
        c.sync(&mut display, &mut state)?;
        assert_eq!(c.data.failed, vec![4, 6]);
        gc_disabled.destroy();

        // Re-enabling the output allows binding a fresh gamma controller again.
        state.outputs.set_enabled(&dh, out_ok, true);
        let mut c2 = ClientConn::connect(&mut display, &mut state)?;
        let gc2 = c2.gamma_named("eDP-1", 7)?;
        c2.sync(&mut display, &mut state)?;
        assert_eq!(c2.data.sizes, vec![(7, 4)]);
        gc2.set_gamma(memfd_with(&lut_bytes(&warm))?.as_fd());
        c2.sync(&mut display, &mut state)?;
        if let Driver::Drm(drm) = &mut state.driver {
            assert_eq!(drm.gamma_stub_mut(out_ok).ok_or("stub")?.current, warm);
        }

        // Point 3 (normal exit): shutdown_gamma drains pending flip and restores original LUT.
        if let Driver::Drm(drm) = &mut state.driver {
            drm.gamma_stub_mut(out_ok).ok_or("stub")?.pending_flip = true;
        }
        state.driver.shutdown_gamma();
        if let Driver::Drm(drm) = &mut state.driver {
            assert_eq!(drm.gamma_stub_mut(out_ok).ok_or("stub")?.current, orig);
        }

        // Point 3 (unplug while flip pending): CRTC keeps saved table and restores on VBlank.
        gc2.set_gamma(memfd_with(&lut_bytes(&warm))?.as_fd());
        c2.sync(&mut display, &mut state)?;
        if let Driver::Drm(drm) = &mut state.driver {
            let stub = drm.gamma_stub_mut(out_ok).ok_or("stub")?;
            assert_eq!(stub.current, warm);
            stub.pending_flip = true;
        }
        assert!(state.remove_output(out_ok));
        c2.sync(&mut display, &mut state)?;
        assert_eq!(c2.data.failed, vec![7]);
        if let Driver::Drm(drm) = &mut state.driver {
            let stub = drm.gamma_stub_mut(out_ok).ok_or("stub")?;
            assert_eq!(stub.current, warm, "flip still pending on detached CRTC");
            stub.pending_flip = false;
            assert!(drm.flush_gamma_after_vblank_for_test(out_ok));
            assert_eq!(drm.gamma_stub_mut(out_ok).ok_or("stub")?.current, orig);
        }
        let _ = out_no_gamma;
        Ok(())
    }
}
