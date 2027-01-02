//! Internal display driver seam and `qtile_core::Backend` impl for `State`.

use crate::{display::State, input, outputs::ManagedOutput, xdg};
use qtile_core::{Backend, BackendError, Capabilities, Effect, OutputId, OutputInfo, OutputSize};
use smithay::utils::Point;
use std::slice;

pub(crate) const MIN_HEADLESS_REFRESH_MHZ: i32 = 1_000;
pub(crate) const MAX_HEADLESS_REFRESH_MHZ: i32 = 1_000_000;

/// Single metadata and mode query snapshot exposed to output protocols.
#[derive(Debug, Clone)]
pub(crate) struct OutputMeta {
    pub(crate) make: String,
    pub(crate) model: String,
    pub(crate) serial: Option<String>,
    pub(crate) physical_mm: (u32, u32),
    pub(crate) modes: Option<Vec<(i32, i32, i32, bool)>>,
    pub(crate) adaptive_sync: bool,
}

#[derive(Debug, Default)]
pub(crate) struct HeadlessDriver {
    #[cfg(test)]
    fail_mode_for: Option<OutputId>,
    #[cfg(test)]
    fail_power_for: Option<(OutputId, bool)>,
    #[cfg(test)]
    last_modes: std::collections::BTreeMap<OutputId, (OutputSize, i32)>,
}

/// Internal mode driver so protocol handlers never branch on backend mode.
#[derive(Debug)]
pub(crate) enum Driver {
    Headless(HeadlessDriver),
    Nested,
    #[cfg(feature = "drm")]
    Drm(Box<crate::drm::device::DrmDriver>),
}

impl Driver {
    pub(crate) fn headless() -> Self {
        Self::Headless(HeadlessDriver::default())
    }

    #[cfg(test)]
    pub(crate) fn set_headless_fail_mode(&mut self, id: Option<OutputId>) {
        if let Self::Headless(h) = self {
            h.fail_mode_for = id;
        }
    }

    #[cfg(test)]
    pub(crate) fn set_headless_fail_power(&mut self, target: Option<(OutputId, bool)>) {
        if let Self::Headless(h) = self {
            h.fail_power_for = target;
        }
    }

    #[cfg(test)]
    pub(crate) fn last_headless_mode(&self, id: OutputId) -> Option<(OutputSize, i32)> {
        match self {
            Self::Headless(h) => h.last_modes.get(&id).copied(),
            _ => None,
        }
    }
    pub(crate) fn name(&self) -> &'static str {
        "wayland"
    }

    pub(crate) fn capabilities(&self) -> Capabilities {
        #[cfg(feature = "drm")]
        let drm = matches!(self, Self::Drm(_));
        #[cfg(not(feature = "drm"))]
        let drm = false;
        Capabilities {
            supports_restart: false,
            owns_clients: true,
            borders: true,
            wallpaper: true,
            pointer_grab: false,
            clear_focus: true,
            output_control: drm,
            session_lock: true,
            vt_switch: drm,
            workspace_export: true,
        }
    }

    pub(crate) fn session_active(&self) -> bool {
        match self {
            Self::Headless(_) | Self::Nested => true,
            #[cfg(feature = "drm")]
            Self::Drm(drm) => drm.session.is_active(),
        }
    }

    #[cfg(feature = "drm")]
    pub(crate) fn set_session_active(&mut self, active: bool) {
        if let Self::Drm(drm) = self {
            drm.set_session_active(active);
        }
    }

    pub(crate) fn apply_output_meta(&self, infos: &mut [OutputInfo]) {
        #[cfg(feature = "drm")]
        if let Self::Drm(drm) = self {
            drm.apply_output_meta(infos);
        }
        #[cfg(not(feature = "drm"))]
        let _ = infos;
    }

    #[cfg(feature = "drm")]
    pub(crate) fn hotplug_timeout(&self) -> Option<std::time::Duration> {
        match self {
            Self::Drm(drm) => drm.hotplug_timeout(),
            _ => None,
        }
    }

    pub(crate) fn output_meta(&self, entry: &ManagedOutput) -> OutputMeta {
        #[cfg(feature = "drm")]
        if let Self::Drm(drm) = self
            && let Some(meta) = drm.output_meta(entry.id)
        {
            return meta;
        }
        let (make, model, serial) = entry.meta();
        OutputMeta {
            make: make.to_owned(),
            model: model.to_owned(),
            serial: serial.map(str::to_owned),
            physical_mm: (0, 0),
            modes: None,
            adaptive_sync: false,
        }
    }

    pub(crate) fn supports_output_management(&self) -> bool {
        // shortcut: DRM changes need an atomic test and a check on real hardware, see card R22b
        matches!(self, Self::Headless(_))
    }

    pub(crate) fn resolve_mode(
        &self,
        _output: OutputId,
        _size: OutputSize,
        refresh: i32,
        fallback_refresh: i32,
    ) -> Result<i32, BackendError> {
        // shortcut: headless uses a fixed 16 ms frame timer; pace per-output refresh when variable headless timing is needed.
        match self {
            Self::Headless(_) if refresh == 0 => Ok(if fallback_refresh > 0 {
                fallback_refresh
            } else {
                crate::outputs::DEFAULT_REFRESH_MHZ
            }),
            Self::Headless(_)
                if (MIN_HEADLESS_REFRESH_MHZ..=MAX_HEADLESS_REFRESH_MHZ).contains(&refresh) =>
            {
                Ok(refresh)
            }
            Self::Headless(_) => Err(BackendError::Failed("unsupported refresh rate".into())),
            _ => Err(BackendError::Unsupported),
        }
    }

    pub(crate) fn test_vrr(&self, _output: OutputId, vrr: bool) -> Result<(), BackendError> {
        match self {
            Self::Headless(_) if !vrr => Ok(()),
            _ => Err(BackendError::Unsupported),
        }
    }

    #[cfg_attr(not(feature = "drm"), allow(unused_variables))]
    pub(crate) fn use_vrr(&mut self, output: OutputId, vrr: bool) -> Result<(), BackendError> {
        match self {
            Self::Headless(_) if !vrr => Ok(()),
            Self::Headless(_) | Self::Nested => Err(BackendError::Unsupported),
            #[cfg(feature = "drm")]
            Self::Drm(drm) => drm.use_vrr(output, vrr),
        }
    }

    #[cfg_attr(not(feature = "drm"), allow(unused_variables))]
    pub(crate) fn test_mode(
        &self,
        output: OutputId,
        size: OutputSize,
        refresh: i32,
    ) -> Result<(), BackendError> {
        match self {
            Self::Headless(_)
                if (MIN_HEADLESS_REFRESH_MHZ..=MAX_HEADLESS_REFRESH_MHZ).contains(&refresh) =>
            {
                Ok(())
            }
            Self::Headless(_) => Err(BackendError::Failed("unsupported refresh rate".into())),
            Self::Nested => Err(BackendError::Unsupported),
            #[cfg(feature = "drm")]
            Self::Drm(drm) => drm.test_mode(output, size, refresh),
        }
    }

    pub(crate) fn apply_mode(
        &mut self,
        output: OutputId,
        size: OutputSize,
        refresh: i32,
    ) -> Result<(), BackendError> {
        match self {
            #[cfg(test)]
            Self::Headless(h) if h.fail_mode_for == Some(output) => Err(BackendError::Failed(
                "injected headless mode failure".into(),
            )),
            #[cfg(test)]
            Self::Headless(_) => {
                self.test_mode(output, size, refresh)?;
                if let Self::Headless(h) = self {
                    h.last_modes.insert(output, (size, refresh));
                }
                Ok(())
            }
            #[cfg(feature = "drm")]
            Self::Drm(drm) => drm.apply_mode(output, size, refresh, None),
            _ => self.test_mode(output, size, refresh),
        }
    }

    pub(crate) fn supports_output_power(&self) -> bool {
        match self {
            Self::Headless(_) => true,
            #[cfg(feature = "drm")]
            Self::Drm(_) => true,
            Self::Nested => false,
        }
    }

    #[cfg_attr(not(feature = "drm"), allow(unused_variables))]
    pub(crate) fn set_output_power(
        &mut self,
        output: OutputId,
        on: bool,
    ) -> Result<(), BackendError> {
        match self {
            #[cfg(test)]
            Self::Headless(h) if h.fail_power_for == Some((output, on)) => Err(
                BackendError::Failed("injected headless power failure".into()),
            ),
            Self::Headless(_) => Ok(()),
            Self::Nested => Err(BackendError::Unsupported),
            #[cfg(feature = "drm")]
            Self::Drm(drm) => drm.set_output_power(output, on),
        }
    }

    #[cfg_attr(not(feature = "drm"), allow(unused_variables))]
    pub(crate) fn gamma_size(&self, output: OutputId) -> Option<u32> {
        match self {
            Self::Headless(_) | Self::Nested => None,
            #[cfg(feature = "drm")]
            Self::Drm(drm) => drm.gamma_size(output),
        }
    }

    #[cfg_attr(not(feature = "drm"), allow(unused_variables))]
    pub(crate) fn set_gamma(&mut self, output: OutputId, lut: &[u16]) -> Result<(), BackendError> {
        match self {
            Self::Headless(_) | Self::Nested => Err(BackendError::Unsupported),
            #[cfg(feature = "drm")]
            Self::Drm(drm) => drm.set_gamma(output, lut),
        }
    }

    #[cfg_attr(not(feature = "drm"), allow(unused_variables))]
    pub(crate) fn restore_gamma(&mut self, output: OutputId) {
        #[cfg(feature = "drm")]
        if let Self::Drm(drm) = self {
            drm.restore_gamma(output);
        }
    }

    #[cfg(test)]
    #[cfg_attr(not(feature = "drm"), allow(unused_variables))]
    pub(crate) fn on_output_removed(&mut self, output: OutputId) {
        #[cfg(feature = "drm")]
        if let Self::Drm(drm) = self {
            drm.on_output_removed(output);
        }
    }

    #[cfg(feature = "drm")]
    pub(crate) fn shutdown_gamma(&mut self) {
        if let Self::Drm(drm) = self {
            drm.shutdown_gamma();
        }
    }

    pub(crate) fn request_render(&mut self, dirty: &mut bool) -> Result<(), BackendError> {
        *dirty = true;
        Ok(())
    }

    #[cfg_attr(not(feature = "drm"), allow(unused_variables))]
    pub(crate) fn change_vt(&mut self, vt: u32) -> Result<(), BackendError> {
        match self {
            Self::Headless(_) | Self::Nested => Err(BackendError::Unsupported),
            #[cfg(feature = "drm")]
            Self::Drm(drm) => drm.change_vt(vt),
        }
    }
}

impl Backend for State {
    fn name(&self) -> &'static str {
        self.driver.name()
    }

    fn display_name(&self) -> &str {
        self.display_name()
    }

    fn capabilities(&self) -> Capabilities {
        self.driver.capabilities()
    }

    fn outputs(&self) -> Vec<OutputInfo> {
        let mut infos = self.outputs.infos();
        self.driver.apply_output_meta(&mut infos);
        infos
    }

    fn apply(&mut self, effect: &Effect) -> Result<(), BackendError> {
        match effect {
            Effect::ReloadConfig => Ok(()),
            Effect::WarpPointer { x, y } => {
                input::pointer::warp(self, Point::from((f64::from(*x), f64::from(*y))));
                Ok(())
            }
            Effect::Hide(_) | Effect::Show(_, _) | Effect::Place(_, _) => {
                xdg::apply(self, slice::from_ref(effect));
                self.sync_surface_outputs();
                self.driver.request_render(&mut self.dirty)
            }
            Effect::Raise(_) | Effect::Focus(_) => {
                xdg::apply(self, slice::from_ref(effect));
                self.driver.request_render(&mut self.dirty)
            }
            Effect::SyncWorkspaces => {
                self.sync_workspaces();
                Ok(())
            }
            Effect::ChangeVt(vt) => self.driver.change_vt(*vt),
            Effect::SetIdleInhibited(_) | Effect::SetIdleTimers(_) => {
                crate::proto::idle::apply(self, effect);
                Ok(())
            }
            Effect::Shutdown => Err(BackendError::Unsupported),
            Effect::Close(id) => crate::proto::foreign_toplevel::send_close(self, *id),
            Effect::SyncToplevel(id) => {
                crate::proto::foreign_toplevel::sync_toplevel(self, *id);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::tests::setup_with;
    use qtile_core::{Core, OutputSize};

    #[test]
    fn backend_impl_and_driver_hooks_behave_per_mode() -> Result<(), Box<dyn std::error::Error>> {
        let size = OutputSize::new(800, 600).ok_or("invalid size")?;
        let (_display, mut state) = setup_with(Core::new(size), None);
        assert_eq!(Backend::name(&state), "wayland");
        assert_eq!(Backend::display_name(&state), "qtile-1");
        let caps = Backend::capabilities(&state);
        assert!(!caps.supports_restart && caps.owns_clients && !caps.vt_switch);
        assert!(caps.workspace_export);
        assert_eq!(Backend::outputs(&state).len(), 1);
        state.dirty = false;
        Backend::apply(&mut state, &Effect::SyncWorkspaces)?;
        Backend::apply(&mut state, &Effect::WarpPointer { x: 1, y: 2 })?;
        assert!(!state.dirty);
        assert_eq!(
            state.seat.seat.get_pointer().map(|p| p.current_location()),
            Some((1.0, 2.0).into())
        );
        Backend::apply(&mut state, &Effect::Focus(None))?;
        assert!(state.dirty);

        // Backend::apply updates wl_surface enter/leave when placing and hiding windows.
        let (mut display, mut state) = setup_with(Core::new(size), None);
        let mut h = crate::display::tests::Harness::connect(&mut display, &mut state)?;
        let surf = h
            .probe
            .compositor
            .as_ref()
            .ok_or("missing compositor")?
            .create_surface(&h.qh, ());
        let xdg = h
            .probe
            .wm_base
            .as_ref()
            .ok_or("missing xdg_wm_base")?
            .get_xdg_surface(&surf, &h.qh, ());
        let _top = xdg.get_toplevel(&h.qh, ());
        let pool = h.pool(16);
        let buf = pool.create_buffer(
            0,
            2,
            2,
            8,
            wayland_client::protocol::wl_shm::Format::Argb8888,
            &h.qh,
            1,
        );
        surf.commit();
        h.sync(&mut display, &mut state)?;
        let serial = *h.probe.serials.last().ok_or("missing configure serial")?;
        xdg.ack_configure(serial);
        surf.attach(Some(&buf), 0, 0);
        surf.commit();
        h.sync(&mut display, &mut state)?;
        let out_id = h.probe.wl_outputs.first().ok_or("missing output")?.0;
        h.probe.surface_events.clear();
        Backend::apply(&mut state, &Effect::Hide(qtile_core::WindowId(1)))?;
        h.sync(&mut display, &mut state)?;
        assert!(h.probe.surface_events.contains(&format!("leave:{out_id}")));
        h.probe.surface_events.clear();
        let placement = qtile_core::layout::Placement {
            x: 0,
            y: 0,
            border: 0,
            size,
        };
        Backend::apply(
            &mut state,
            &Effect::Place(qtile_core::WindowId(1), placement),
        )?;
        h.sync(&mut display, &mut state)?;
        assert!(h.probe.surface_events.contains(&format!("enter:{out_id}")));

        let id = OutputId(1);
        let mut headless = Driver::headless();
        assert!(headless.test_mode(id, size, 60_000).is_ok());
        assert!(headless.apply_mode(id, size, 60_000).is_ok());
        assert!(matches!(
            headless.test_mode(id, size, 0),
            Err(BackendError::Failed(_))
        ));
        assert!(headless.supports_output_power());
        assert_eq!(headless.set_output_power(id, false), Ok(()));
        assert_eq!(headless.set_output_power(id, true), Ok(()));
        assert_eq!(headless.gamma_size(id), None);
        assert_eq!(headless.set_gamma(id, &[]), Err(BackendError::Unsupported));
        assert_eq!(headless.change_vt(2), Err(BackendError::Unsupported));

        let mut nested = Driver::Nested;
        assert!(!nested.supports_output_power());
        assert_eq!(
            nested.set_output_power(id, false),
            Err(BackendError::Unsupported)
        );
        assert_eq!(
            nested.test_mode(id, size, 60_000),
            Err(BackendError::Unsupported)
        );
        assert_eq!(nested.gamma_size(id), None);
        assert_eq!(nested.set_gamma(id, &[]), Err(BackendError::Unsupported));
        assert_eq!(
            nested.apply_mode(id, size, 60_000),
            Err(BackendError::Unsupported)
        );
        Ok(())
    }
}
