//! DRM/GBM/GLES device management, output presentation, vblank pacing, and hotplug sync.

use crate::{
    display::State,
    drm::{
        connector::{self, ConnectorMeta, HotplugDebounce, ModeInfo},
        gamma::{self, CrtcKey, DrmGammaOps, OutputGamma},
        session::DrmSession,
    },
    outputs::{OutputSpec, Outputs},
    proto::session_lock::{self, SessionLock},
    render::{self, Scene, SceneElement},
    windows::Windows,
};
use calloop::{LoopHandle, RegistrationToken};
use libc::dev_t;
use qtile_config::ScreenConfig;
use qtile_core::{BackendError, LockState, OutputId, OutputInfo, OutputSize};
use rustix::fs::OFlags;
use smithay::{
    backend::{
        allocator::{
            Fourcc,
            dmabuf::Dmabuf,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{
            DrmDevice, DrmDeviceFd, DrmError, DrmEvent, DrmNode, NodeType, VrrSupport,
            compositor::{FrameError, FrameFlags, PrimaryPlaneElement, RenderFrameError},
            exporter::gbm::GbmFramebufferExporter,
            output::{DrmOutput, DrmOutputManager, DrmOutputRenderElements},
        },
        renderer::{
            Bind,
            element::RenderElementStates,
            gles::GlesRenderer,
            multigpu::{GpuManager, gbm::GbmGlesBackend},
        },
        session::Session,
        udev::{UdevBackend, UdevEvent},
    },
    output::{Output, Scale},
    reexports::{
        drm::control::{
            Device as ControlDevice, Event as DrmControlEvent, Mode, ModeTypeFlags,
            connector as drm_conn, crtc,
        },
        wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    },
    utils::{DeviceFd, Transform},
};
use std::{
    collections::{BTreeMap, HashMap},
    error::Error,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

type GbmBackend = GbmGlesBackend<GlesRenderer, DrmDeviceFd>;
type OutputMgr = DrmOutputManager<
    GbmAllocator<DrmDeviceFd>,
    GbmFramebufferExporter<DrmDeviceFd>,
    (),
    DrmDeviceFd,
>;
type ManagedDrmOutput =
    DrmOutput<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, (), DrmDeviceFd>;

/// Hardware-independent per-output control state kept in `Driver::Drm` for hooks and tests.
#[derive(Debug, Clone)]
pub(crate) struct OutputControlState {
    pub(crate) meta: ConnectorMeta,
    pub(crate) modes: Vec<ModeInfo>,
    pub(crate) current_mode: ModeInfo,
    pub(crate) vrr_support: VrrSupport,
    pub(crate) vrr: bool,
    pub(crate) powered: bool,
}

struct LiveOutput {
    connector: drm_conn::Handle,
    crtc: crtc::Handle,
    drm_output: ManagedDrmOutput,
    scene: Scene,
    modes: Vec<Mode>,
    pending_flip: bool,
    needs_render: bool,
    last_states: Option<RenderElementStates>,
    last_locked: Option<Option<WlSurface>>,
}

struct GpuDevice {
    node: DrmNode,
    render_node: DrmNode,
    output_mgr: OutputMgr,
    outputs: BTreeMap<OutputId, LiveOutput>,
    crtc_to_output: HashMap<crtc::Handle, OutputId>,
    token: RegistrationToken,
}

struct DrmDevices {
    gpu_manager: GpuManager<GbmBackend>,
    gpus: BTreeMap<dev_t, GpuDevice>,
}

const LOCK_RETRY_DELAY: Duration = Duration::from_millis(50);
const FLIP_DRAIN_TIMEOUT: Duration = Duration::from_millis(100);

/// Combined `libseat` session, output control state, and optional live DRM/GBM/GLES devices.
pub(crate) struct DrmDriver {
    pub(crate) session: DrmSession,
    controls: BTreeMap<OutputId, OutputControlState>,
    gamma: BTreeMap<CrtcKey, OutputGamma>,
    output_crtc: BTreeMap<OutputId, CrtcKey>,
    #[cfg(test)]
    gamma_stubs: BTreeMap<CrtcKey, gamma::TestGammaStub>,
    live: Option<DrmDevices>,
    screen_configs: Vec<ScreenConfig>,
    debounce: HotplugDebounce,
    needs_rescan: bool,
    lock_retry_at: Option<Instant>,
    start: Instant,
}

impl std::fmt::Debug for DrmDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DrmDriver")
            .field("session", &self.session)
            .field("controls", &self.controls.len())
            .field("has_live", &self.live.is_some())
            .finish()
    }
}

impl DrmDriver {
    pub(crate) fn new(session: DrmSession) -> Self {
        Self {
            session,
            controls: BTreeMap::new(),
            gamma: BTreeMap::new(),
            output_crtc: BTreeMap::new(),
            #[cfg(test)]
            gamma_stubs: BTreeMap::new(),
            live: None,
            screen_configs: Vec::new(),
            debounce: HotplugDebounce::default(),
            needs_rescan: false,
            lock_retry_at: None,
            start: Instant::now(),
        }
    }

    /// Initialize safe multi-GPU `GpuManager`, attach `udev`, and open initial DRM devices.
    pub(crate) fn attach_devices(
        &mut self,
        udev: UdevBackend,
        screen_configs: Vec<ScreenConfig>,
        handle: &LoopHandle<'static, State>,
        state_outputs: &mut Outputs,
        display: &DisplayHandle,
    ) -> Result<(), Box<dyn Error>> {
        self.screen_configs = screen_configs;
        let initial: Vec<(dev_t, PathBuf)> = udev
            .device_list()
            .map(|(id, path)| (id, path.to_path_buf()))
            .collect();
        let gpu_manager = GpuManager::new(GbmBackend::default())
            .map_err(|err| format!("failed to initialize DRM GPU manager: {err}"))?;
        self.live = Some(DrmDevices {
            gpu_manager,
            gpus: BTreeMap::new(),
        });
        handle
            .insert_source(udev, |event, _, state| {
                if let crate::driver::Driver::Drm(drm) = &mut state.driver {
                    drm.record_udev(event, Instant::now());
                }
            })
            .map_err(|err| err.error)?;
        for (dev_id, path) in initial {
            if let Err(err) = self.open_device(dev_id, &path, handle, state_outputs, display) {
                eprintln!("qtile: skipping DRM device {}: {err}", path.display());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn insert_control_for_test(&mut self, id: OutputId, state: OutputControlState) {
        self.controls.insert(id, state);
    }

    #[cfg(test)]
    pub(crate) fn control(&self, id: OutputId) -> Option<&OutputControlState> {
        self.controls.get(&id)
    }

    #[cfg(test)]
    fn test_crtc_key(id: OutputId) -> CrtcKey {
        let raw = u32::try_from(id.0).unwrap_or(1).max(1);
        let handle =
            crtc::Handle::from(std::num::NonZeroU32::new(raw).unwrap_or(std::num::NonZeroU32::MIN));
        CrtcKey(0, handle)
    }

    #[cfg(test)]
    pub(crate) fn insert_gamma_for_test(
        &mut self,
        id: OutputId,
        mode: gamma::GammaMode,
        stub: gamma::TestGammaStub,
    ) {
        let key = Self::test_crtc_key(id);
        self.gamma.insert(key, OutputGamma::new(mode));
        self.output_crtc.insert(id, key);
        self.gamma_stubs.insert(key, stub);
    }

    #[cfg(test)]
    pub(crate) fn gamma_stub_mut(&mut self, id: OutputId) -> Option<&mut gamma::TestGammaStub> {
        self.gamma_stubs.get_mut(&Self::test_crtc_key(id))
    }

    #[cfg(test)]
    pub(crate) fn flush_gamma_after_vblank_for_test(&mut self, id: OutputId) -> bool {
        let key = Self::test_crtc_key(id);
        self.flush_gamma_crtc(key, true)
    }

    #[cfg(test)]
    pub(crate) fn mark_mode_frame_queued_for_test(&mut self, id: OutputId) {
        if let Some(entry) = self.gamma.get_mut(&Self::test_crtc_key(id)) {
            entry.on_mode_frame_queued();
        }
    }

    #[cfg(test)]
    pub(crate) fn reserved_crtcs(&self, dev_id: dev_t) -> Vec<crtc::Handle> {
        let active = self
            .output_crtc
            .values()
            .filter(|k| k.0 == dev_id)
            .map(|k| k.1);
        reserved_crtcs_for(active, &self.gamma, dev_id)
    }

    fn with_gamma_crtc<R>(
        &mut self,
        key: CrtcKey,
        f: impl FnOnce(&mut OutputGamma, bool, &mut dyn gamma::GammaOps) -> R,
    ) -> Option<R> {
        let active = self.session.is_active();
        let entry = self.gamma.get_mut(&key)?;
        if let Some(live) = self.live.as_ref()
            && let Some((dev, crtc, pending_flip)) = live_crtc_ref(live, key)
        {
            return Some(f(
                entry,
                active && !pending_flip,
                &mut DrmGammaOps(dev, crtc),
            ));
        }
        #[cfg(test)]
        if let Some(stub) = self.gamma_stubs.get_mut(&key) {
            return Some(f(entry, active && !stub.pending_flip, stub));
        }
        None
    }

    fn output_for_crtc(&self, key: CrtcKey) -> Option<OutputId> {
        self.output_crtc
            .iter()
            .find(|(_, k)| **k == key)
            .map(|(&id, _)| id)
    }

    fn prune_detached_gamma(&mut self, key: CrtcKey) {
        if self.output_for_crtc(key).is_none()
            && self.gamma.get(&key).is_some_and(OutputGamma::is_idle)
        {
            self.gamma.remove(&key);
            self.needs_rescan = true;
        }
    }

    fn flush_gamma_crtc(&mut self, key: CrtcKey, after_vblank: bool) -> bool {
        let ok = self
            .with_gamma_crtc(key, |g, can_apply, ops| {
                if !can_apply {
                    true
                } else if after_vblank {
                    g.flush_after_vblank(ops)
                } else {
                    g.flush_ready(ops)
                }
            })
            .unwrap_or(true);
        self.prune_detached_gamma(key);
        ok
    }

    fn drain_flips_for_shutdown(&mut self) {
        if !self.gamma.values().any(OutputGamma::needs_hardware_restore) {
            return;
        }
        let deadline = Instant::now() + FLIP_DRAIN_TIMEOUT;
        if let Some(live) = self.live.as_mut() {
            for gpu in live.gpus.values_mut() {
                drain_pending_flips_until(gpu, deadline);
            }
        }
        #[cfg(test)]
        for stub in self.gamma_stubs.values_mut() {
            stub.drain_flip();
        }
    }

    pub(crate) fn gamma_size(&self, output: OutputId) -> Option<u32> {
        let key = self.output_crtc.get(&output)?;
        self.gamma.get(key).map(OutputGamma::size)
    }

    pub(crate) fn set_gamma(&mut self, output: OutputId, lut: &[u16]) -> Result<(), BackendError> {
        let Some(&key) = self.output_crtc.get(&output) else {
            return Err(BackendError::Unsupported);
        };
        self.with_gamma_crtc(key, |g, ok, ops| g.set(lut, ok, ops))
            .unwrap_or(Err(BackendError::Unsupported))
    }

    pub(crate) fn restore_gamma(&mut self, output: OutputId) {
        if let Some(&key) = self.output_crtc.get(&output) {
            self.with_gamma_crtc(key, |g, ok, ops| {
                let _ = g.restore(ok, !ok, ops);
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn on_output_removed(&mut self, output: OutputId) {
        if let Some(key) = self.output_crtc.remove(&output) {
            self.with_gamma_crtc(key, |g, ok, ops| {
                let _ = g.restore(ok, !ok, ops);
            });
            self.prune_detached_gamma(key);
        }
    }

    pub(crate) fn flush_gamma_for_crtc(
        &mut self,
        dev_id: dev_t,
        crtc: crtc::Handle,
    ) -> Option<OutputId> {
        let key = CrtcKey(dev_id, crtc);
        let out_id = self.output_for_crtc(key);
        (!self.flush_gamma_crtc(key, true))
            .then_some(out_id)
            .flatten()
    }

    pub(crate) fn flush_all_pending_gamma(&mut self) -> Vec<OutputId> {
        let mut failed = Vec::new();
        for key in self.gamma.keys().copied().collect::<Vec<_>>() {
            let out_id = self.output_for_crtc(key);
            if !self.flush_gamma_crtc(key, false)
                && let Some(id) = out_id
            {
                failed.push(id);
            }
        }
        failed
    }

    fn on_vt_leave(&mut self, can_write: bool) {
        for key in self.gamma.keys().copied().collect::<Vec<_>>() {
            self.with_gamma_crtc(key, |g, ok, ops| g.on_vt_leave(can_write && ok, ops));
        }
    }

    fn on_vt_resume(&mut self) {
        for entry in self.gamma.values_mut() {
            entry.on_vt_resume();
        }
    }

    pub(crate) fn change_vt(&mut self, vt: u32) -> Result<(), BackendError> {
        crate::drm::session::validate_vt(vt)?;
        let was_active = self.session.is_active();
        if was_active {
            // Do not drain flips out-of-band here: idle CRTCs restore now and busy CRTCs
            // stay Suspended so normal VBlank completion can restore without hurting other outputs.
            self.on_vt_leave(true);
        }
        let res = self.session.change_vt(vt);
        if res.is_err() && was_active {
            self.on_vt_resume();
            let _ = self.flush_all_pending_gamma();
        }
        res
    }

    /// Drain pending flips with one shared timeout and restore all modified CRTC gamma tables.
    pub(crate) fn shutdown_gamma(&mut self) {
        if !self.session.is_active() {
            return;
        }
        self.drain_flips_for_shutdown();
        for key in self.gamma.keys().copied().collect::<Vec<_>>() {
            // Always attempt a final restore before closing DRM even if flip draining timed out.
            if let Some(Err(err)) =
                self.with_gamma_crtc(key, |g, _, ops| g.restore(true, false, ops))
            {
                eprintln!(
                    "qtile: failed to restore DRM gamma on shutdown for {:?}: {err}",
                    key.1
                );
            }
            self.prune_detached_gamma(key);
        }
    }

    pub(crate) fn set_session_active(&mut self, active: bool) {
        let was_active = self.session.is_active();
        if !active {
            // Smithay 0.7.1 acknowledges seat disable before invoking PauseSession, so a
            // seat-initiated pause while a flip is pending cannot restore gamma until activation.
            self.on_vt_leave(was_active);
        }
        self.session.set_active(active);
        if active && !was_active {
            self.on_vt_resume();
        }
        let Some(live) = self.live.as_mut() else {
            return;
        };
        if !active {
            for gpu in live.gpus.values_mut() {
                gpu.output_mgr.pause();
                for out in gpu.outputs.values_mut() {
                    out.pending_flip = false;
                    out.needs_render = true;
                }
            }
        } else if !was_active {
            for gpu in live.gpus.values_mut() {
                if let Err(err) = gpu.output_mgr.activate(true) {
                    eprintln!("qtile: failed to reactivate DRM device: {err}");
                }
                for out in gpu.outputs.values_mut() {
                    out.pending_flip = false;
                    out.needs_render = true;
                }
            }
            self.needs_rescan = true;
        }
    }

    /// Overlay EDID `(make, model, serial)` onto `OutputInfo` entries emitted to `Core`.
    pub(crate) fn apply_output_meta(&self, infos: &mut [OutputInfo]) {
        for info in infos {
            if let Some(ctrl) = self.controls.get(&info.id) {
                info.make = Some(ctrl.meta.make.clone());
                info.model = Some(ctrl.meta.model.clone());
                info.serial = ctrl.meta.serial.clone();
            }
        }
    }

    pub(crate) fn output_meta(&self, output: OutputId) -> Option<crate::driver::OutputMeta> {
        let c = self.controls.get(&output)?;
        Some(crate::driver::OutputMeta {
            make: c.meta.make.clone(),
            model: c.meta.model.clone(),
            serial: c.meta.serial.clone(),
            physical_mm: c.meta.physical_mm,
            modes: Some(
                c.modes
                    .iter()
                    .map(|m| {
                        (
                            i32::from(m.width),
                            i32::from(m.height),
                            m.refresh_mhz,
                            m.preferred,
                        )
                    })
                    .collect(),
            ),
            adaptive_sync: c.vrr,
        })
    }

    /// Primary render node hook for DMA-BUF feedback (R15).
    #[allow(dead_code)]
    pub(crate) fn primary_render_node(&self) -> Option<DrmNode> {
        self.live
            .as_ref()?
            .gpus
            .values()
            .next()
            .map(|g| g.render_node)
    }

    /// Direct `DrmDevice` + CRTC hook for gamma LUT control (R26).
    #[allow(dead_code)]
    pub(crate) fn with_drm_device<R>(
        &self,
        output: OutputId,
        f: impl FnOnce(&DrmDevice, crtc::Handle) -> R,
    ) -> Option<R> {
        let live = self.live.as_ref()?;
        for gpu in live.gpus.values() {
            if let Some(out) = gpu.outputs.get(&output) {
                return Some(f(gpu.output_mgr.device(), out.crtc));
            }
        }
        None
    }

    pub(crate) fn hotplug_timeout(&self) -> Option<std::time::Duration> {
        if !self.session.is_active() {
            return None;
        }
        let now = Instant::now();
        let debounce = self.debounce.next_timeout(now);
        let lock_retry = self.lock_retry_at.map(|t| t.saturating_duration_since(now));
        match (debounce, lock_retry) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn drain_hotplug_if_active(&mut self, now: Instant) -> Option<connector::HotplugBatch> {
        self.session
            .is_active()
            .then(|| self.debounce.drain_ready(now))
            .flatten()
    }

    pub(crate) fn test_mode(
        &self,
        output: OutputId,
        size: OutputSize,
        refresh: i32,
    ) -> Result<(), BackendError> {
        if refresh <= 0 {
            return Err(BackendError::Failed("refresh rate must be positive".into()));
        }
        let ctrl = self
            .controls
            .get(&output)
            .ok_or_else(|| BackendError::Failed("unknown output".into()))?;
        if ctrl.modes.iter().any(|m| m.matches(size, refresh)) {
            Ok(())
        } else {
            Err(BackendError::Failed("unsupported mode".into()))
        }
    }

    fn with_live_output<R>(
        &mut self,
        output: OutputId,
        f: impl FnOnce(&mut GpuManager<GbmBackend>, &DrmNode, &mut OutputMgr, &mut LiveOutput) -> R,
    ) -> Option<R> {
        let live = self.live.as_mut()?;
        for gpu in live.gpus.values_mut() {
            if let Some(out) = gpu.outputs.get_mut(&output) {
                return Some(f(
                    &mut live.gpu_manager,
                    &gpu.node,
                    &mut gpu.output_mgr,
                    out,
                ));
            }
        }
        None
    }

    pub(crate) fn apply_mode(
        &mut self,
        output: OutputId,
        size: OutputSize,
        refresh: i32,
        outputs: Option<&Outputs>,
    ) -> Result<(), BackendError> {
        self.test_mode(output, size, refresh)?;
        let ctrl = self
            .controls
            .get(&output)
            .ok_or_else(|| BackendError::Failed("unknown output".into()))?;
        let (idx, next_info) = ctrl
            .modes
            .iter()
            .copied()
            .enumerate()
            .find(|(_, m)| m.matches(size, refresh))
            .ok_or_else(|| BackendError::Failed("unsupported mode".into()))?;
        if let Some(res) = self.with_live_output(output, |gm, node, output_mgr, out| {
            let Some(&drm_mode) = out.modes.get(idx) else {
                return Err(BackendError::Failed("missing DRM mode".into()));
            };
            let mut renderer = gm
                .single_renderer(node)
                .map_err(|err| BackendError::Failed(format!("renderer unavailable: {err}")))?;
            let elements: DrmOutputRenderElements<_, SceneElement<_>> =
                DrmOutputRenderElements::new();
            output_mgr
                .use_mode(&out.crtc, drm_mode, &mut renderer, &elements)
                .map_err(|err| BackendError::Failed(format!("modeset failed: {err}")))?;
            if let Some(outs) = outputs
                && let Some(entry) = outs.entries().iter().find(|e| e.id == output)
            {
                entry.output.change_current_state(
                    Some(connector::to_output_mode(&drm_mode)),
                    None,
                    None,
                    None,
                );
            }
            out.needs_render = true;
            Ok(())
        }) {
            res?;
        }
        if let Some(ctrl) = self.controls.get_mut(&output) {
            ctrl.current_mode = next_info;
        }
        if let Some(&key) = self.output_crtc.get(&output)
            && let Some(entry) = self.gamma.get_mut(&key)
        {
            entry.on_mode_changed();
        }
        Ok(())
    }

    pub(crate) fn use_vrr(&mut self, output: OutputId, vrr: bool) -> Result<(), BackendError> {
        let ctrl = self
            .controls
            .get(&output)
            .ok_or_else(|| BackendError::Failed("unknown output".into()))?;
        if vrr && matches!(ctrl.vrr_support, VrrSupport::NotSupported) {
            return Err(BackendError::Failed("VRR not supported".into()));
        }
        if let Some(res) = self.with_live_output(output, |_, _, _, out| {
            out.drm_output
                .with_compositor(|c| c.use_vrr(vrr))
                .map_err(|err| BackendError::Failed(format!("VRR failed: {err}")))?;
            out.needs_render = true;
            Ok(())
        }) {
            res?;
        }
        if let Some(ctrl) = self.controls.get_mut(&output) {
            ctrl.vrr = vrr;
        }
        Ok(())
    }

    pub(crate) fn set_output_power(
        &mut self,
        output: OutputId,
        on: bool,
    ) -> Result<(), BackendError> {
        if !self.controls.contains_key(&output) {
            return Err(BackendError::Failed("unknown output".into()));
        }
        if let Some(res) = self.with_live_output(output, |_, _, _, out| {
            if !on {
                match out.drm_output.with_compositor(|c| c.clear()) {
                    Ok(()) | Err(DrmError::DeviceInactive) => {}
                    Err(err) => {
                        return Err(BackendError::Failed(format!("DPMS off failed: {err}")));
                    }
                }
                out.pending_flip = false;
            } else {
                out.needs_render = true;
            }
            Ok(())
        }) {
            res?;
        }
        if let Some(ctrl) = self.controls.get_mut(&output) {
            ctrl.powered = on;
        }
        Ok(())
    }

    fn record_udev(&mut self, event: UdevEvent, now: Instant) {
        let known = |id: dev_t| self.live.as_ref().is_some_and(|l| l.gpus.contains_key(&id));
        match event {
            UdevEvent::Added { device_id, path } => {
                self.debounce.record_added(device_id, path, now)
            }
            UdevEvent::Changed { device_id } => {
                self.debounce
                    .record_changed(device_id, known(device_id), now);
            }
            UdevEvent::Removed { device_id } => {
                self.debounce
                    .record_removed(device_id, known(device_id), now);
            }
        }
    }

    fn open_device(
        &mut self,
        dev_id: dev_t,
        path: &Path,
        handle: &LoopHandle<'static, State>,
        state_outputs: &mut Outputs,
        display: &DisplayHandle,
    ) -> Result<(), Box<dyn Error>> {
        let node = DrmNode::from_dev_id(dev_id)?;
        if node.ty() != NodeType::Primary {
            return Ok(());
        }
        if self
            .live
            .as_ref()
            .is_some_and(|l| l.gpus.contains_key(&dev_id))
        {
            return Ok(());
        }
        let mut seat = self
            .session
            .seat_session()
            .ok_or("missing libseat session")?;
        let owned = seat
            .open(
                path,
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
            )
            .map_err(|err| format!("libseat open failed: {err}"))?;
        let drm_fd = DrmDeviceFd::new(DeviceFd::from(owned));
        let gbm = GbmDevice::new(drm_fd.clone())?;
        let render_node = node
            .node_with_type(NodeType::Render)
            .and_then(Result::ok)
            .unwrap_or(node);
        let live = self.live.as_mut().ok_or("DRM devices not initialized")?;
        live.gpu_manager.as_mut().add_node(node, gbm.clone())?;
        let init: Result<GpuDevice, Box<dyn Error>> = (|| {
            let formats = {
                let renderer = live.gpu_manager.single_renderer(&node)?;
                Bind::<Dmabuf>::supported_formats(&renderer)
                    .ok_or("GPU renderer reported no DMA-BUF formats")?
            };
            let (drm_device, notifier) = DrmDevice::new(drm_fd, false)?;
            let allocator = GbmAllocator::new(
                gbm.clone(),
                GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
            );
            let exporter = GbmFramebufferExporter::new(gbm.clone(), Some(node));
            let output_mgr = DrmOutputManager::new(
                drm_device,
                allocator,
                exporter,
                Some(gbm),
                [Fourcc::Argb8888, Fourcc::Xrgb8888],
                formats,
            );
            let token = handle
                .insert_source(notifier, move |event, _, state| {
                    handle_drm_event(state, dev_id, event);
                })
                .map_err(|err| err.error)?;
            Ok(GpuDevice {
                node,
                render_node,
                output_mgr,
                outputs: BTreeMap::new(),
                crtc_to_output: HashMap::new(),
                token,
            })
        })();
        let gpu = match init {
            Ok(gpu) => gpu,
            Err(err) => {
                live.gpu_manager.as_mut().remove_node(&node);
                return Err(err);
            }
        };
        live.gpus.insert(dev_id, gpu);
        if self.session.is_active() {
            self.scan_device(dev_id, state_outputs, display);
        } else {
            self.needs_rescan = true;
        }
        Ok(())
    }

    fn remove_device(
        &mut self,
        dev_id: dev_t,
        handle: &LoopHandle<'static, State>,
        state_outputs: &mut Outputs,
        display: &DisplayHandle,
    ) -> Vec<(OutputId, Output)> {
        let Some(live) = self.live.as_mut() else {
            return Vec::new();
        };
        let Some(gpu) = live.gpus.remove(&dev_id) else {
            return Vec::new();
        };
        handle.remove(gpu.token);
        let mut removed = Vec::new();
        for &id in gpu.outputs.keys() {
            self.controls.remove(&id);
            self.output_crtc.remove(&id);
            if let Some(out) = state_outputs.remove(display, id) {
                removed.push((id, out));
            }
        }
        self.gamma.retain(|key, _| key.0 != dev_id);
        live.gpu_manager.as_mut().remove_node(&gpu.node);
        removed
    }

    fn scan_device(
        &mut self,
        dev_id: dev_t,
        state_outputs: &mut Outputs,
        display: &DisplayHandle,
    ) -> (bool, Vec<(OutputId, Output)>) {
        if !self.session.is_active() {
            return (false, Vec::new());
        }
        let Some(live) = self.live.as_mut() else {
            return (false, Vec::new());
        };
        let Some(gpu) = live.gpus.get_mut(&dev_id) else {
            return (false, Vec::new());
        };
        let Ok(res) = gpu.output_mgr.device().resource_handles() else {
            return (false, Vec::new());
        };
        let mut connected = Vec::new();
        for &conn in res.connectors() {
            if let Ok(info) = gpu.output_mgr.device().get_connector(conn, false)
                && info.state() == drm_conn::State::Connected
                && !info.modes().is_empty()
            {
                connected.push(info);
            }
        }
        let mut changed = false;
        let mut removed = Vec::new();
        let stale: Vec<OutputId> = gpu
            .outputs
            .iter()
            .filter(|(_, o)| !connected.iter().any(|c| c.handle() == o.connector))
            .map(|(&id, _)| id)
            .collect();
        for id in stale {
            if let Some(old) = gpu.outputs.remove(&id) {
                self.output_crtc.remove(&id);
                let key = CrtcKey(dev_id, old.crtc);
                if let Some(entry) = self.gamma.get_mut(&key) {
                    let _ = entry.restore(
                        self.session.is_active() && !old.pending_flip,
                        old.pending_flip,
                        &mut DrmGammaOps(gpu.output_mgr.device(), old.crtc),
                    );
                    if entry.is_idle() {
                        self.gamma.remove(&key);
                    }
                }
                gpu.crtc_to_output.remove(&old.crtc);
                self.controls.remove(&id);
                if let Some(out) = state_outputs.remove(display, id) {
                    removed.push((id, out));
                }
                changed = true;
            }
        }
        // Keep detached CRTCs with pending flips or gamma restores reserved until they finish.
        let mut used = reserved_crtcs_for(gpu.crtc_to_output.keys().copied(), &self.gamma, dev_id);
        let mut next_x = state_outputs
            .infos()
            .iter()
            .map(|i| i.rect.x.saturating_add(i.rect.size.dimensions().0))
            .max()
            .unwrap_or(0);
        for info in connected {
            let conn = info.handle();
            if gpu.outputs.values().any(|o| o.connector == conn) {
                continue;
            }
            let encoder_crtcs: Vec<Vec<crtc::Handle>> = info
                .encoders()
                .iter()
                .filter_map(|&e| gpu.output_mgr.device().get_encoder(e).ok())
                .map(|enc| res.filter_crtcs(enc.possible_crtcs()))
                .collect();
            let current_crtc = info
                .current_encoder()
                .and_then(|e| gpu.output_mgr.device().get_encoder(e).ok())
                .and_then(|enc| enc.crtc());
            let Some(crtc) =
                connector::select_crtc(res.crtcs(), &used, &encoder_crtcs, current_crtc)
            else {
                continue;
            };
            let port = connector::format_port_name(info.interface(), info.interface_id());
            let meta = connector::read_edid_meta(
                gpu.output_mgr.device(),
                conn,
                port.clone(),
                info.size().unwrap_or((0, 0)),
            );
            let cfg = connector::screen_config_for(&self.screen_configs, &port);
            let mode_infos: Vec<ModeInfo> = info.modes().iter().map(ModeInfo::from_drm).collect();
            let Some((&drm_mode, &mode_info)) = connector::select_mode_index(&mode_infos, cfg)
                .and_then(|idx| info.modes().get(idx).zip(mode_infos.get(idx)))
            else {
                continue;
            };
            let Some(phys_size) = mode_info.output_size() else {
                continue;
            };
            let scale_f64 = cfg.and_then(|c| c.scale).unwrap_or(1.0);
            let transform = cfg
                .and_then(|c| c.transform)
                .map(connector::to_smithay_transform)
                .unwrap_or(Transform::Normal);
            let location = match (cfg.and_then(|c| c.x), cfg.and_then(|c| c.y)) {
                (Some(x), Some(y)) => (x, y),
                _ => (next_x, 0),
            };
            let scale = if (scale_f64 - scale_f64.round()).abs() < f64::EPSILON
                && scale_f64 >= 1.0
                && scale_f64 <= f64::from(i32::MAX)
            {
                Scale::Integer(scale_f64 as i32)
            } else {
                Scale::Fractional(scale_f64)
            };
            // shortcut: outputs.rs keeps static make/model on wl_output.geometry; OutputInfo carries full EDID fields until outputs.rs takes owned Strings.
            let mut spec = OutputSpec::new(port, "DRM", phys_size);
            spec.refresh = mode_info.refresh_mhz;
            spec.scale = scale;
            spec.transform = transform;
            spec.location = location;
            let out_id = state_outputs.add(display, spec);
            let Some(entry) = state_outputs.entries().iter().find(|e| e.id == out_id) else {
                continue;
            };
            for m in info.modes() {
                entry.output.add_mode(connector::to_output_mode(m));
            }
            let output_mode = connector::to_output_mode(&drm_mode);
            let preferred_mode = info
                .modes()
                .iter()
                .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
                .map(connector::to_output_mode)
                .unwrap_or(output_mode);
            entry.output.set_preferred(preferred_mode);
            entry.output.change_current_state(
                Some(output_mode),
                Some(transform),
                Some(scale),
                Some(location.into()),
            );
            let Ok(mut renderer) = live.gpu_manager.single_renderer(&gpu.node) else {
                state_outputs.remove(display, out_id);
                continue;
            };
            let elements: DrmOutputRenderElements<_, SceneElement<_>> =
                DrmOutputRenderElements::new();
            let drm_output = match gpu.output_mgr.initialize_output(
                crtc,
                drm_mode,
                &[conn],
                &entry.output,
                None,
                &mut renderer,
                &elements,
            ) {
                Ok(out) => out,
                Err(err) => {
                    eprintln!("qtile: failed to initialize DRM output {crtc:?}: {err}");
                    state_outputs.remove(display, out_id);
                    continue;
                }
            };
            let vrr_support = drm_output
                .with_compositor(|c| c.vrr_supported(conn))
                .unwrap_or(VrrSupport::NotSupported);
            self.controls.insert(
                out_id,
                OutputControlState {
                    meta,
                    modes: mode_infos,
                    current_mode: mode_info,
                    vrr_support,
                    vrr: false,
                    powered: true,
                },
            );
            used.push(crtc);
            let log_w = crate::outputs::logical_size(phys_size, scale_f64, transform)
                .unwrap_or(phys_size)
                .dimensions()
                .0;
            next_x = next_x.max(location.0.saturating_add(log_w));
            let gamma_key = CrtcKey(dev_id, crtc);
            if let Some(mode) = gamma::probe_mode(gpu.output_mgr.device(), crtc) {
                self.gamma.insert(gamma_key, OutputGamma::new(mode));
                self.output_crtc.insert(out_id, gamma_key);
            }
            gpu.crtc_to_output.insert(crtc, out_id);
            gpu.outputs.insert(
                out_id,
                LiveOutput {
                    connector: conn,
                    crtc,
                    drm_output,
                    scene: Scene::with_output(phys_size, location, scale_f64, transform),
                    modes: info.modes().to_vec(),
                    pending_flip: false,
                    needs_render: true,
                    last_states: None,
                    last_locked: None,
                },
            );
            changed = true;
        }
        (changed, removed)
    }

    pub(crate) fn on_vblank(
        &mut self,
        dev_id: dev_t,
        crtc: crtc::Handle,
        windows: &Windows,
        currently_locked: bool,
    ) -> Option<OutputId> {
        let live = self.live.as_mut()?;
        let gpu = live.gpus.get_mut(&dev_id)?;
        let &out_id = gpu.crtc_to_output.get(&crtc)?;
        let out = gpu.outputs.get_mut(&out_id)?;
        match out.drm_output.frame_submitted() {
            Ok(_) => {
                out.pending_flip = false;
                let locked = out.last_locked.take();
                if let Some(shown) = out.last_states.take() {
                    if let Some(lock_surface) = locked {
                        if let Some(surf) = lock_surface {
                            render::send_lock_frames(&surf, &shown, self.start.elapsed());
                        }
                        return Some(out_id);
                    }
                    if !currently_locked {
                        render::send_frames(windows, None, &shown, self.start.elapsed());
                    }
                }
                None
            }
            Err(FrameError::DrmError(DrmError::DeviceInactive)) => {
                out.pending_flip = false;
                out.last_locked = None;
                out.needs_render = true;
                None
            }
            Err(err) => {
                eprintln!("qtile: DRM vblank error on {crtc:?}: {err}");
                out.pending_flip = false;
                out.last_locked = None;
                out.drm_output.reset_buffers();
                out.needs_render = true;
                if currently_locked {
                    self.lock_retry_at = Some(Instant::now() + LOCK_RETRY_DELAY);
                }
                None
            }
        }
    }

    pub(crate) fn render_dirty(
        &mut self,
        outputs: &Outputs,
        windows: &Windows,
        lock_state: LockState,
        session_lock: &SessionLock,
        dirty: &mut bool,
    ) -> Vec<OutputId> {
        let mut presented = Vec::new();
        if !self.session.is_active() {
            return presented;
        }
        let Some(live) = self.live.as_mut() else {
            self.lock_retry_at = None;
            return presented;
        };
        let global_dirty = std::mem::take(dirty);
        let elapsed = self.start.elapsed();
        let mut retry_lock = false;
        for (&dev_id, gpu) in &mut live.gpus {
            for (&out_id, out) in &mut gpu.outputs {
                if global_dirty {
                    out.needs_render = true;
                }
                let powered = self.controls.get(&out_id).is_some_and(|c| c.powered);
                if !powered {
                    if lock_state == LockState::Locked {
                        presented.push(out_id);
                    }
                    continue;
                }
                if out.pending_flip || !out.needs_render {
                    continue;
                }
                let Some(entry) = outputs.entries().iter().find(|e| e.id == out_id) else {
                    continue;
                };
                if let Some(mode) = entry.output.current_mode()
                    && let Some(size) = OutputSize::new(mode.size.w, mode.size.h)
                {
                    let loc = entry.output.current_location();
                    out.scene.set_output_state(
                        size,
                        (loc.x, loc.y),
                        entry.output.current_scale().fractional_scale(),
                        entry.output.current_transform(),
                    );
                }
                let mut renderer = match live.gpu_manager.single_renderer(&gpu.node) {
                    Ok(r) => r,
                    Err(err) => {
                        eprintln!("qtile: DRM renderer error: {err}");
                        if lock_state != LockState::Unlocked {
                            out.needs_render = true;
                            retry_lock = true;
                        }
                        continue;
                    }
                };
                let lock = session_lock::lock_view(lock_state, session_lock, out_id);
                let is_locked = lock.is_some();
                let lock_surface = match lock {
                    Some(render::LockView::Locked(s)) => s.cloned(),
                    _ => None,
                };
                let (elements, clear_color) =
                    out.scene
                        .build_elements(&mut renderer, windows, lock, |_, _| true);
                let result = out.drm_output.render_frame(
                    &mut renderer,
                    &elements,
                    clear_color,
                    FrameFlags::DEFAULT,
                );
                let (is_empty, states) = match result {
                    Ok(frame) => {
                        let empty = frame.is_empty;
                        let states = frame.states.clone();
                        if frame.needs_sync()
                            && let PrimaryPlaneElement::Swapchain(elem) = &frame.primary_element
                        {
                            let _ = elem.sync.wait();
                        }
                        drop(frame);
                        (empty, states)
                    }
                    Err(RenderFrameError::PrepareFrame(FrameError::EmptyFrame)) => {
                        out.needs_render = false;
                        if let Some(entry) = self.gamma.get_mut(&CrtcKey(dev_id, out.crtc)) {
                            entry.on_mode_frame_empty();
                        }
                        if is_locked {
                            presented.push(out_id);
                        }
                        continue;
                    }
                    Err(RenderFrameError::PrepareFrame(FrameError::DrmError(
                        DrmError::DeviceInactive,
                    ))) => continue,
                    Err(err) => {
                        eprintln!("qtile: DRM render error on {:?}: {err}", out.crtc);
                        out.needs_render = is_locked;
                        if is_locked {
                            retry_lock = true;
                        }
                        out.drm_output.reset_buffers();
                        continue;
                    }
                };
                if is_empty {
                    out.needs_render = false;
                    if let Some(entry) = self.gamma.get_mut(&CrtcKey(dev_id, out.crtc)) {
                        entry.on_mode_frame_empty();
                    }
                    if is_locked {
                        presented.push(out_id);
                        if let Some(surf) = lock_surface {
                            render::send_lock_frames(&surf, &states, elapsed);
                        }
                    } else {
                        render::send_frames(windows, None, &states, elapsed);
                    }
                    continue;
                }
                match out.drm_output.queue_frame(()) {
                    Ok(()) => {
                        out.pending_flip = true;
                        out.needs_render = false;
                        out.last_states = Some(states);
                        out.last_locked = is_locked.then_some(lock_surface);
                        if let Some(entry) = self.gamma.get_mut(&CrtcKey(dev_id, out.crtc)) {
                            entry.on_mode_frame_queued();
                        }
                    }
                    Err(FrameError::EmptyFrame) => {
                        out.needs_render = false;
                        if let Some(entry) = self.gamma.get_mut(&CrtcKey(dev_id, out.crtc)) {
                            entry.on_mode_frame_empty();
                        }
                        if is_locked {
                            presented.push(out_id);
                            if let Some(surf) = lock_surface {
                                render::send_lock_frames(&surf, &states, elapsed);
                            }
                        } else {
                            render::send_frames(windows, None, &states, elapsed);
                        }
                    }
                    Err(FrameError::DrmError(DrmError::DeviceInactive)) => {
                        out.pending_flip = false;
                    }
                    Err(err) => {
                        eprintln!("qtile: DRM queue error on {:?}: {err}", out.crtc);
                        out.pending_flip = false;
                        out.needs_render = is_locked;
                        if is_locked {
                            retry_lock = true;
                        }
                        out.drm_output.reset_buffers();
                    }
                }
            }
        }
        self.lock_retry_at = retry_lock.then(|| Instant::now() + LOCK_RETRY_DELAY);
        presented
    }
}

fn reserved_crtcs_for(
    active: impl IntoIterator<Item = crtc::Handle>,
    gamma: &BTreeMap<CrtcKey, OutputGamma>,
    dev_id: dev_t,
) -> Vec<crtc::Handle> {
    let mut used: Vec<crtc::Handle> = active.into_iter().collect();
    for key in gamma.keys() {
        if key.0 == dev_id && !used.contains(&key.1) {
            used.push(key.1);
        }
    }
    used
}

fn live_crtc_ref(live: &DrmDevices, key: CrtcKey) -> Option<(&DrmDevice, crtc::Handle, bool)> {
    let gpu = live.gpus.get(&key.0)?;
    let pending_flip = gpu
        .crtc_to_output
        .get(&key.1)
        .and_then(|id| gpu.outputs.get(id))
        .is_some_and(|o| o.pending_flip);
    Some((gpu.output_mgr.device(), key.1, pending_flip))
}

fn drain_pending_flips_until(gpu: &mut GpuDevice, deadline: Instant) {
    while gpu.outputs.values().any(|o| o.pending_flip) {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let ts = rustix::event::Timespec {
            tv_sec: i64::try_from(rem.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(rem.subsec_nanos()),
        };
        let mut fds = [rustix::event::PollFd::new(
            gpu.output_mgr.device(),
            rustix::event::PollFlags::IN,
        )];
        match rustix::event::poll(&mut fds, Some(&ts)) {
            Ok(0) => break,
            Ok(_) => {
                let Ok(events) = gpu.output_mgr.device().receive_events() else {
                    break;
                };
                for ev in events {
                    if let DrmControlEvent::PageFlip(pf) = ev
                        && let Some(&out_id) = gpu.crtc_to_output.get(&pf.crtc)
                        && let Some(out) = gpu.outputs.get_mut(&out_id)
                    {
                        let _ = out.drm_output.frame_submitted();
                        out.pending_flip = false;
                        out.last_locked = None;
                        out.last_states = None;
                    }
                }
            }
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => break,
        }
    }
}

fn handle_drm_event(state: &mut State, dev_id: dev_t, event: DrmEvent) {
    match event {
        DrmEvent::VBlank(crtc) => {
            let currently_locked = state.core.is_locked();
            let (locked_out, gamma_failed) =
                if let crate::driver::Driver::Drm(drm) = &mut state.driver {
                    let locked = drm.on_vblank(dev_id, crtc, &state.windows, currently_locked);
                    (locked, drm.flush_gamma_for_crtc(dev_id, crtc))
                } else {
                    (None, None)
                };
            if let Some(out_id) = gamma_failed {
                state.proto.gamma_control.fail_output(out_id);
            }
            if let Some(out_id) = locked_out {
                session_lock::mark_presented(state, out_id);
            }
        }
        DrmEvent::Error(DrmError::DeviceInactive) => {}
        DrmEvent::Error(err) => eprintln!("qtile: DRM device error: {err}"),
    }
}

/// Apply pending VT-resume rescans, ready hotplug batches, and render dirty DRM outputs.
pub(crate) fn post_dispatch(state: &mut State, handle: &LoopHandle<'static, State>) {
    let mut sync = false;
    let mut removed = Vec::new();
    if let crate::driver::Driver::Drm(drm) = &mut state.driver
        && drm.session.is_active()
    {
        if std::mem::take(&mut drm.needs_rescan) {
            let ids: Vec<dev_t> = drm
                .live
                .as_ref()
                .map(|l| l.gpus.keys().copied().collect())
                .unwrap_or_default();
            for id in ids {
                let (changed, gone) = drm.scan_device(id, &mut state.outputs, &state.display);
                sync |= changed;
                removed.extend(gone);
            }
        }
        if let Some(batch) = drm.drain_hotplug_if_active(Instant::now()) {
            for id in batch.removed {
                let gone = drm.remove_device(id, handle, &mut state.outputs, &state.display);
                sync |= !gone.is_empty();
                removed.extend(gone);
            }
            for (id, path) in batch.added {
                if let Err(err) =
                    drm.open_device(id, &path, handle, &mut state.outputs, &state.display)
                {
                    eprintln!("qtile: failed to add DRM device {}: {err}", path.display());
                } else {
                    sync = true;
                }
            }
            for id in batch.changed {
                let (changed, gone) = drm.scan_device(id, &mut state.outputs, &state.display);
                sync |= changed;
                removed.extend(gone);
            }
        }
    }
    if !removed.is_empty() {
        for (id, out) in &removed {
            state.proto.on_output_removed(*id);
            crate::proto::layer_shell::on_output_removed(state, *id, out);
        }
        for toplevel in state.xdg.toplevel_surfaces() {
            smithay::wayland::compositor::with_surface_tree_downward(
                toplevel.wl_surface(),
                (),
                |_, _, &()| smithay::wayland::compositor::TraversalAction::DoChildren(()),
                |surface, _, &()| {
                    for (_, out) in &removed {
                        out.leave(surface);
                    }
                },
                |_, _, &()| true,
            );
        }
    }
    if sync {
        state.sync_outputs();
    }
    let gamma_failed = if let crate::driver::Driver::Drm(drm) = &mut state.driver {
        drm.flush_all_pending_gamma()
    } else {
        Vec::new()
    };
    for out_id in gamma_failed {
        state.proto.gamma_control.fail_output(out_id);
    }
    let presented = if let crate::driver::Driver::Drm(drm) = &mut state.driver {
        drm.render_dirty(
            &state.outputs,
            &state.windows,
            state.core.lock_state(),
            &state.proto.session_lock,
            &mut state.dirty,
        )
    } else {
        Vec::new()
    };
    for out_id in presented {
        session_lock::mark_presented(state, out_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::Driver;

    #[test]
    fn tracks_drm_mode_vrr_dpms_and_zero_connector_fallback() -> Result<(), Box<dyn Error>> {
        let m60 = ModeInfo {
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            preferred: true,
        };
        let m120 = ModeInfo {
            width: 1920,
            height: 1080,
            refresh_mhz: 120_000,
            preferred: false,
        };
        let size = OutputSize::new(1920, 1080).ok_or("invalid size")?;
        let mut drm = DrmDriver::new(DrmSession::stub_for_test(true));
        let id = OutputId(7);
        drm.insert_control_for_test(
            id,
            OutputControlState {
                meta: ConnectorMeta {
                    port: "eDP-1".into(),
                    make: "SAM".into(),
                    model: "Panel".into(),
                    serial: Some("SN1".into()),
                    physical_mm: (300, 170),
                },
                modes: vec![m60, m120],
                current_mode: m60,
                vrr_support: VrrSupport::Supported,
                vrr: false,
                powered: true,
            },
        );
        let mut driver = Driver::Drm(Box::new(drm));
        assert!(driver.test_mode(id, size, 120_000).is_ok());
        assert!(matches!(
            driver.test_mode(id, size, 0),
            Err(BackendError::Failed(_))
        ));
        assert!(matches!(
            driver.test_mode(id, size, 75_000),
            Err(BackendError::Failed(_))
        ));
        driver.apply_mode(id, size, 120_000)?;
        driver.use_vrr(id, true)?;
        driver.set_output_power(id, false)?;
        if let Driver::Drm(ref d) = driver {
            let ctrl = d.control(id).ok_or("missing control")?;
            assert_eq!(ctrl.current_mode, m120);
            assert!(ctrl.vrr && !ctrl.powered);
            let mut infos = vec![OutputInfo {
                id,
                port: Some("eDP-1".into()),
                make: Some("Qtile".into()),
                model: Some("DRM".into()),
                serial: None,
                rect: qtile_core::Rect { x: 0, y: 0, size },
                reserved: qtile_core::Struts::default(),
            }];
            d.apply_output_meta(&mut infos);
            let info = infos.first().ok_or("missing info")?;
            assert_eq!(
                (
                    info.make.as_deref(),
                    info.model.as_deref(),
                    info.serial.as_deref()
                ),
                (Some("SAM"), Some("Panel"), Some("SN1"))
            );
        }
        driver.set_output_power(id, true)?;
        driver.set_session_active(false);
        assert!(!driver.session_active());
        // Zero-connector fallback: Core keeps 1 screen even when DRM exposes 0 outputs.
        let mut core = qtile_core::Core::new(size);
        let _ = core.handle(qtile_core::Event::SyncOutputs(Vec::new()));
        let out = core.dispatch(
            &qtile_core::command::Target::Root,
            "get_screens",
            &[],
            &qtile_core::command::Map::new(),
            false,
        )?;
        assert_eq!(out.value.as_array().ok_or("expected array")?.len(), 1);
        Ok(())
    }

    #[test]
    fn suppresses_hotplug_timeout_and_drain_while_inactive() -> Result<(), Box<dyn Error>> {
        let mut drm = DrmDriver::new(DrmSession::stub_for_test(false));
        let t0 = Instant::now();
        let path = PathBuf::from("/dev/dri/card1");
        drm.record_udev(
            UdevEvent::Added {
                device_id: 42,
                path: path.clone(),
            },
            t0,
        );
        let later = t0 + connector::HOTPLUG_DEBOUNCE + std::time::Duration::from_millis(10);
        assert_eq!(drm.hotplug_timeout(), None);
        assert_eq!(drm.drain_hotplug_if_active(later), None);

        drm.set_session_active(true);
        assert!(drm.hotplug_timeout().is_some());
        let batch = drm
            .drain_hotplug_if_active(later)
            .ok_or("expected queued hotplug batch after activation")?;
        assert_eq!(batch.added, vec![(42, path)]);
        assert!(batch.removed.is_empty() && batch.changed.is_empty());
        Ok(())
    }

    #[test]
    fn schedules_bounded_lock_retry_timeout_only_while_active() {
        let mut drm = DrmDriver::new(DrmSession::stub_for_test(false));
        drm.lock_retry_at = Some(Instant::now() + LOCK_RETRY_DELAY);
        assert_eq!(drm.hotplug_timeout(), None);
        drm.set_session_active(true);
        assert!(drm.hotplug_timeout().is_some_and(|d| d <= LOCK_RETRY_DELAY));
    }

    #[test]
    fn unplug_and_vt_switch_preserve_other_monitor_flips_reserve_crtc_and_retry_shutdown_restore()
    -> Result<(), Box<dyn Error>> {
        let mut drm = DrmDriver::new(DrmSession::stub_for_test(true));
        let out_a = OutputId(1);
        let out_b = OutputId(2);
        let crtc_a = DrmDriver::test_crtc_key(out_a).1;
        let crtc_b = DrmDriver::test_crtc_key(out_b).1;
        drm.insert_gamma_for_test(
            out_a,
            gamma::GammaMode::Legacy { size: 4 },
            gamma::TestGammaStub::new(4),
        );
        drm.insert_gamma_for_test(
            out_b,
            gamma::GammaMode::Legacy { size: 4 },
            gamma::TestGammaStub::new(4),
        );
        let orig = gamma::identity_lut(4);
        let warm = vec![10u16; 12];
        let warm_b = vec![22u16; 12];
        drm.set_gamma(out_a, &warm)?;
        drm.gamma_stub_mut(out_a).ok_or("a")?.pending_flip = true;
        drm.gamma_stub_mut(out_b).ok_or("b")?.pending_flip = true;
        drm.set_gamma(out_b, &warm_b)?;

        // Point 1: VT switch does not steal output B's pending flip out-of-band.
        drm.change_vt(2)?;
        assert!(drm.gamma_stub_mut(out_b).ok_or("b")?.pending_flip);
        drm.set_session_active(false);
        drm.set_session_active(true);

        // Point 3: unplugging output A while its flip is pending keeps its CRTC reserved.
        drm.on_output_removed(out_a);
        let reserved = drm.reserved_crtcs(0);
        assert!(reserved.contains(&crtc_a) && reserved.contains(&crtc_b));
        assert_eq!(
            connector::select_crtc(&[crtc_a, crtc_b], &reserved, &[vec![crtc_a, crtc_b]], None),
            None
        );
        // flush_ready must not restore A while wait_flip is still true.
        assert!(drm.flush_all_pending_gamma().is_empty());
        assert!(drm.reserved_crtcs(0).contains(&crtc_a));
        // Normal VBlank completion restores A and releases its CRTC reservation.
        drm.gamma_stub_mut(out_a).ok_or("a")?.pending_flip = false;
        assert!(drm.flush_gamma_after_vblank_for_test(out_a));
        assert_eq!(drm.gamma_stub_mut(out_a).ok_or("a")?.current, orig);
        assert!(!drm.reserved_crtcs(0).contains(&crtc_a));

        // Output B still completes its own flip normally and applies warm_b.
        drm.gamma_stub_mut(out_b).ok_or("b")?.pending_flip = false;
        assert!(drm.flush_gamma_after_vblank_for_test(out_b));
        assert_eq!(drm.gamma_stub_mut(out_b).ok_or("b")?.current, warm_b);

        // Point 4: shutdown retries restore once even if flip draining times out.
        {
            let stub_b = drm.gamma_stub_mut(out_b).ok_or("b")?;
            stub_b.pending_flip = true;
            stub_b.block_drain_flip = true;
        }
        drm.shutdown_gamma();
        assert_eq!(drm.gamma_stub_mut(out_b).ok_or("b")?.current, orig);
        Ok(())
    }
}
