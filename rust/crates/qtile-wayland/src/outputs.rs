//! Smithay `Output` (v4) management, logical geometry, and surface enter/leave tracking.

use crate::display::State;
use qtile_core::{OutputId, OutputInfo, OutputSize, Rect, ScreenId, Struts, layout::Placement};
use smithay::{
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::wayland_server::{
        DisplayHandle,
        backend::GlobalId,
        protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    },
    utils::{Size, Transform},
    wayland::compositor::{self, TraversalAction},
};

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

pub(crate) const DEFAULT_REFRESH_MHZ: i32 = 60_000;
const MAX_CUSTOM_MODES: usize = 8;
const GLOBAL_RETIRE_GRACE: Duration = Duration::from_secs(5);
const MAX_RETIRED_GLOBALS: usize = 64;

pub(crate) fn scale_from_f64(scale: f64) -> Option<Scale> {
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let rounded = scale.round();
    if (scale - rounded).abs() < 1e-6 && rounded >= 1.0 && rounded <= f64::from(i32::MAX) {
        Some(Scale::Integer(rounded as i32))
    } else {
        Some(Scale::Fractional(scale))
    }
}

/// Compute the logical output size matching `zxdg_output_v1` (divide by scale, round, transform).
pub(crate) fn logical_size(
    physical: OutputSize,
    scale: f64,
    transform: Transform,
) -> Option<OutputSize> {
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let phys: Size<i32, smithay::utils::Physical> = physical.dimensions().into();
    let scaled = phys.to_f64().to_logical(scale).to_i32_round::<i32>();
    if scaled.w <= 0 || scaled.h <= 0 {
        return None;
    }
    let transformed = transform.transform_size(scaled);
    OutputSize::new(transformed.w, transformed.h)
}

#[derive(Debug, Clone)]
pub(crate) struct OutputSpec {
    pub(crate) name: String,
    pub(crate) make: &'static str,
    pub(crate) model: &'static str,
    pub(crate) serial: Option<String>,
    pub(crate) size: OutputSize,
    pub(crate) refresh: i32,
    pub(crate) location: (i32, i32),
    pub(crate) scale: Scale,
    pub(crate) transform: Transform,
}

impl OutputSpec {
    pub(crate) fn new(name: String, model: &'static str, size: OutputSize) -> Self {
        Self {
            name,
            make: "Qtile",
            model,
            serial: None,
            size,
            refresh: DEFAULT_REFRESH_MHZ,
            location: (0, 0),
            scale: Scale::Integer(1),
            transform: Transform::Normal,
        }
    }
}

/// Arrange headless outputs left-to-right; preserve `base_name` on the primary output.
pub(crate) fn layout_headless_specs(base_name: &str, sizes: &[OutputSize]) -> Vec<OutputSpec> {
    let mut x = 0i32;
    sizes
        .iter()
        .enumerate()
        .map(|(idx, &size)| {
            let name = if idx == 0 {
                base_name.to_owned()
            } else {
                format!("{base_name}-{}", idx + 1)
            };
            let mut spec = OutputSpec::new(name, "Headless", size);
            spec.location = (x, 0);
            x = x.saturating_add(size.dimensions().0);
            spec
        })
        .collect()
}

pub(crate) struct ManagedOutput {
    pub(crate) id: OutputId,
    pub(crate) output: Output,
    global: Option<GlobalId>,
    custom_modes: VecDeque<Mode>,
    make: &'static str,
    model: &'static str,
    serial: Option<String>,
    enabled: bool,
    powered: bool,
    disabled_by_opm: bool,
}

impl ManagedOutput {
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn is_powered(&self) -> bool {
        self.powered
    }

    pub(crate) fn is_disabled_by_opm(&self) -> bool {
        self.disabled_by_opm
    }

    pub(crate) fn meta(&self) -> (&'static str, &'static str, Option<&str>) {
        (self.make, self.model, self.serial.as_deref())
    }

    pub(crate) fn logical_rect(&self) -> Option<Rect> {
        if !self.enabled {
            return None;
        }
        let mode = self.output.current_mode()?;
        let phys = OutputSize::new(mode.size.w, mode.size.h)?;
        let scale = self.output.current_scale().fractional_scale();
        let size = logical_size(phys, scale, self.output.current_transform())?;
        let loc = self.output.current_location();
        Some(Rect {
            x: loc.x,
            y: loc.y,
            size,
        })
    }

    pub(crate) fn info(&self) -> Option<OutputInfo> {
        let rect = self.logical_rect()?;
        Some(OutputInfo {
            id: self.id,
            port: Some(self.output.name()),
            make: Some(self.make.to_owned()),
            model: Some(self.model.to_owned()),
            serial: self.serial.clone(),
            rect,
            reserved: Struts::default(),
        })
    }
}

pub(crate) struct Outputs {
    next_id: u64,
    entries: Vec<ManagedOutput>,
    retired_globals: VecDeque<(GlobalId, Instant)>,
}

impl Outputs {
    pub(crate) fn new() -> Self {
        Self {
            next_id: 1,
            entries: Vec::new(),
            retired_globals: VecDeque::new(),
        }
    }

    fn retire_global(&mut self, display: &DisplayHandle, global: GlobalId) {
        display.disable_global::<State>(global.clone());
        self.retired_globals.push_back((global, Instant::now()));
        while self.retired_globals.len() > MAX_RETIRED_GLOBALS {
            if let Some((old, _)) = self.retired_globals.pop_front() {
                display.remove_global::<State>(old);
            }
        }
    }

    pub(crate) fn add(&mut self, display: &DisplayHandle, spec: OutputSpec) -> OutputId {
        let id = OutputId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        let output = Output::new(
            spec.name,
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: spec.make.to_owned(),
                model: spec.model.to_owned(),
            },
        );
        let mode = Mode {
            size: spec.size.dimensions().into(),
            refresh: spec.refresh,
        };
        output.set_preferred(mode);
        output.change_current_state(
            Some(mode),
            Some(spec.transform),
            Some(spec.scale),
            Some(spec.location.into()),
        );
        let global = output.create_global::<State>(display);
        self.entries.push(ManagedOutput {
            id,
            output,
            global: Some(global),
            custom_modes: VecDeque::new(),
            make: spec.make,
            model: spec.model,
            serial: spec.serial,
            enabled: true,
            powered: true,
            disabled_by_opm: false,
        });
        id
    }

    #[allow(dead_code)] // Hook for output hotplug removal in DRM track.
    pub(crate) fn remove(&mut self, display: &DisplayHandle, id: OutputId) -> Option<Output> {
        let idx = self.entries.iter().position(|e| e.id == id)?;
        let entry = self.entries.remove(idx);
        if let Some(global) = entry.global {
            self.retire_global(display, global);
        }
        Some(entry.output)
    }

    pub(crate) fn primary_id(&self) -> Option<OutputId> {
        self.entries
            .iter()
            .find(|e| e.is_enabled())
            .or_else(|| self.entries.first())
            .map(|e| e.id)
    }

    pub(crate) fn entries(&self) -> &[ManagedOutput] {
        &self.entries
    }

    pub(crate) fn entry(&self, id: OutputId) -> Option<&ManagedOutput> {
        self.entries.iter().find(|e| e.id == id)
    }

    pub(crate) fn is_enabled(&self, id: OutputId) -> bool {
        self.entry(id).is_some_and(ManagedOutput::is_enabled)
    }

    pub(crate) fn id_for_output(&self, output: &Output) -> Option<OutputId> {
        self.entries
            .iter()
            .find(|e| &e.output == output)
            .map(|e| e.id)
    }

    pub(crate) fn is_powered(&self, id: OutputId) -> bool {
        self.entries
            .iter()
            .find(|e| e.id == id)
            .is_some_and(|e| e.powered)
    }

    pub(crate) fn is_disabled_by_opm(&self, id: OutputId) -> bool {
        self.entries
            .iter()
            .find(|e| e.id == id)
            .is_some_and(|e| e.disabled_by_opm)
    }

    pub(crate) fn set_power(&mut self, id: OutputId, on: bool, by_opm: bool) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) {
            entry.powered = on;
            entry.disabled_by_opm = !on && by_opm;
        }
    }

    pub(crate) fn set_enabled(&mut self, display: &DisplayHandle, id: OutputId, enabled: bool) {
        let mut retired = None;
        if let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) {
            entry.enabled = enabled;
            if !enabled {
                entry.powered = false;
                entry.disabled_by_opm = false;
                retired = entry.global.take();
            } else {
                if !entry.disabled_by_opm {
                    entry.powered = true;
                }
                if entry.global.is_none() {
                    entry.global = Some(entry.output.create_global::<State>(display));
                }
            }
        }
        if let Some(global) = retired {
            self.retire_global(display, global);
        }
    }

    pub(crate) fn restore_power_flags(
        &mut self,
        display: &DisplayHandle,
        id: OutputId,
        enabled: bool,
        powered: bool,
        disabled_by_opm: bool,
    ) {
        let mut retired = None;
        if let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) {
            entry.enabled = enabled;
            entry.powered = powered;
            entry.disabled_by_opm = disabled_by_opm;
            if enabled && entry.global.is_none() {
                entry.global = Some(entry.output.create_global::<State>(display));
            } else if !enabled {
                retired = entry.global.take();
            }
        }
        if let Some(global) = retired {
            self.retire_global(display, global);
        }
    }

    pub(crate) fn apply_state(
        &mut self,
        id: OutputId,
        mode: Option<Mode>,
        scale: Option<Scale>,
        transform: Option<Transform>,
        location: Option<(i32, i32)>,
    ) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) else {
            return false;
        };
        if let Some(m) = mode
            && !entry.output.modes().contains(&m)
        {
            while entry.custom_modes.len() >= MAX_CUSTOM_MODES {
                if let Some(old) = entry.custom_modes.pop_front() {
                    entry.output.delete_mode(old);
                }
            }
            entry.output.add_mode(m);
            entry.custom_modes.push_back(m);
        }
        entry
            .output
            .change_current_state(mode, transform, scale, location.map(Into::into));
        true
    }

    pub(crate) fn screen_id_for(&self, id: OutputId) -> Option<ScreenId> {
        let idx = self
            .entries
            .iter()
            .filter(|e| e.logical_rect().is_some())
            .position(|e| e.id == id)?;
        Some(ScreenId(u32::try_from(idx).ok()?))
    }

    pub(crate) fn output_for_screen(&self, screen: ScreenId) -> Option<(OutputId, Output)> {
        self.entries
            .iter()
            .filter(|e| e.logical_rect().is_some())
            .nth(screen.0 as usize)
            .map(|e| (e.id, e.output.clone()))
    }

    pub(crate) fn output_by_resource(&self, wl: &WlOutput) -> Option<(OutputId, Output)> {
        let target = Output::from_resource(wl)?;
        self.entries
            .iter()
            .find(|e| e.output == target)
            .map(|e| (e.id, e.output.clone()))
    }

    /// Replace the active mode of `id`, dropping the prior mode so late binders stay concise.
    pub(crate) fn resize(&self, id: OutputId, size: OutputSize, refresh: i32) -> bool {
        let Some(entry) = self.entries.iter().find(|e| e.id == id) else {
            return false;
        };
        let next = Mode {
            size: size.dimensions().into(),
            refresh,
        };
        let prev = entry.output.current_mode();
        if prev == Some(next) {
            return false;
        }
        entry.output.set_preferred(next);
        entry
            .output
            .change_current_state(Some(next), None, None, None);
        if let Some(old) = prev {
            entry.output.delete_mode(old);
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn configure(
        &self,
        id: OutputId,
        mode: Option<Mode>,
        scale: Option<Scale>,
        transform: Option<Transform>,
        location: Option<(i32, i32)>,
    ) -> bool {
        let Some(entry) = self.entries.iter().find(|e| e.id == id) else {
            return false;
        };
        if let Some(m) = mode {
            entry.output.set_preferred(m);
        }
        entry
            .output
            .change_current_state(mode, transform, scale, location.map(Into::into));
        true
    }

    pub(crate) fn infos(&self) -> Vec<OutputInfo> {
        self.entries
            .iter()
            .filter_map(ManagedOutput::info)
            .collect()
    }

    /// Update `wl_surface.enter`/`leave` and v6 preferred buffer scale/transform for a tree.
    pub(crate) fn sync_surface_tree(&self, root: &WlSurface, placement: Option<Placement>) {
        let bounds = placement.map(placement_bounds);
        let mut entered = Vec::new();
        let mut scale = 1i32;
        let mut frac_scale = 0.0_f64;
        let mut transform = Transform::Normal;
        for entry in &self.entries {
            let inside = bounds
                .zip(entry.logical_rect())
                .is_some_and(|(b, r)| rects_intersect(b, r));
            if inside {
                entered.push(&entry.output);
                let cur = entry.output.current_scale();
                let out_scale = cur.integer_scale().max(1);
                if entered.len() == 1 {
                    transform = entry.output.current_transform();
                }
                scale = scale.max(out_scale);
                frac_scale = frac_scale.max(cur.fractional_scale());
            }
        }
        let pref_frac = (frac_scale > 0.0).then_some(frac_scale);
        compositor::with_surface_tree_downward(
            root,
            (),
            |_, _, &()| TraversalAction::DoChildren(()),
            |surface, states, &()| {
                for entry in &self.entries {
                    if entered.contains(&&entry.output) {
                        entry.output.enter(surface);
                    } else {
                        entry.output.leave(surface);
                    }
                }
                compositor::send_surface_state(surface, states, scale, transform);
                if let Some(f) = pref_frac {
                    crate::proto::surface_ext::set_preferred_scale(states, f);
                }
            },
            |_, _, &()| true,
        );
    }

    pub(crate) fn cleanup(&mut self, display: &DisplayHandle) {
        let now = Instant::now();
        while self
            .retired_globals
            .front()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) >= GLOBAL_RETIRE_GRACE)
        {
            if let Some((global, _)) = self.retired_globals.pop_front() {
                display.remove_global::<State>(global);
            }
        }
        for entry in &self.entries {
            entry.output.cleanup();
        }
    }
}

fn placement_bounds(p: Placement) -> (i64, i64, i64, i64) {
    let (w, h) = p.size.dimensions();
    let b = i64::from(p.border);
    let x0 = i64::from(p.x);
    let y0 = i64::from(p.y);
    (
        x0,
        y0,
        x0.saturating_add(i64::from(w)).saturating_add(2 * b),
        y0.saturating_add(i64::from(h)).saturating_add(2 * b),
    )
}

fn rects_intersect((ax0, ay0, ax1, ay1): (i64, i64, i64, i64), r: Rect) -> bool {
    let (rw, rh) = r.size.dimensions();
    let bx0 = i64::from(r.x);
    let by0 = i64::from(r.y);
    let bx1 = bx0.saturating_add(i64::from(rw));
    let by1 = by0.saturating_add(i64::from(rh));
    ax0 < bx1 && ax1 > bx0 && ay0 < by1 && ay1 > by0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_size_applies_scale_transform_and_rejects_bad_scale() -> Result<(), &'static str> {
        let phys = OutputSize::new(1024, 768).ok_or("invalid size")?;
        assert_eq!(
            logical_size(phys, 1.0, Transform::Normal).map(OutputSize::dimensions),
            Some((1024, 768))
        );
        assert_eq!(
            logical_size(phys, 2.0, Transform::_90).map(OutputSize::dimensions),
            Some((384, 512))
        );
        assert_eq!(
            logical_size(phys, 1.25, Transform::Flipped270).map(OutputSize::dimensions),
            Some((614, 819))
        );
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(logical_size(phys, bad, Transform::Normal), None);
        }
        Ok(())
    }

    #[test]
    fn layout_headless_specs_places_outputs_side_by_side() -> Result<(), &'static str> {
        let s1 = OutputSize::new(800, 600).ok_or("invalid s1")?;
        let s2 = OutputSize::new(1024, 768).ok_or("invalid s2")?;
        let specs = layout_headless_specs("qtile-1", &[s1, s2]);
        assert_eq!(specs.len(), 2);
        let first = specs.first().ok_or("missing first")?;
        let second = specs.get(1).ok_or("missing second")?;
        assert_eq!((first.name.as_str(), first.location), ("qtile-1", (0, 0)));
        assert_eq!(
            (second.name.as_str(), second.location),
            ("qtile-1-2", (800, 0))
        );
        Ok(())
    }
}
