//! Internal display driver seam and `qtile_core::Backend` impl for `State`.

use crate::{display::State, input, xdg};
use qtile_core::{Backend, BackendError, Capabilities, Effect, OutputId, OutputInfo, OutputSize};
use smithay::utils::Point;
use std::slice;

/// Internal mode driver so protocol handlers never branch on backend mode.
#[derive(Debug)]
pub(crate) enum Driver {
    Headless,
    Nested,
    #[cfg(feature = "drm")]
    Drm(Box<crate::drm::device::DrmDriver>),
}

impl Driver {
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
            Self::Headless | Self::Nested => true,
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

    #[cfg_attr(not(feature = "drm"), allow(unused_variables))]
    #[allow(dead_code)] // Hook for output-management and DRM tracks.
    pub(crate) fn use_vrr(&mut self, output: OutputId, vrr: bool) -> Result<(), BackendError> {
        match self {
            Self::Headless | Self::Nested => Err(BackendError::Unsupported),
            #[cfg(feature = "drm")]
            Self::Drm(drm) => drm.use_vrr(output, vrr),
        }
    }

    #[cfg_attr(not(feature = "drm"), allow(unused_variables))]
    #[allow(dead_code)] // Hook for output-management and DRM tracks.
    pub(crate) fn test_mode(
        &self,
        output: OutputId,
        size: OutputSize,
        refresh: i32,
    ) -> Result<(), BackendError> {
        match self {
            Self::Headless if refresh > 0 => Ok(()),
            Self::Headless => Err(BackendError::Failed("refresh rate must be positive".into())),
            Self::Nested => Err(BackendError::Unsupported),
            #[cfg(feature = "drm")]
            Self::Drm(drm) => drm.test_mode(output, size, refresh),
        }
    }

    #[allow(dead_code)] // Hook for output-management and DRM tracks.
    pub(crate) fn apply_mode(
        &mut self,
        output: OutputId,
        size: OutputSize,
        refresh: i32,
    ) -> Result<(), BackendError> {
        match self {
            #[cfg(feature = "drm")]
            Self::Drm(drm) => drm.apply_mode(output, size, refresh, None),
            _ => self.test_mode(output, size, refresh),
        }
    }

    pub(crate) fn supports_output_power(&self) -> bool {
        match self {
            Self::Headless => true,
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
            Self::Headless => Ok(()),
            Self::Nested => Err(BackendError::Unsupported),
            #[cfg(feature = "drm")]
            Self::Drm(drm) => drm.set_output_power(output, on),
        }
    }

    #[allow(dead_code)] // Hook for gamma-control and DRM tracks.
    pub(crate) fn set_gamma(
        &mut self,
        _output: OutputId,
        _lut: &[u16],
    ) -> Result<(), BackendError> {
        Err(BackendError::Unsupported)
    }

    pub(crate) fn request_render(&mut self, dirty: &mut bool) -> Result<(), BackendError> {
        *dirty = true;
        Ok(())
    }

    #[cfg_attr(not(feature = "drm"), allow(unused_variables))]
    pub(crate) fn change_vt(&mut self, vt: u32) -> Result<(), BackendError> {
        match self {
            Self::Headless | Self::Nested => Err(BackendError::Unsupported),
            #[cfg(feature = "drm")]
            Self::Drm(drm) => drm.session.change_vt(vt),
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
        let mut headless = Driver::Headless;
        assert!(headless.test_mode(id, size, 60_000).is_ok());
        assert!(headless.apply_mode(id, size, 60_000).is_ok());
        assert!(matches!(
            headless.test_mode(id, size, 0),
            Err(BackendError::Failed(_))
        ));
        assert!(headless.supports_output_power());
        assert_eq!(headless.set_output_power(id, false), Ok(()));
        assert_eq!(headless.set_output_power(id, true), Ok(()));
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
        assert_eq!(
            nested.apply_mode(id, size, 60_000),
            Err(BackendError::Unsupported)
        );
        Ok(())
    }
}
